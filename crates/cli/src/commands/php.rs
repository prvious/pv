use std::collections::HashMap;
use std::ffi::OsString;
use std::process::ExitCode;

use resources::{
    ArtifactManifestCache, ConcreteTrackName, ManagedResourceUninstallOptions, ResourceAdapter,
    ResourceName, TrackName, TrackSelector,
};
use serde::Serialize;
use state::{
    Database, ManagedResourceDesiredState, ProjectRecord, PvPaths, RuntimeLifecycleLock,
    installed_release,
};

use super::{
    PhpAction, current_dir, download_resource, pv_paths, resource_commands,
    with_resource_http_client,
};
use crate::args::{ListArgs, PhpInstallArgs, PhpUninstallArgs, PhpUseArgs, ShimArgs};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Mark, Streams, Table};
use crate::progress::DownloadProgressRenderer;
use crate::prompt;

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

        let label = if output.surface().decorated() {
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
    let label = if output.surface().decorated() {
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

pub(crate) fn install(
    args: PhpInstallArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let selector = match args.track {
        Some(track) => TrackSelector::parse(track)?,
        None => TrackSelector::Latest,
    };
    let installed = download_resource(
        &paths,
        environment,
        &mut streams.err,
        |commands, client, progress| Ok(commands.install_php_pair(selector, client, progress)?),
    )?;
    super::write_php_install(&installed, PhpAction::Install, streams)?;
    super::request_system_reconciliation(&paths, streams)?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn update(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let updated = download_resource(
        &paths,
        environment,
        &mut streams.err,
        |commands, client, progress| Ok(commands.update_php_pairs(client, progress)?),
    )?;
    let output = &mut streams.out;

    super::write_revoked_latest_warnings(&updated.installs, &mut streams.err);
    let what = if output.surface().decorated() {
        "PHP runtime artifacts"
    } else {
        "PHP runtime artifact(s)"
    };
    super::write_updated(output, updated.installs.len(), what)?;
    for install in &updated.installs {
        output.detail(
            Line::from(format!("{} {}  ", install.resource_name(), install.track()))
                .value(install.artifact_version().as_str()),
        )?;
    }
    super::request_system_reconciliation(&paths, streams)?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn uninstall(
    args: PhpUninstallArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let track = TrackName::new(args.track)?;
    let commands = resource_commands(&paths, environment)?;
    if !args.force {
        let database = Database::open(&paths)?;
        let default_track = effective_global_php_default_track(&paths, &database)?;
        let usage_count =
            active_php_selection_usage_count(&database, default_track.as_deref(), &track)?;
        if usage_count > 0 {
            return Err(CliError::PhpTrackInUse {
                track: track.as_str().to_string(),
                usage_count,
            }
            .into());
        }
    }

    if args.prune && !args.force {
        let refusal = CliError::ResourcePruneRequiresTerminal {
            display_name: "PHP",
            resource_name: "php",
            track: track.to_string(),
        };
        let message = format!("Prune PV-owned data for PHP/FrankenPHP track {track}?");
        if !prompt::confirm_or(environment, streams, refusal, &message, false)? {
            super::write_prune_cancelled(&mut streams.out)?;
            return Ok(ExitCode::SUCCESS);
        }
    }

    let options = ManagedResourceUninstallOptions {
        prune: args.prune,
        force: args.force,
    };
    commands.uninstall_php_pair(&track, options)?;
    let output = &mut streams.out;

    if output.surface().decorated() {
        output.success(Line::field(
            "Removal requested for PHP/FrankenPHP track ",
            &track,
        ))?;
    } else {
        output.success(Line::field("Queued removal for PHP track ", &track))?;
        output.success(Line::field("Queued removal for FrankenPHP track ", &track))?;
    }
    super::request_system_reconciliation(&paths, streams)?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn list(
    args: ListArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let php = ResourceName::new("php")?;
    let commands = resource_commands(&paths, environment)?;
    let database = Database::open(&paths)?;
    let tracks = commands.list(Some(&php))?;

    if tracks.is_empty() {
        if args.json {
            streams.out.json(&PhpListOutput { tracks: Vec::new() })?;

            return Ok(ExitCode::SUCCESS);
        }

        streams.out.note("No PHP tracks installed")?;
        return Ok(ExitCode::SUCCESS);
    }

    let default_track = effective_global_php_default_track(&paths, &database)?;
    let project_counts = php_project_selection_counts(&database, default_track.as_deref())?;

    if args.json {
        let tracks = tracks
            .iter()
            .map(|track| {
                let track_name = track.track().as_str();
                PhpListTrack {
                    track: track_name.to_string(),
                    default: default_track.as_deref() == Some(track_name),
                    projects: project_counts.get(track_name).copied().unwrap_or(0),
                    version: track.installed_version().as_str().to_string(),
                    path: track.current_artifact_path().to_string(),
                }
            })
            .collect::<Vec<_>>();
        streams.out.json(&PhpListOutput { tracks })?;

        return Ok(ExitCode::SUCCESS);
    }

    let mut table = Table::new(&["Track", "Default", "Projects", "Version", "Path"]);
    for track in tracks {
        let default = if default_track.as_deref() == Some(track.track().as_str()) {
            Line::marked(Mark::Running, "yes")
        } else {
            Line::marked(Mark::Idle, "no")
        };
        let project_count = project_counts
            .get(track.track().as_str())
            .copied()
            .unwrap_or(0);
        table.row(vec![
            Line::from(track.track().as_str()),
            default,
            Line::from(project_count.to_string()),
            Line::default().value(track.installed_version().as_str()),
            Line::from(track.current_artifact_path().as_str()),
        ]);
    }
    streams.out.table(&table)?;

    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize)]
struct PhpListOutput {
    tracks: Vec<PhpListTrack>,
}

#[derive(Serialize)]
struct PhpListTrack {
    track: String,
    default: bool,
    projects: i64,
    version: String,
    path: String,
}

pub(crate) fn shim(
    args: ShimArgs,
    environment: &impl Environment,
    runtime_lifecycle_lock: Option<RuntimeLifecycleLock>,
) -> Result<ExitCode, ExecuteError> {
    shim_with_args_and_env(args.args, Vec::new(), environment, runtime_lifecycle_lock)
}

pub(crate) fn shim_with_args_and_env(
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
        .exec_with_env(executable.as_std_path(), &args, &env)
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
    Ok(ConcreteTrackName::new(track)?.as_str().to_owned())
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

fn active_php_selection_usage_count(
    database: &Database,
    default_track: Option<&str>,
    track: &TrackName,
) -> Result<i64, ExecuteError> {
    let mut usage_count = 0_i64;
    for project in database.projects()? {
        let project_track = project.php_runtime.track.as_deref().or(default_track);
        if project_track == Some(track.as_str()) {
            usage_count += 1;
        }
    }
    if default_track == Some(track.as_str()) {
        usage_count += 1;
    }

    Ok(usage_count)
}

fn php_project_selection_counts(
    database: &Database,
    default_track: Option<&str>,
) -> Result<HashMap<String, i64>, ExecuteError> {
    let mut counts = HashMap::new();
    for project in database.projects()? {
        let track = if let Some(track) = project.php_runtime.track.as_deref() {
            Some(track)
        } else {
            default_track
        };

        if let Some(track) = track {
            let count = counts.entry(track.to_string()).or_insert(0);
            *count += 1;
        }
    }

    Ok(counts)
}
