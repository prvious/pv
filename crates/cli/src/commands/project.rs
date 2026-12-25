use std::thread;

use camino::{Utf8Path, Utf8PathBuf};
use config::{
    ConfigError, ProjectConfig, ProjectConfigFile, ProjectEnvContext, ProjectHooks,
    RenderedProjectEnv,
};
use daemon::DaemonError;
use resources::TrackSelector;
use serde::Serialize;
use state::{
    CleanupDelay, Database, LinkProjectInput, LinkProjectStatus, ProjectEnvObservedStateRecord,
    ProjectEnvObservedStatus, ProjectMode, ProjectRecord, ResourceTrack, RuntimeLifecycleLock,
    UNLINKED_CLEANUP_DELAY, UnlinkedProject,
};

use super::project_hooks::{self, LinkHookRun};
use super::{cleanup, current_dir, project_display_name, pv_paths, resolve_project_path};
use crate::args::{LinkArgs, ListArgs, OpenArgs, ProjectEnvArgs, UnlinkArgs};
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark, Table, Tone};
use crate::prompt::{self, Choice};
use crate::shell::shell_quote;

pub(crate) fn link(
    args: LinkArgs,
    context: &mut CommandContext<'_>,
    runtime_lifecycle_lock: Option<RuntimeLifecycleLock>,
) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let original_project_path = resolve_project_path(args.path.as_deref(), context.environment)?;
    let config_file = ProjectConfigFile::read_from_root(&original_project_path)?;
    config::validate_project_env_shape(&config_file.config)?;
    let project_path = config_file.project_root()?.to_owned();
    // Applying a config without mappings can still clear an existing managed block.
    if config_file.exists {
        config::validate_managed_env_block::<ExecuteError>(&project_path, &config_file.config)?;
    }
    let desired_php_track = match config_file
        .config
        .php
        .as_ref()
        .and_then(config::PhpConfig::version_selector)
        .map(TrackSelector::parse)
        .transpose()?
    {
        None => None,
        Some(TrackSelector::Latest) => Some(super::cached_default_track(&paths, "php")?),
        Some(TrackSelector::Track(track)) => Some(track.to_string()),
    };
    let mut database = Database::open(&paths)?;
    let existing = database.project_by_path(&project_path)?;
    if let Some(port) = config_file.config.active_proxy_port() {
        let project_id = existing.as_ref().map_or("", |project| project.id.as_str());
        database.validate_project_proxy_port(project_id, port)?;
    }
    let hooks = &config_file.config.hooks;
    let mut hooks_enabled = !args.skip_hooks && !hooks.is_empty();
    if hooks_enabled && let Some(project) = &existing {
        refuse_concurrent_hooks(&database, project)?;
    }
    if hooks_enabled {
        hooks_enabled = approve_hooks(
            &mut database,
            hooks,
            &project_path,
            context,
            "Run them and remember the approval?",
        )?;
        if !hooks_enabled {
            context.err.warning(
                "Hooks skipped because they aren't approved; run `pv hooks:trust` here in a terminal to review them",
            )?;
        }
    }
    let source_path = match &existing {
        Some(project) => discovered_source_path(&database, project)?,
        None => None,
    };
    let serve = config_file.config.serve;
    let explicit_hostname = args.hostname.as_deref().filter(|_| serve);
    let mut primary_hostname = match (explicit_hostname, existing.as_ref()) {
        (Some(hostname), _) => config::normalize_primary_hostname(hostname)?,
        (None, Some(project)) => project.hostname_or_default(),
        (None, None) => config::hostname_from_project_path(&project_path)?,
    };
    let prepare = hooks_enabled && !hooks.prepare.is_empty();
    if prepare && existing.is_none() {
        database.restart_cleanup_period(&project_path)?;
    }
    drop(database);
    let mut hook_run =
        LinkHookRun::new(&paths, &project_path, source_path, runtime_lifecycle_lock)?;
    let setup = hooks_enabled && !hooks.setup.is_empty();
    if prepare && let Err(error) = hook_run.run("prepare", &hooks.prepare, context)? {
        return match &existing {
            Some(project) => project_hooks::finish_run(&paths, project, Err(error), false),
            None => Err(error),
        };
    }
    let mut database = Database::open(&paths)?;
    // Discovery may have linked this worktree while prepare ran. Keep its name, and don't run
    // terminal hooks alongside the daemon's.
    if existing.is_none()
        && let Some(project) = database.project_by_path(&project_path)?
    {
        if hooks_enabled {
            refuse_concurrent_hooks(&database, &project)?;
        }
        if explicit_hostname.is_none() {
            primary_hostname = project.hostname_or_default();
        }
        hook_run.set_source_path(discovered_source_path(&database, &project)?);
    }
    let result = database.link_project(LinkProjectInput {
        path: project_path.clone(),
        original_path: original_project_path,
        serve_as: serve.then_some(primary_hostname),
        config_path: config_file.path,
        desired_php_track,
    })?;
    drop(database);

    let output = &mut context.out;
    let (mark, verb) = match result.status {
        LinkProjectStatus::Created => (Mark::Success, "Linked"),
        LinkProjectStatus::Updated => (Mark::Success, "Updated"),
        LinkProjectStatus::Unchanged => (Mark::Idle, "Already linked"),
    };
    if output.surface.decorated {
        if let Some(hostname) = result.project.primary_hostname.as_deref() {
            let verb = if result.status == LinkProjectStatus::Updated {
                "Link updated"
            } else {
                verb
            };
            output.status(
                mark,
                Line::field(&format!("{verb} "), format!("https://{hostname}")),
            )?;
        } else {
            output.status(
                mark,
                format!("{verb} {} · resources only", result.project.slug),
            )?;
        }
        output.detail(Line::default().value(result.project.path.as_str()))?;
    } else {
        let project_name = match (result.project.mode, &result.project.primary_hostname) {
            (ProjectMode::ResourceOnly, _) => format!("{} (resource-only)", result.project.slug),
            (_, Some(hostname)) => format!("https://{hostname}"),
            (_, None) => result.project.slug.clone(),
        };
        output.status(
            mark,
            Line::field(&format!("{verb} {project_name} -> "), &result.project.path),
        )?;
    }
    if let Some(restored) = &result.restored {
        output.detail(Line::field(
            &format!(
                "Took back its data ({}) from the Project unlinked at ",
                cleanup::objects(restored.objects)
            ),
            &restored.path,
        ))?;
    }
    let submitted = hook_run.request_reconciliation(&result.project, context, hooks_enabled);
    let setup_skipped = setup && matches!(submitted, Ok(None));
    let outcome = match submitted {
        Err(error) => Err(error),
        Ok(Some(job_id)) if setup => match hook_run.wait_for_reconciliation(&job_id, context) {
            Err(error) => Err(error),
            Ok(()) => hook_run.run("setup", &hooks.setup, context)?,
        },
        Ok(_) => {
            if setup_skipped {
                context
                    .err
                    .warning("Setup hooks skipped; run `pv link` again after `pv setup`")?;
            }
            Ok(())
        }
    };
    if prepare || (setup && !setup_skipped) {
        project_hooks::finish_run(&paths, &result.project, outcome, !setup_skipped)
    } else {
        outcome
    }
}

pub(crate) fn trust_hooks(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let project_path = resolve_project_path(None, context.environment)?;
    let config_file = ProjectConfigFile::read_from_root(&project_path)?;
    config::validate_project_env_shape(&config_file.config)?;
    if config_file.config.hooks.is_empty() {
        context
            .out
            .status(Mark::Idle, "No Project hook commands to approve")?;
        return Ok(());
    }
    let mut database = Database::open(&pv_paths(context.environment)?)?;
    if approve_hooks(
        &mut database,
        &config_file.config.hooks,
        config_file.project_root()?,
        context,
        "Remember the approval without running hooks?",
    )? {
        context.out.status(
            Mark::Success,
            "All Project hook commands are approved; no hooks were run",
        )?;
    } else {
        context.err.warning(
            "Hook approval skipped; run `pv hooks:trust` here in a terminal to review the commands",
        )?;
    }
    Ok(())
}

/// Both linking and trust-only review use exact commands and the same default-No prompt.
fn approve_hooks(
    database: &mut Database,
    hooks: &ProjectHooks,
    project_path: &Utf8Path,
    context: &mut CommandContext<'_>,
    question: &str,
) -> ExecuteResult<bool> {
    let folder = state::hook_approval_folder(project_path);
    let unapproved = database.unapproved_hook_commands(&folder, hooks.commands())?;
    if unapproved.is_empty() {
        return Ok(true);
    }
    // The prompt draws on stderr, so the commands it asks about go there too.
    let output = &mut context.err;
    output.status(
        Mark::Warning,
        Line::field("Hook commands not approved for ", visible(folder.as_str())),
    )?;
    for command in &unapproved {
        let phase = if hooks.prepare.contains(command) {
            "prepare"
        } else {
            "setup"
        };
        output.detail(
            Line::default()
                .text(format!("{phase:<8} "))
                .value(visible(command)),
        )?;
    }
    if context.interactive && prompt::confirm(context, question, false)? {
        database.approve_hook_commands(&folder, &unapproved)?;
        return Ok(true);
    }
    Ok(false)
}

/// Shows branch-controlled text exactly: every character outside printable ASCII appears as an
/// escape such as `\u{1b}` or `\u{200b}`, so control sequences, invisible characters and
/// look-alike letters can't make two commands look the same. Backslashes appear doubled, so a
/// literal `\u{a}` never looks like a real newline. The exact text is still what's approved.
fn visible(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            '\\' => "\\\\".to_owned(),
            ' '..='~' => character.to_string(),
            _ => character.escape_unicode().to_string(),
        })
        .collect()
}

/// Terminal hooks wait while the daemon owns this Project's hooks.
fn refuse_concurrent_hooks(database: &Database, project: &ProjectRecord) -> ExecuteResult<()> {
    if project.is_held() {
        return Err(CliError::ProjectFirstReconciliationPending.into());
    }
    if let Some(job) = database.active_hook_job(&format!("project:{}", project.id))? {
        return Err(CliError::ProjectHooksInProgress { job_id: job.id }.into());
    }
    Ok(())
}

/// Hooks in a discovered worktree get its source Project's path as `PV_SOURCE_PATH`.
fn discovered_source_path(
    database: &Database,
    project: &ProjectRecord,
) -> ExecuteResult<Option<Utf8PathBuf>> {
    let Some(discovered) = &project.worktree else {
        return Ok(None);
    };
    Ok(database
        .project_by_id(&discovered.source_project_id)?
        .map(|source| source.path))
}

pub(crate) fn unlink(args: UnlinkArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let mut database = Database::open(&paths)?;
    let project = resolve_project(&database, args.hostname.as_deref(), context, false)?;
    // Unlinking a source also unlinks the worktree Projects PV discovered for it.
    let project_id = project.id.clone();
    let mut unlinked = vec![project];
    unlinked.extend(database.discovered_projects(&project_id)?);
    for project in &unlinked {
        state::fs::remove_dir_all_if_exists(&paths.project_tls_dir(&project.id))?;
    }
    let unlinked = database.unlink_project(&project_id)?;
    // Clear the env files only now. The daemon never writes one for a Project that isn't linked, so
    // nothing brings the values back.
    let env_failures = unlinked
        .iter()
        .filter_map(|UnlinkedProject { project, .. }| {
            let error = clear_managed_env(&project.path).err()?;
            Some((project, error))
        })
        .collect::<Vec<_>>();
    let deletion = match database.cleanup_delay()? {
        CleanupDelay::Never => "is kept until you run `pv cleanup:run`".to_owned(),
        CleanupDelay::Minutes(_) => format!(
            "will be deleted in {} minutes",
            UNLINKED_CLEANUP_DELAY.whole_minutes()
        ),
    };
    let output = &mut context.out;
    for UnlinkedProject { project, objects } in &unlinked {
        let name = project_display_name(project);
        if output.surface.decorated {
            output.success(Line::field("Unlinked ", name))?;
            output.detail(Line::default().value(project.path.as_str()))?;
        } else {
            output.success(Line::field(&format!("Unlinked {name} -> "), &project.path))?;
        }
        if *objects > 0 {
            output.detail(format!(
                "Its data ({}) {deletion}",
                cleanup::objects(*objects)
            ))?;
        }
    }
    if let Some(selected) = unlinked.first()
        && unlinked.iter().any(|unlinked| unlinked.objects > 0)
    {
        let ProjectRecord {
            path,
            primary_hostname,
            ..
        } = &selected.project;
        let mut command = format!("pv link {}", shell_quote(path.as_str()));
        // Without the option, linking picks the hostname from the folder name.
        if let Some(hostname) = primary_hostname
            && config::hostname_from_project_path(path).ok().as_ref() != Some(hostname)
        {
            command.push_str(&format!(" --hostname {hostname}"));
        }
        output.hint("get the data back", &command)?;
    }
    for (project, error) in env_failures {
        context.err.warning(&format!(
            "Couldn't clear PV's values from the env file of {}: {error}",
            project_display_name(project)
        ))?;
    }
    super::request_system_reconciliation(&paths, context)?;

    Ok(())
}

/// Empties PV's block in the configured env file and restores the lines PV commented out, as
/// removing the last env mapping does. A Project without a config or an env file has nothing to
/// clear.
fn clear_managed_env(project_path: &Utf8Path) -> Result<(), ConfigError> {
    if !state::fs::path_entry_exists(project_path)? {
        return Ok(());
    }
    let config_file = ProjectConfigFile::read_from_root(project_path)?;
    if config_file.exists {
        let env_file = config::resolve_project_env_file_path(project_path, &config_file.config)?;
        config::write_project_env_file(&env_file, &RenderedProjectEnv::default())?;
    }
    Ok(())
}

pub(crate) fn open(args: OpenArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let project = resolve_project(
        &database,
        args.hostname.as_deref(),
        context,
        context.interactive,
    )?;
    if project.mode == ProjectMode::ResourceOnly {
        return Err(CliError::ResourceOnlyProjectCannotOpen {
            project: project.slug,
        }
        .into());
    }
    let hostname = project.served_hostname()?;
    let url = format!("https://{hostname}");

    context.environment.open_url(&url)?;

    context.out.success(
        Line::from("Opened ")
            .value(url)
            .text(format!(" for {hostname}")),
    )?;

    Ok(())
}

pub(crate) fn env(args: ProjectEnvArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let project = resolve_project(&database, args.hostname.as_deref(), context, false)?;
    let config_file = ProjectConfigFile::read_from_root(&project.path)?;
    let serves_http = project.mode == ProjectMode::Served && config_file.config.serve;
    if serves_http {
        database.validate_project_primary_hostname(&project.id, project.served_hostname()?)?;
        if let Some(port) = config_file.config.active_proxy_port() {
            database.validate_project_proxy_port(&project.id, port)?;
        }
    }
    config::validate_project_env_shape(&config_file.config)?;

    let state = database.project_env_context(&project.id)?;
    let render_context = ProjectEnvContext::for_project(
        &paths,
        &state.project_id,
        serves_http.then_some(state.primary_hostname.as_deref().unwrap_or_default()),
        state.resources,
    );
    let rendered = config::render_project_env(&config_file.config, &render_context)?;
    if config_file.config.has_env_mappings() {
        config::validate_managed_env_block::<ExecuteError>(&project.path, &config_file.config)?;
    }

    if args.json {
        context.out.json(&rendered)?;

        return Ok(());
    }

    let content = config::format_project_env(&rendered);
    if content.is_empty() {
        return Ok(());
    }

    write!(context.out.writer(), "{content}")?;

    Ok(())
}

pub(crate) fn list(args: ListArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let mut projects = database.projects()?;
    sort_by_display_name(&mut projects);

    let output = &mut context.out;
    if args.json {
        let projects = list_configs(&projects)
            .map(|(project, file)| project_list_item(&database, project, file))
            .collect::<Result<Vec<_>, _>>()?;
        output.json_list("projects", projects)?;

        return Ok(());
    }

    if projects.is_empty() {
        output.note("No linked Projects")?;
        if output.surface.decorated {
            output.hint("In your Project directory, run", "pv link")?;
        }
        return Ok(());
    }

    output.report_heading("list", None)?;
    let headers = &[
        "Project",
        "Mode",
        "PHP",
        "Status",
        "Resources",
        "Env",
        "Path",
    ];
    let mut table = (!output.surface.decorated).then(|| Table::new(headers));
    if output.surface.decorated {
        output.line("")?;
        let header = headers.join("  ").to_ascii_uppercase();
        output.line(if output.surface.width >= header.len() {
            &header
        } else {
            "PROJECTS"
        })?;
    }

    let mut warnings = 0;
    let mut failures = 0;
    for (project, file) in list_configs(&projects) {
        let status = project_list_status(&database, project, file)?;
        let declared_resources = status.config.as_ref().map(|config| config.resources.len());
        let resources =
            declared_resources.map_or_else(|| "unknown".to_owned(), |count| count.to_string());
        if let Some(table) = &mut table {
            table.row(vec![
                Line::from(project_display_name(project)),
                Line::from(project.mode.as_str()),
                Line::from(project_php_label(project)),
                Line::from(status.project),
                Line::from(resources),
                Line::from(status.env),
                Line::default().value(project.path.to_string()),
            ]);
            if let Some(error) = status.config_error {
                table.detail(format!("config: {error}"));
            }
            if let Some(detail) = status.env_detail {
                table.detail(format!("env: {detail}"));
            }

            continue;
        }
        let resource_label = if declared_resources == Some(1) {
            "resource"
        } else {
            "resources"
        };
        let failed = status.mark == Mark::Failure;
        failures += usize::from(failed);
        warnings += usize::from(status.mark == Mark::Warning);
        output.line("")?;
        output.status(
            status.mark,
            format!("{} · {}", project_display_name(project), status.project),
        )?;
        output.detail(format!(
            "{} · PHP {} · {resources} {resource_label} · env {}",
            project.mode.as_str(),
            project_php_label(project),
            status.env,
        ))?;
        output.detail(Line::default().value(project.path.as_str()))?;
        if let Some(error) = status.config_error {
            output.detail(Line::default().toned(Tone::Failure, format!("✗ {error}")))?;
        }
        if let Some(detail) = status.env_detail {
            output.detail(Line::default().toned(
                if failed { Tone::Failure } else { Tone::Warning },
                format!(
                    "{} {}",
                    if failed { "✗" } else { "⚠" },
                    detail.strip_prefix("warning: ").unwrap_or(&detail),
                ),
            ))?;
        }
    }
    if let Some(table) = table {
        output.table(table)?;
    } else {
        output.line("")?;
        output.status(
            if failures > 0 {
                Mark::Failure
            } else if warnings > 0 {
                Mark::Warning
            } else {
                Mark::Running
            },
            format!(
                "{} linked · {warnings} warning{} · {failures} failed",
                projects.len(),
                if warnings == 1 { "" } else { "s" }
            ),
        )?;
    }
    if let Some(default_php) = database.global_php_default_track()? {
        output.detail(Line::field("default php ", default_php))?;
    }
    Ok(())
}

fn sort_by_display_name(projects: &mut [ProjectRecord]) {
    projects.sort_by(|left, right| {
        project_display_name(left)
            .cmp(project_display_name(right))
            .then_with(|| left.id.cmp(&right.id))
    });
}

fn select_project(
    database: &Database,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<ProjectRecord> {
    let mut projects = database.projects()?;
    projects.retain(|project| {
        project.mode == ProjectMode::Served && project.primary_hostname.is_some()
    });
    sort_by_display_name(&mut projects);
    if projects.is_empty() {
        return Err(CliError::NoServedProjects.into());
    }
    let choices = projects
        .iter()
        .map(|project| Choice::new(project_display_name(project), project.path.as_str()))
        .collect::<Vec<_>>();
    let index = prompt::select(context, "Select a Project", &choices)?;

    Ok(projects.swap_remove(index))
}

fn resolve_project(
    database: &Database,
    selector: Option<&str>,
    context: &mut CommandContext<'_>,
    offer_picker: bool,
) -> ExecuteResult<ProjectRecord> {
    if let Some(selector) = selector {
        return resolve_project_selector(database, selector);
    }

    let current_dir = current_dir(context.environment)?;
    match database.nearest_project_for_path(&current_dir)? {
        Some(project) => Ok(project),
        None if offer_picker => select_project(database, context),
        None => Err(super::unresolved_project_error(database, &current_dir)?),
    }
}

fn resolve_project_selector(database: &Database, selector: &str) -> ExecuteResult<ProjectRecord> {
    let slug_project = if selector.contains('.') {
        None
    } else {
        database.project_by_slug(selector)?
    };
    let hostname = config::normalize_primary_hostname(selector)?;
    let hostname_project = database.project_by_hostname(&hostname)?;

    if let (Some(slug_project), Some(hostname_project)) = (&slug_project, &hostname_project)
        && slug_project.id != hostname_project.id
    {
        return Err(CliError::AmbiguousProjectSelector {
            selector: selector.to_string(),
            hostname,
        }
        .into());
    }

    slug_project.or(hostname_project).ok_or_else(|| {
        CliError::ProjectSelectorNotFound {
            selector: selector.to_owned(),
        }
        .into()
    })
}

struct ProjectListStatus {
    project: &'static str,
    env: &'static str,
    mark: Mark,
    config: Option<ProjectConfig>,
    config_error: Option<String>,
    env_detail: Option<String>,
}

#[derive(Serialize)]
struct ProjectListItem<'a> {
    id: &'a str,
    mode: &'static str,
    slug: &'a str,
    hostname: Option<&'a str>,
    env_file: Option<String>,
    php: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_port: Option<u16>,
    status: &'static str,
    env: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    env_detail: Option<String>,
    resources: Vec<ResourceTrack>,
    path: &'a str,
    config_path: &'a str,
}

type ListedConfig = Option<config::Result<ProjectConfigFile>>;

// Read live files in bounded batches, preserving display order. SQLite stays on the caller.
fn list_configs(
    projects: &[ProjectRecord],
) -> impl Iterator<Item = (&ProjectRecord, ListedConfig)> {
    const WORKERS: usize = 4;
    const BATCH: usize = 256;
    const PARALLEL_THRESHOLD: usize = 32;

    let read = |project: &ProjectRecord| {
        // An unreadable path falls through to the config read, which reports it on this row alone.
        (!matches!(state::fs::path_entry_exists(&project.path), Ok(false)))
            .then(|| ProjectConfigFile::read_from_root(&project.path))
    };

    projects.chunks(BATCH).flat_map(move |batch| {
        let mut files = [const { Vec::new() }; WORKERS];
        if batch.len() < PARALLEL_THRESHOLD {
            files[0].extend(batch.iter().map(read));
        } else {
            thread::scope(|scope| {
                let [workers @ .., caller] = &mut files;
                let mut remaining = batch;
                for output in workers {
                    let (chunk, rest) = remaining.split_at(batch.len() / WORKERS);
                    if thread::Builder::new()
                        .spawn_scoped(scope, move || output.extend(chunk.iter().map(read)))
                        .is_err()
                    {
                        // A process limit can prevent spawning. Finish on the caller.
                        break;
                    }
                    remaining = rest;
                }
                caller.extend(remaining.iter().map(read));
            });
        }
        batch.iter().zip(files.into_iter().flatten())
    })
}

fn project_list_status(
    database: &Database,
    project: &ProjectRecord,
    file: ListedConfig,
) -> ExecuteResult<ProjectListStatus> {
    let invalid = |config, config_error: Option<String>| {
        Ok(ProjectListStatus {
            project: if config_error.is_some() {
                "config-invalid"
            } else {
                "missing"
            },
            env: "invalid",
            mark: Mark::Failure,
            config,
            config_error,
            env_detail: None,
        })
    };
    let config_file = match file {
        None => return invalid(None, None),
        Some(Err(error)) => return invalid(None, Some(error.to_string())),
        Some(Ok(config_file)) => config_file,
    };
    if let Some(port) = config_file.config.active_proxy_port()
        && let Err(error) = database.validate_project_proxy_port(&project.id, port)
    {
        return invalid(Some(config_file.config), Some(error.to_string()));
    }
    if project.mode == ProjectMode::Served
        && config_file.config.serve
        && let Some(primary_hostname) = project.primary_hostname.as_deref()
        && let Err(error) =
            database.validate_project_primary_hostname(&project.id, primary_hostname)
    {
        return invalid(Some(config_file.config), Some(error.to_string()));
    }
    if let Err(error) = config::validate_project_env_shape(&config_file.config) {
        return invalid(Some(config_file.config), Some(error.to_string()));
    }

    let (env, env_detail) = project_list_env_status(
        &project.path,
        &config_file,
        database.project_env_observed_state(&project.id)?,
    );

    let (project, mark) = match env {
        Some(ProjectEnvObservedStatus::Failed) => ("failed", Mark::Failure),
        Some(ProjectEnvObservedStatus::Warning) => ("unknown", Mark::Warning),
        _ => ("unknown", Mark::Idle),
    };
    Ok(ProjectListStatus {
        project,
        env: env.map_or("none", ProjectEnvObservedStatus::as_str),
        mark,
        config: Some(config_file.config),
        config_error: None,
        env_detail,
    })
}

fn project_list_item<'a>(
    database: &Database,
    project: &'a ProjectRecord,
    file: ListedConfig,
) -> ExecuteResult<ProjectListItem<'a>> {
    let status = project_list_status(database, project, file)?;
    let env_file = status.config.map(|config| config.env_file.into_string());
    let resources = database.project_managed_resources(&project.id)?;

    Ok(ProjectListItem {
        id: &project.id,
        mode: project.mode.as_str(),
        slug: &project.slug,
        hostname: project.primary_hostname.as_deref(),
        env_file,
        php: project_php_label(project),
        proxy_port: project.proxy_port,
        status: status.project,
        env: status.env,
        config_error: status.config_error,
        env_detail: status.env_detail,
        resources,
        path: project.path.as_str(),
        config_path: project.config_path.as_str(),
    })
}

fn project_php_label(project: &ProjectRecord) -> &str {
    if project.proxy_port.is_some() {
        "none"
    } else {
        project.php_runtime.track.as_deref().unwrap_or("default")
    }
}

fn project_list_env_status(
    project_path: &Utf8Path,
    config_file: &ProjectConfigFile,
    observed: Option<ProjectEnvObservedStateRecord>,
) -> (Option<ProjectEnvObservedStatus>, Option<String>) {
    let has_env_mappings = config_file.config.has_env_mappings();
    let Some(observed) = observed else {
        return (
            has_env_mappings.then_some(ProjectEnvObservedStatus::Pending),
            None,
        );
    };

    let detail = match observed.status {
        ProjectEnvObservedStatus::Warning => {
            let message = match (
                ignored_extension_message(&observed),
                observed.warnings.as_slice(),
            ) {
                (Some(message), _) => Some(message),
                (None, _) if !has_env_mappings => return (None, None),
                (None, []) => observed.message,
                (None, [warning]) => Some(warning.message.clone()),
                (None, warnings) => Some(format!("{} warnings", warnings.len())),
            };
            Some(message.map_or_else(|| "warning".to_string(), |text| format!("warning: {text}")))
        }
        ProjectEnvObservedStatus::Failed => {
            if !has_env_mappings
                && !current_block_error(project_path, config_file, observed.message.as_deref())
            {
                return (None, None);
            }
            observed.message.map(|message| format!("failed: {message}"))
        }
        _ if !has_env_mappings => return (None, None),
        _ => None,
    };
    (Some(observed.status), detail)
}

// Clearing a block needs no mappings. Confirm that a stored error still
// describes the configured env file before showing it.
fn current_block_error(
    project_path: &Utf8Path,
    config_file: &ProjectConfigFile,
    message: Option<&str>,
) -> bool {
    if config_file.exists
        && let Err(ExecuteError::Config(error @ ConfigError::MalformedManagedEnvBlock { .. })) =
            config::validate_managed_env_block::<ExecuteError>(project_path, &config_file.config)
    {
        return message == Some(DaemonError::from(error).to_string().as_str());
    }
    false
}

pub(super) fn ignored_extension_message(
    observed: &ProjectEnvObservedStateRecord,
) -> Option<String> {
    let ignored = observed
        .warnings
        .iter()
        .filter(|warning| warning.kind == "ignored_php_extension")
        .map(|warning| warning.message.as_str())
        .collect::<Vec<_>>();
    (!ignored.is_empty()).then(|| ignored.join("; "))
}
