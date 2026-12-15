use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use config::{ConfigError, ProjectConfig, ProjectConfigFile, ProjectEnvContext, ProjectHooks};
use daemon::DaemonError;
use resources::TrackSelector;
use serde::Serialize;
use state::{
    Database, LinkProjectInput, LinkProjectStatus, ProjectEnvObservedStateRecord,
    ProjectEnvObservedStatus, ProjectMode, ProjectRecord, RuntimeLifecycleLock, StateError,
};

use super::project_hooks::{self, LinkHookRun};
use super::{current_dir, pv_paths, resolve_project_path};
use crate::args::{LinkArgs, ListArgs, OpenArgs, ProjectEnvArgs, UnlinkArgs};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Mark, Streams, Table, Tone};
use crate::prompt::{self, Choice};

pub(crate) fn link(
    args: LinkArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
    mut runtime_lifecycle_lock: Option<RuntimeLifecycleLock>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let original_project_path = resolve_project_path(args.path.as_deref(), environment)?;
    let config_file = ProjectConfigFile::read_from_root(&original_project_path)?;
    config::validate_project_env_shape(&config_file.config)?;
    let project_path = project_root_from_config_path(&config_file.path)?;
    // Applying a config without mappings can still clear an existing managed block.
    if config_file.exists {
        validate_project_env_block(&project_path, &config_file.config)?;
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
    let mut hooks_enabled = !args.skip_hooks && !config_file.config.hooks.is_empty();
    if hooks_enabled && let Some(project) = &existing {
        refuse_concurrent_hooks(&database, project)?;
    }
    if hooks_enabled {
        hooks_enabled = approve_hooks(
            &mut database,
            &config_file.config.hooks,
            &project_path,
            environment,
            streams,
            "Run them and remember the approval?",
        )?;
        if !hooks_enabled {
            streams.err.warning(
                "Hooks skipped because they aren't approved; run `pv hooks:trust` here in a terminal to review them",
            )?;
        }
    }
    let source_path = match &existing {
        Some(project) => discovered_source_path(&database, project)?,
        None => None,
    };
    let mode = config_file.config.project_mode();
    let explicit_hostname = config_file.config.serve.then_some(args.hostname).flatten();
    let mut primary_hostname = match (explicit_hostname.as_deref(), existing.as_ref()) {
        (Some(hostname), _) => config::normalize_primary_hostname(hostname)?,
        (None, Some(project)) => linked_hostname(project),
        (None, None) => config::hostname_from_project_path(&project_path)?,
    };
    drop(database);
    let mut hook_run = LinkHookRun::new(&paths, &project_path, source_path)?;
    let mut hooks_attempted = false;
    if hooks_enabled && !config_file.config.hooks.prepare.is_empty() {
        hooks_attempted = true;
        let result = project_hooks::run_with_admission(
            &mut hook_run,
            "prepare",
            &config_file.config.hooks.prepare,
            streams,
            &mut runtime_lifecycle_lock,
        )?;
        if let Err(error) = result {
            if let Some(project) = &existing {
                project_hooks::finish_run(&paths, project, Err(error), false)?;
                return Ok(ExitCode::FAILURE);
            }
            return Err(error);
        }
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
            primary_hostname = linked_hostname(&project);
        }
        hook_run.set_source_path(discovered_source_path(&database, &project)?);
    }
    let result = database.link_project_with_mode(
        LinkProjectInput {
            path: project_path.clone(),
            original_path: original_project_path,
            primary_hostname,
            config_path: config_file.path,
            desired_php_track,
        },
        mode,
    )?;
    drop(database);

    let output = &mut streams.out;
    let project_name = if result.project.mode == ProjectMode::ResourceOnly {
        format!("{} (resource-only)", result.project.slug)
    } else if let Some(hostname) = result.project.primary_hostname.as_deref() {
        format!("https://{hostname}")
    } else {
        super::project_display_name(&result.project).to_string()
    };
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
        output.status(
            mark,
            Line::field(&format!("{verb} {project_name} -> "), &result.project.path),
        )?;
    }
    let mut setup_skipped = false;
    let submitted = hook_run.request_reconciliation(&result.project, streams, hooks_enabled);
    let outcome = match submitted {
        Err(error) => {
            hooks_attempted |= hooks_enabled && !config_file.config.hooks.setup.is_empty();
            Err(error)
        }
        Ok(job) if hooks_enabled && !config_file.config.hooks.setup.is_empty() => {
            if let Some(job) = job {
                hooks_attempted = true;
                match hook_run.wait_for_reconciliation(&job.id, streams) {
                    Err(error) => Err(error),
                    Ok(()) => project_hooks::run_with_admission(
                        &mut hook_run,
                        "setup",
                        &config_file.config.hooks.setup,
                        streams,
                        &mut runtime_lifecycle_lock,
                    )?,
                }
            } else {
                setup_skipped = true;
                streams
                    .err
                    .warning("Setup hooks skipped; run `pv link` again after `pv setup`")?;
                Ok(())
            }
        }
        Ok(_) => Ok(()),
    };
    if hooks_attempted {
        project_hooks::finish_run(&paths, &result.project, outcome, !setup_skipped)?;
    } else {
        outcome?;
    }

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn trust_hooks(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let project_path = resolve_project_path(None, environment)?;
    let config_file = ProjectConfigFile::read_from_root(&project_path)?;
    config::validate_project_env_shape(&config_file.config)?;
    if config_file.config.hooks.is_empty() {
        streams
            .out
            .status(Mark::Idle, "No Project hook commands to approve")?;
        return Ok(ExitCode::SUCCESS);
    }
    let project_path = project_root_from_config_path(&config_file.path)?;
    let mut database = Database::open(&pv_paths(environment)?)?;
    if approve_hooks(
        &mut database,
        &config_file.config.hooks,
        &project_path,
        environment,
        streams,
        "Remember the approval without running hooks?",
    )? {
        streams.out.status(
            Mark::Success,
            "All Project hook commands are approved; no hooks were run",
        )?;
    } else {
        streams.err.warning(
            "Hook approval skipped; run `pv hooks:trust` here in a terminal to review the commands",
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Both linking and trust-only review use exact commands and the same default-No prompt.
fn approve_hooks(
    database: &mut Database,
    hooks: &ProjectHooks,
    project_path: &Utf8Path,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
    question: &str,
) -> Result<bool, ExecuteError> {
    let folder = daemon::hook_approval_folder(project_path);
    let commands = hooks
        .prepare
        .iter()
        .chain(&hooks.setup)
        .cloned()
        .collect::<Vec<_>>();
    let unapproved = database.unapproved_hook_commands(&folder, &commands)?;
    if unapproved.is_empty() {
        return Ok(true);
    }
    // The prompt draws on stderr, so the commands it asks about go there too.
    let output = &mut streams.err;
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
    if streams.interactive && prompt::confirm(environment, &streams.out, question, false)? {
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
fn refuse_concurrent_hooks(
    database: &Database,
    project: &ProjectRecord,
) -> Result<(), ExecuteError> {
    if database.held_project_ids()?.contains(&project.id) {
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
) -> Result<Option<Utf8PathBuf>, ExecuteError> {
    let Some(discovered) = database
        .discovered_projects()?
        .into_iter()
        .find(|discovered| discovered.project_id == project.id)
    else {
        return Ok(None);
    };
    Ok(database
        .project_by_id(&discovered.source_project_id)?
        .map(|source| source.path))
}

fn linked_hostname(project: &ProjectRecord) -> String {
    project
        .primary_hostname
        .clone()
        .unwrap_or_else(|| format!("{}.test", project.slug))
}

pub(crate) fn unlink(
    args: UnlinkArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let mut database = Database::open(&paths)?;
    let project = resolve_project(&database, args.hostname.as_deref(), environment)?;
    // Unlinking a source also unlinks the worktree Projects PV discovered for it.
    let project_id = project.id.clone();
    let mut unlinked = vec![project];
    for discovered in database.discovered_projects()? {
        if discovered.source_project_id == project_id
            && let Some(project) = database.project_by_id(&discovered.project_id)?
        {
            unlinked.push(project);
        }
    }
    for project in &unlinked {
        state::fs::remove_dir_all_if_exists(&paths.project_tls_dir(&project.id))?;
    }
    database.unlink_project(&project_id)?;
    for project in &unlinked {
        if streams.out.surface.decorated {
            streams.out.success(Line::field(
                "Unlinked ",
                super::project_display_name(project),
            ))?;
            streams
                .out
                .detail(Line::default().value(project.path.as_str()))?;
        } else {
            streams.out.success(Line::field(
                &format!("Unlinked {} -> ", super::project_display_name(project)),
                &project.path,
            ))?;
        }
    }
    super::request_system_reconciliation(&paths, streams)?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn open(
    args: OpenArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let (project, hostname) = match args.hostname {
        Some(selector) => {
            let project = resolve_project_selector(&database, &selector)?;
            let hostname = served_project_hostname(&project)?.to_string();
            (project, hostname)
        }
        None => resolve_open_project(&database, environment, streams)?,
    };
    let url = format!("https://{hostname}");

    environment.open_url(&url)?;

    let displayed_hostname = if streams.out.surface.decorated {
        hostname.as_str()
    } else {
        super::project_display_name(&project)
    };
    streams.out.success(
        Line::from("Opened ")
            .value(url)
            .text(format!(" for {displayed_hostname}")),
    )?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn env(
    args: ProjectEnvArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let project = resolve_project(&database, args.hostname.as_deref(), environment)?;
    let config_file = ProjectConfigFile::read_from_root(&project.path)?;
    let serves_http = project.mode == ProjectMode::Served && config_file.config.serve;
    if serves_http {
        database
            .validate_project_primary_hostname(&project.id, served_project_hostname(&project)?)?;
        if let Some(port) = config_file.config.active_proxy_port() {
            database.validate_project_proxy_port(&project.id, port)?;
        }
    }
    config::validate_project_env_shape(&config_file.config)?;

    let state = database.project_env_context(&project.id)?;
    let context = ProjectEnvContext::for_project(
        &paths,
        &state.project_id,
        serves_http.then_some(state.primary_hostname.as_deref().unwrap_or_default()),
        state.resources,
    );
    let rendered = config::render_project_env(&config_file.config, &context)?;
    if config_file.config.has_env_mappings() {
        validate_project_env_block(&project.path, &config_file.config)?;
    }

    if args.json {
        streams.out.json(&rendered.values)?;

        return Ok(ExitCode::SUCCESS);
    }

    let content = config::format_project_env(&rendered);
    if content.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }

    write!(streams.out.writer(), "{content}")?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn list(
    args: ListArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let mut projects = database.projects()?;
    projects.sort_by(|left, right| {
        super::project_display_name(left)
            .cmp(super::project_display_name(right))
            .then_with(|| left.id.cmp(&right.id))
    });

    let output = &mut streams.out;
    if args.json {
        let projects = projects
            .into_iter()
            .map(|project| project_list_item(&database, project))
            .collect::<Result<Vec<_>, _>>()?;
        output.json(&ProjectListOutput { projects })?;

        return Ok(ExitCode::SUCCESS);
    }

    if projects.is_empty() {
        output.note("No linked Projects")?;
        if output.surface.decorated {
            output.hint("In your Project directory, run", "pv link")?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    output.report_heading("list", None)?;
    let headers = [
        "Project",
        "Mode",
        "PHP",
        "Status",
        "Resources",
        "Env",
        "Path",
    ];
    let mut table = (!output.surface.decorated).then(|| Table::new(&headers));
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
    for project in &projects {
        let status = project_list_status(&database, project)?;
        let declared_resources = status.config.as_ref().map(|config| config.resources.len());
        let resources =
            declared_resources.map_or_else(|| "unknown".to_owned(), |count| count.to_string());
        if let Some(table) = &mut table {
            table.row(vec![
                Line::from(super::project_display_name(project)),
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
            format!(
                "{} · {}",
                super::project_display_name(project),
                status.project
            ),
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
        output.table(&table)?;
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
    Ok(ExitCode::SUCCESS)
}

fn resolve_open_project(
    database: &Database,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<(ProjectRecord, String), ExecuteError> {
    let current_dir = current_dir(environment)?;
    if let Some(project) = database.nearest_project_for_path(&current_dir)? {
        let hostname = served_project_hostname(&project)?.to_string();
        return Ok((project, hostname));
    }

    if !streams.interactive {
        return Err(super::unresolved_project_error(database, &current_dir)?);
    }

    let mut projects = database
        .projects()?
        .into_iter()
        .filter(|project| project.mode == ProjectMode::Served && project.primary_hostname.is_some())
        .collect::<Vec<_>>();
    projects.sort_by(|left, right| {
        left.primary_hostname
            .cmp(&right.primary_hostname)
            .then_with(|| left.id.cmp(&right.id))
    });
    let project = select_project(projects, environment, streams)?;
    let hostname = served_project_hostname(&project)?.to_string();

    Ok((project, hostname))
}

fn select_project(
    mut projects: Vec<ProjectRecord>,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ProjectRecord, ExecuteError> {
    if projects.is_empty() {
        return Err(CliError::NoServedProjects.into());
    }
    let choices = projects
        .iter()
        .map(|project| Choice::new(super::project_display_name(project), project.path.as_str()))
        .collect::<Vec<_>>();
    let index = prompt::select(environment, &streams.out, "Select a Project", &choices, 0)?;

    Ok(projects.swap_remove(index))
}

fn validate_project_env_block(
    project_path: &Utf8Path,
    project_config: &ProjectConfig,
) -> Result<(), ExecuteError> {
    let env_file_path = config::resolve_project_env_file_path(project_path, project_config)?;
    let existing_env = state::fs::read_optional_to_string(&env_file_path)?;
    config::validate_managed_env_block(existing_env.as_deref())?;

    Ok(())
}

fn resolve_project(
    database: &Database,
    selector: Option<&str>,
    environment: &impl Environment,
) -> Result<ProjectRecord, ExecuteError> {
    if let Some(selector) = selector {
        return resolve_project_selector(database, selector);
    }

    let current_dir = current_dir(environment)?;
    match database.nearest_project_for_path(&current_dir)? {
        Some(project) => Ok(project),
        None => Err(super::unresolved_project_error(database, &current_dir)?),
    }
}

fn resolve_project_selector(
    database: &Database,
    selector: &str,
) -> Result<ProjectRecord, ExecuteError> {
    if selector.contains('.') {
        let hostname = config::normalize_primary_hostname(selector)?;

        return database.project_by_hostname(&hostname)?.ok_or_else(|| {
            CliError::ProjectSelectorNotFound {
                selector: selector.to_string(),
            }
            .into()
        });
    }

    let slug_project = database.project_by_slug(selector)?;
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

    if let Some(project) = slug_project.or(hostname_project) {
        return Ok(project);
    }

    Err(CliError::ProjectSelectorNotFound {
        selector: selector.to_string(),
    }
    .into())
}

fn served_project_hostname(project: &ProjectRecord) -> Result<&str, ExecuteError> {
    if project.mode == ProjectMode::ResourceOnly {
        return Err(CliError::ResourceOnlyProjectCannotOpen {
            project: project.slug.clone(),
        }
        .into());
    }

    project
        .primary_hostname
        .as_deref()
        .ok_or_else(|| StateError::ProjectNotServed {
            project_id: project.id.clone(),
        })
        .map_err(Into::into)
}

fn project_root_from_config_path(config_path: &Utf8Path) -> Result<Utf8PathBuf, ExecuteError> {
    config_path
        .parent()
        .map(Utf8Path::to_path_buf)
        .ok_or_else(|| CliError::ProjectNotResolved.into())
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
struct ProjectListOutput {
    projects: Vec<ProjectListItem>,
}

#[derive(Serialize)]
struct ProjectListItem {
    id: String,
    mode: &'static str,
    slug: String,
    hostname: Option<String>,
    env_file: Option<String>,
    php: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_port: Option<u16>,
    status: &'static str,
    env: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    env_detail: Option<String>,
    resources: Vec<ProjectListResource>,
    path: String,
    config_path: String,
}

#[derive(Serialize)]
struct ProjectListResource {
    resource: String,
    track: String,
}

fn project_list_status(
    database: &Database,
    project: &ProjectRecord,
) -> Result<ProjectListStatus, ExecuteError> {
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
    // An unreadable path falls through to the config read, which reports it on this row alone.
    if matches!(state::fs::path_entry_exists(&project.path), Ok(false)) {
        return invalid(None, None);
    }
    let config_file = match ProjectConfigFile::read_from_root(&project.path) {
        Ok(config_file) => config_file,
        Err(error) => return invalid(None, Some(error.to_string())),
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

fn project_list_item(
    database: &Database,
    project: ProjectRecord,
) -> Result<ProjectListItem, ExecuteError> {
    let status = project_list_status(database, &project)?;
    let env_file = status.config.map(|config| config.env_file.into_string());
    let resources = database
        .project_managed_resources(&project.id)?
        .into_iter()
        .map(|resource| ProjectListResource {
            resource: resource.resource_name,
            track: resource.track,
        })
        .collect();
    let php = project_php_label(&project).to_owned();

    Ok(ProjectListItem {
        id: project.id,
        mode: project.mode.as_str(),
        slug: project.slug,
        hostname: project.primary_hostname,
        env_file,
        php,
        proxy_port: project.proxy_port,
        status: status.project,
        env: status.env,
        config_error: status.config_error,
        env_detail: status.env_detail,
        resources,
        path: project.path.to_string(),
        config_path: project.config_path.to_string(),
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
            validate_project_env_block(project_path, &config_file.config)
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
