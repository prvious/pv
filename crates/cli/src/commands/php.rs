use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::process::ExitCode;

use platform::hooks::composer_env_overlay;
use resources::{
    ArtifactManifestCache, COMPOSER_TRACK, ManagedResourceInstall, ManagedResourceTrack, TrackName,
    TrackSelector,
};
use serde::Serialize;
use state::{
    Database, ManagedResourceDesiredState, ProjectRecord, PvPaths, RuntimeLifecycleLock,
    installed_release,
};

use super::{PhpAction, current_dir, pv_paths, resource_commands, with_resource_http_client};
use crate::args::{ListArgs, PhpUseArgs, ShimArgs};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Mark, Output, Streams, Table};
use crate::progress::DownloadProgressRenderer;

pub(crate) fn use_track(
    args: PhpUseArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let requested_track = args.track;
    let selector = TrackSelector::parse(requested_track.as_str())?;
    let commands = resource_commands(&paths, environment)?;
    let jobs_lock = super::acquire_jobs_lock(&paths)?;
    let progress = DownloadProgressRenderer::with_output(&mut streams.err);

    if args.global {
        let installed = with_resource_http_client(environment, |client| {
            commands.install_php_pair(selector, client, &progress)
        })?;
        drop(progress);
        let output = &mut streams.out;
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
        super::write_php_install(&installed, PhpAction::Use, streams)?;
        super::request_system_reconciliation(&paths, streams)?;

        return Ok(ExitCode::SUCCESS);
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
    let output = &mut streams.out;
    let track = installed.php.track().as_str();
    let config_file = config::write_project_php_track(&project.path, &requested_track)?;
    let project = database.replace_project_desired_php_track(&project.id, Some(track))?;
    drop(jobs_lock);

    let name = super::project_display_name(&project);
    let label = if output.surface.decorated {
        format!("{name} · PHP ")
    } else {
        format!("Set {name} PHP track to ")
    };
    output.success(Line::field(&label, track))?;
    output.detail(Line::field("Updated Project config: ", config_file.path))?;
    super::write_php_install(&installed, PhpAction::Use, streams)?;
    if artifacts_changed {
        super::request_system_reconciliation(&paths, streams)?;
    } else {
        super::request_project_reconciliation(&paths, &project, streams)?;
    }

    Ok(ExitCode::SUCCESS)
}

pub(super) fn write_update(
    installs: &[ManagedResourceInstall],
    streams: &mut Streams<'_>,
) -> io::Result<()> {
    let output = &mut streams.out;

    super::write_revoked_latest_warnings(installs, &mut streams.err);
    let what = if output.surface.decorated {
        "PHP runtime artifacts"
    } else {
        "PHP runtime artifact(s)"
    };
    super::write_updated(output, installs.len(), what)?;
    for install in installs {
        output.detail(
            Line::from(format!("{} {}  ", install.resource_name(), install.track()))
                .value(install.artifact_version().as_str()),
        )?;
    }
    Ok(())
}

pub(super) fn require_unused(paths: &PvPaths, track: &TrackName) -> Result<(), ExecuteError> {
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
) -> Result<ExitCode, ExecuteError> {
    if tracks.is_empty() {
        if args.json {
            output.json(&PhpListOutput { tracks: Vec::new() })?;
        } else {
            output.note("No PHP tracks installed")?;
        }
        return Ok(ExitCode::SUCCESS);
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
        output.json(&PhpListOutput {
            tracks: rows.collect(),
        })?;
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
        output.table(&table)?;
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize)]
struct PhpListOutput<'a> {
    tracks: Vec<PhpListTrack<'a>>,
}

#[derive(Serialize)]
struct PhpListTrack<'a> {
    track: &'a str,
    default: bool,
    projects: i64,
    version: &'a str,
    path: &'a str,
}

pub(crate) fn composer_shim(
    args: ShimArgs,
    environment: &impl Environment,
    runtime_lifecycle_lock: Option<RuntimeLifecycleLock>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let tracks = database.managed_resource_tracks()?;
    let release =
        installed_release(&tracks, "composer", COMPOSER_TRACK).ok_or(CliError::MissingComposer)?;
    let adapter = resources::composer_adapter()?;
    adapter.validate_installation(release)?;
    let phar = adapter.executable_path(release);
    let mut shim_args = Vec::with_capacity(args.args.len() + 1);
    shim_args.push(phar.to_string());
    shim_args.extend(args.args);
    let env = composer_env_overlay(&paths, environment.var_os("PATH").as_deref())?;

    shim_with_args_and_env(shim_args, env, environment, runtime_lifecycle_lock)
}

pub(crate) fn shim(
    args: ShimArgs,
    environment: &impl Environment,
    runtime_lifecycle_lock: Option<RuntimeLifecycleLock>,
) -> Result<ExitCode, ExecuteError> {
    shim_with_args_and_env(args.args, Vec::new(), environment, runtime_lifecycle_lock)
}

fn shim_with_args_and_env(
    args: Vec<String>,
    mut env: Vec<(OsString, OsString)>,
    environment: &impl Environment,
    runtime_lifecycle_lock: Option<RuntimeLifecycleLock>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let database = super::open_database_for_reading(&paths)?;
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
    env.extend(resources::php_runtime_exec_environment(
        &paths,
        &runtime.track,
        &runtime.runtime_key,
        release,
        &loaded_modules,
    )?);
    let executable = adapter.executable_path(release);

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
    fn project(track: String, loaded_extensions: Vec<String>) -> Result<Self, ExecuteError> {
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
    environment: &impl Environment,
) -> Result<PhpShimRuntime, ExecuteError> {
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
) -> Result<String, ExecuteError> {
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

fn default_shim_track(paths: &PvPaths, database: &Database) -> Result<String, ExecuteError> {
    match database.global_php_default_track()? {
        Some(track) => Ok(track),
        None => super::cached_default_track(paths, "php"),
    }
}

fn effective_global_php_default_track(
    paths: &PvPaths,
    database: &Database,
) -> Result<Option<String>, ExecuteError> {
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

fn resolve_current_project(
    database: &Database,
    environment: &impl Environment,
) -> Result<ProjectRecord, ExecuteError> {
    let current_dir = current_dir(environment)?;

    match database.nearest_project_for_path(&current_dir)? {
        Some(project) => Ok(project),
        None => Err(super::unresolved_project_error(database, &current_dir)?),
    }
}

fn php_project_selection_counts(
    database: &Database,
    default_track: Option<&str>,
) -> Result<HashMap<String, i64>, ExecuteError> {
    let mut counts = HashMap::new();
    for project in database.projects()? {
        if let Some(track) = project.php_runtime.track.as_deref().or(default_track) {
            *counts.entry(track.to_owned()).or_default() += 1;
        }
    }
    Ok(counts)
}
