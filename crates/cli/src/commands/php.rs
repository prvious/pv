use std::collections::HashMap;
use std::process::ExitCode;

use daemon::{DaemonError, block_on};
use platform::hooks::composer_env_overlay;
use protocol::{ProfileAction, ProfileMetrics};
use resources::{
    ArtifactManifestCache, COMPOSER_TRACK, ManagedResourceTrack, TrackName, TrackSelector,
};
use serde::Serialize;
use state::{
    Database, ManagedResourceDesiredState, ProjectRecord, PvPaths, RuntimeLifecycleLock,
    installed_release, php_runtime_input,
};

use super::{PhpAction, current_dir, pv_paths, resource_commands, with_resource_http_client};
use crate::args::{ListArgs, PhpUseArgs};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark, Output, Table};
use crate::progress::DownloadProgressRenderer;

pub(crate) fn use_track(args: PhpUseArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let environment = context.environment;
    let paths = pv_paths(environment)?;
    let requested_track = args.track;
    let selector = TrackSelector::parse(requested_track.as_str())?;
    let commands = resource_commands(&paths, environment)?;
    let jobs_lock = super::acquire_jobs_lock(&paths)?;
    let progress = DownloadProgressRenderer::with_output(&mut context.err);

    if args.global {
        let installed = with_resource_http_client(environment, |client| {
            commands.install_php_pair(selector, client, &progress)
        })?;
        drop(progress);
        let output = &mut context.out;
        let track = installed.php.track().as_str();
        let mut database = Database::open(&paths)?;
        database.record_global_php_default_track(track)?;
        drop(jobs_lock);

        let label = if output.surface.decorated {
            "Global PHP set to "
        } else {
            "Set global PHP track to "
        };
        output.success(Line::field(label, track))?;
        super::write_php_install(&installed, PhpAction::Use, context)?;
        super::request_system_reconciliation(&paths, context)?;

        return Ok(());
    }

    let mut database = Database::open(&paths)?;
    let project = resolve_current_project(&database, environment)?;
    let config = config::ProjectConfigFile::read_from_root(&project.path)?.config;
    if config.active_proxy_port().is_some() {
        return Err(config::ConfigError::ConflictingProxySetting { field: "php" }.into());
    }
    let previous_tracks = database.managed_resource_tracks()?;
    let installed = with_resource_http_client(environment, |client| {
        commands.install_php_pair(selector, client, &progress)
    })?;
    let artifacts_changed = [&installed.php, &installed.frankenphp]
        .into_iter()
        .any(|artifact| {
            !previous_tracks.iter().any(|record| {
                record.resource_name == artifact.resource_name().as_str()
                    && record.track == artifact.track().as_str()
                    && record.desired_state == ManagedResourceDesiredState::Installed
                    && record.current_artifact_path.as_deref()
                        == Some(artifact.current_artifact_path())
            })
        });
    drop(progress);
    let output = &mut context.out;
    let track = installed.php.track().as_str();
    let config_file = config::write_project_php_track(&project.path, &requested_track)?;
    let project =
        database.replace_project_php_runtime(&project.id, &php_runtime_input(track, &[]))?;
    drop(jobs_lock);

    let name = super::project_display_name(&project);
    let label = if output.surface.decorated {
        format!("{name} · PHP ")
    } else {
        format!("Set {name} PHP track to ")
    };
    output.success(Line::field(&label, track))?;
    output.detail(Line::field("Updated Project config: ", config_file.path))?;
    super::write_php_install(&installed, PhpAction::Use, context)?;
    if artifacts_changed {
        super::request_system_reconciliation(&paths, context)?;
    } else {
        block_on(super::request_project_reconciliation(
            &paths, &project, context,
        ))?;
    }

    Ok(())
}

pub(super) fn update(paths: &PvPaths, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let mut progress = DownloadProgressRenderer::with_output(&mut context.err);
    let job =
        block_on(daemon::run_job(paths, "update", "php", &mut progress)).map_err(|error| {
            match error {
                DaemonError::DaemonRejected { message } => {
                    CliError::PhpUpdateFailed { message }.into()
                }
                DaemonError::Io(source) if super::daemon_is_unavailable(&source) => {
                    CliError::PhpUpdateDaemonUnavailable.into()
                }
                error => ExecuteError::from(error),
            }
        })?;
    context.out.success(job.summary)?;
    Ok(())
}

pub(super) fn require_unused(paths: &PvPaths, track: &TrackName) -> ExecuteResult<()> {
    let database = Database::open(paths)?;
    let default_track = effective_global_php_default_track(paths, &database)?;
    let counts = php_project_selection_counts(&database, default_track.as_deref())?;
    let usage_count = counts.get(track.as_str()).copied().unwrap_or(0)
        + i64::from(default_track.as_deref() == Some(track.as_str()));
    if usage_count > 0 {
        return Err(CliError::PhpTrackInUse {
            track: track.to_string(),
            usage_count,
        }
        .into());
    }
    Ok(())
}

pub(super) fn list(
    database: &Database,
    paths: &PvPaths,
    tracks: Vec<ManagedResourceTrack>,
    args: ListArgs,
    output: &mut Output<'_>,
) -> ExecuteResult<()> {
    if tracks.is_empty() {
        if args.json {
            output.json_list("tracks", Vec::<PhpListTrack>::new())?;
        } else {
            output.note("No PHP tracks installed")?;
        }
        return Ok(());
    }

    let default_track = effective_global_php_default_track(paths, database)?;
    let project_counts = php_project_selection_counts(database, default_track.as_deref())?;
    let rows = tracks.iter().map(|track| {
        let name = track.track.as_str();
        PhpListTrack {
            track: name,
            default: default_track.as_deref() == Some(name),
            projects: project_counts.get(name).copied().unwrap_or(0),
            version: track.installed_version.as_str(),
            path: track.current_artifact_path.as_str(),
        }
    });
    if args.json {
        output.json_list("tracks", rows.collect())?;
    } else {
        let mut table = Table::new(&["Track", "Default", "Projects", "Version", "Path"]);
        for row in rows {
            let default = if row.default {
                Line::marked(Mark::Running, "yes")
            } else {
                Line::marked(Mark::Idle, "no")
            };
            table.row(vec![
                Line::from(row.track),
                default,
                Line::from(row.projects.to_string()),
                Line::default().value(row.version),
                Line::from(row.path),
            ]);
        }
        output.table(table)?;
    }
    Ok(())
}

#[derive(Serialize)]
struct PhpListTrack<'a> {
    track: &'a str,
    default: bool,
    projects: i64,
    version: &'a str,
    path: &'a str,
}

pub(super) enum Invocation {
    Php,
    Composer,
    Profile(ProfileMetrics),
}

pub(super) fn shim(
    mut args: Vec<String>,
    invocation: Invocation,
    environment: &dyn Environment,
    runtime_lifecycle_lock: Option<RuntimeLifecycleLock>,
) -> ExecuteResult<ExitCode> {
    let paths = pv_paths(environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let mut env = if matches!(invocation, Invocation::Composer) {
        let tracks = database.managed_resource_tracks()?;
        let release = installed_release(&tracks, "composer", COMPOSER_TRACK)
            .ok_or(CliError::MissingComposer)?;
        let adapter = resources::composer_adapter()?;
        adapter.validate_installation(release)?;
        args.insert(0, adapter.executable_path(release).to_string());
        composer_env_overlay(&paths, environment.var_os("PATH").as_deref())?
    } else {
        Vec::new()
    };

    let runtime = resolve_php_runtime_for_shim(&paths, &database, environment)?;
    let tracks = database.managed_resource_tracks()?;
    let release = installed_release(&tracks, "php", &runtime.track).ok_or_else(|| {
        CliError::MissingPhpTrack {
            track: runtime.track.clone(),
        }
    })?;
    let adapter = resources::php_adapter()?;
    adapter.validate_installation(release)?;
    resources::ensure_php_track_defaults(&paths, &runtime.track)?;
    let loaded_modules =
        resources::resolve_persisted_php_extension_modules(release, &runtime.loaded_extensions)?;
    for (key, value) in resources::php_runtime_environment(
        &paths,
        &runtime.track,
        &runtime.runtime_key,
        release,
        &loaded_modules,
    )? {
        env.push((key.into(), value.into()));
    }
    let executable = adapter.executable_path(release);

    if let Invocation::Profile(metrics) = invocation {
        let project = resolve_current_project(&database, environment)?;
        let extension = release.join(resources::php_extensions::SPX_EXTENSION_PATH);
        if !state::fs::path_is_file(&extension)? {
            return Err(DaemonError::Profile(daemon::profile::MISSING_EXTENSION.to_owned()).into());
        }
        // exec preserves the PID, standard streams, signals and exit status.
        // The daemon receives no arguments. SPX may include them in raw,
        // private metadata, so the viewer redacts command lines by default.
        let action = ProfileAction::Command {
            pid: std::process::id(),
            metrics,
        };
        let status = block_on(daemon::profile::control(&paths, &project.id, action))?;
        let directory = paths.profiles().join(&status.id);
        // The CLI reporter takes its destination from the environment.
        // A later PHP -d option must never redirect it into a web root.
        args.splice(..0, ["-d".into(), format!("extension={extension}")]);
        env.push((
            "PV_SPX_DIRECTORY".into(),
            directory.into_std_path_buf().into_os_string(),
        ));
        let builtins = if metrics == ProfileMetrics::All {
            "1"
        } else {
            "0"
        };
        for (key, value) in [
            ("SPX_ENABLED", "1"),
            ("SPX_REPORT", "full"),
            ("SPX_METRICS", metrics.keys()),
            ("SPX_BUILTINS", builtins),
            ("SPX_AUTO_START", "1"),
            ("SPX_SAMPLING_PERIOD", "0"),
            ("SPX_DEPTH", "0"),
        ] {
            env.push((key.into(), value.into()));
        }
    }

    // Admission covers initialization, not the lifetime of the PHP command.
    drop(runtime_lifecycle_lock);
    environment
        .exec(executable.as_std_path(), &args, &env)
        .map_err(ExecuteError::from)
}

struct PhpShimRuntime {
    track: String,
    runtime_key: String,
    loaded_extensions: Vec<String>,
}

impl PhpShimRuntime {
    fn project(track: String, loaded_extensions: Vec<String>) -> ExecuteResult<Self> {
        Ok(Self {
            runtime_key: state::php_runtime_key(&track, &loaded_extensions)?,
            track,
            loaded_extensions,
        })
    }
}

fn resolve_php_runtime_for_shim(
    paths: &PvPaths,
    database: &Database,
    environment: &dyn Environment,
) -> ExecuteResult<PhpShimRuntime> {
    if let Some(project) = database.nearest_project_for_path(&current_dir(environment)?)? {
        let stored = project.php_runtime;
        let config = match config::ProjectConfigFile::read_from_root(&project.path) {
            Ok(file) => file.config,
            Err(error) => {
                return PhpShimRuntime::project(
                    stored.track.ok_or(error)?,
                    stored.loaded_extensions,
                );
            }
        };
        let track = match &config.php {
            Some(php) => Some(project_shim_track(paths, database, php, stored.track)?),
            None => stored.track,
        };
        if let Some(track) = track {
            let extensions = daemon::resolve_project_php_extensions(database, &config, &track)?;
            let loaded = extensions
                .loaded
                .into_iter()
                .map(|module| module.name)
                .collect();
            return PhpShimRuntime::project(track, loaded);
        }
    }

    let track = default_shim_track(paths, database)?;
    Ok(PhpShimRuntime {
        runtime_key: track.clone(),
        track,
        loaded_extensions: Vec::new(),
    })
}

fn project_shim_track(
    paths: &PvPaths,
    database: &Database,
    php: &config::PhpConfig,
    stored: Option<String>,
) -> ExecuteResult<String> {
    let track = match (php.version_selector(), stored) {
        // An installed Project keeps its resolved `latest` until reconciliation.
        (Some(selector), Some(track))
            if selector == track || TrackSelector::is_reserved_alias(selector) =>
        {
            return Ok(track);
        }
        (Some(selector), _) if TrackSelector::is_reserved_alias(selector) => {
            super::cached_default_track(paths, "php")?
        }
        (Some(selector), _) => selector.to_owned(),
        (None, Some(track)) => {
            let Some(default) = effective_global_php_default_track(paths, database)? else {
                return Ok(track);
            };
            default
        }
        (None, None) => default_shim_track(paths, database)?,
    };
    Ok(TrackName::concrete(track)?.to_string())
}

fn default_shim_track(paths: &PvPaths, database: &Database) -> ExecuteResult<String> {
    match database.global_php_default_track()? {
        Some(track) => Ok(track),
        None => super::cached_default_track(paths, "php"),
    }
}

fn effective_global_php_default_track(
    paths: &PvPaths,
    database: &Database,
) -> ExecuteResult<Option<String>> {
    if let Some(track) = database.global_php_default_track()? {
        return Ok(Some(track));
    }
    if !ArtifactManifestCache::new(paths.downloads())
        .path()
        .exists()
    {
        return Ok(None);
    }
    super::cached_default_track(paths, "php").map(Some)
}

pub(super) fn resolve_current_project(
    database: &Database,
    environment: &dyn Environment,
) -> ExecuteResult<ProjectRecord> {
    let current_dir = current_dir(environment)?;

    match database.nearest_project_for_path(&current_dir)? {
        Some(project) => Ok(project),
        None => Err(super::unresolved_project_error(database, &current_dir)?),
    }
}

fn php_project_selection_counts(
    database: &Database,
    default_track: Option<&str>,
) -> ExecuteResult<HashMap<String, i64>> {
    let mut counts = HashMap::new();
    for project in database.projects()? {
        if let Some(track) = project.php_runtime.track.as_deref().or(default_track) {
            *counts.entry(track.to_owned()).or_default() += 1;
        }
    }
    Ok(counts)
}
