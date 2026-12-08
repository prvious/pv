use std::io;
use std::process::ExitCode;

use camino::Utf8PathBuf;
use platform::hooks::composer_env_overlay;
use resources::{
    ManagedResourceCommands, ManagedResourceUninstallOptions, ResourceAdapter, ResourceHttpClient,
    TargetPlatform, TrackName, TrackSelector, UreqResourceHttpClient,
};
use state::{Database, ManagedResourceDesiredState, PvPaths, RuntimeLifecycleLock, StateError};

use crate::args::{ComposerUninstallArgs, ShimArgs};
use crate::environment::{Environment, artifact_manifest_url};
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Streams};
use crate::progress::DownloadProgressRenderer;
use crate::prompt;

const COMPOSER_TRACK: &str = "2";

pub(crate) fn install(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let commands = resource_commands(&paths, environment)?;
    let jobs_lock = super::acquire_jobs_lock(&paths)?;
    let database = Database::open(&paths)?;
    let selector = php_selector(&database)?;
    let progress = DownloadProgressRenderer::with_output(&mut streams.err);
    let installed = with_resource_http_client(environment, |client| {
        commands.install_composer_with_php_pair_and_progress(selector, client, &progress)
    })?;
    drop(progress);
    drop(jobs_lock);
    let php_pair = installed.php_pair();
    let composer = installed.composer();
    if streams.out.surface().decorated() {
        super::write_revoked_latest_warning(php_pair.php(), &mut streams.err);
        super::write_revoked_latest_warning(php_pair.frankenphp(), &mut streams.err);
        streams.out.success(
            Line::from("PHP ")
                .value(php_pair.php().track().as_str())
                .text(" installed · includes FrankenPHP"),
        )?;
    } else {
        super::write_php_pair_install_lines(php_pair, streams)?;
    }
    super::write_revoked_latest_warning(composer, &mut streams.err);
    let mut summary = Line::field("Installed Composer track ", composer.track());
    if !streams.out.surface().decorated() {
        summary = summary
            .text(" (")
            .value(composer.artifact_version().as_str())
            .text(")");
    }
    streams.out.success(summary)?;
    if streams.out.surface().decorated() {
        streams
            .out
            .detail(Line::from("·  ").value(composer.artifact_version().as_str()))?;
    }
    super::request_system_reconciliation(&paths, streams)?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn update(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let commands = resource_commands(&paths, environment)?;
    let jobs_lock = super::acquire_jobs_lock(&paths)?;
    let progress = DownloadProgressRenderer::with_output(&mut streams.err);
    let updated = with_resource_http_client(environment, |client| {
        commands.update_composer_with_progress(client, &progress)
    })?;
    drop(progress);
    drop(jobs_lock);
    let output = &mut streams.out;

    super::write_revoked_latest_warnings(updated.installs(), &mut streams.err);
    if output.surface().decorated() && updated.installs().len() == 1 {
        output.success(
            Line::from("Composer updated · ")
                .value(updated.installs()[0].artifact_version().as_str()),
        )?;
    } else {
        super::write_updated(output, updated.installs().len(), "Composer track(s)")?;
    }
    if !output.surface().decorated() || updated.installs().len() > 1 {
        for install in updated.installs() {
            output.detail(
                Line::from(format!("{}  ", install.track()))
                    .value(install.artifact_version().as_str()),
            )?;
        }
    }
    super::request_system_reconciliation(&paths, streams)?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn uninstall(
    args: ComposerUninstallArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let commands = resource_commands(&paths, environment)?;
    if args.prune
        && !args.force
        && !prompt::confirm_or(
            environment,
            streams,
            CliError::ComposerPruneRequiresTerminal,
            "Prune PV-owned Composer home and cache?",
            false,
        )?
    {
        super::write_prune_cancelled(&mut streams.out)?;
        return Ok(ExitCode::SUCCESS);
    }
    let options = ManagedResourceUninstallOptions::new()
        .prune(args.prune)
        .force(args.force);
    let removal = commands.uninstall_composer(options)?;
    let output = &mut streams.out;

    let summary = if output.surface().decorated() {
        "Removal requested for Composer track "
    } else {
        "Queued removal for Composer track "
    };
    let displayed = (|| -> io::Result<()> {
        output.success(Line::field(summary, removal.track()))?;
        if !args.prune {
            output.detail(if output.surface().decorated() {
                "·  home and cache preserved"
            } else {
                "home and cache preserved"
            })?;
        }
        Ok(())
    })();
    super::request_system_reconciliation(&paths, streams)?;
    displayed?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn shim(
    args: ShimArgs,
    environment: &impl Environment,
    runtime_lifecycle_lock: Option<RuntimeLifecycleLock>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let database = super::open_database_for_reading(&paths)?;
    let phar = installed_composer_phar(&database)?;
    let mut shim_args = Vec::with_capacity(args.args.len() + 1);
    shim_args.push(phar.to_string());
    shim_args.extend(args.args);
    let env = composer_env_overlay(&paths, environment.var_os("PATH").as_deref())?;

    super::php::shim_with_args_and_env(shim_args, env, environment, runtime_lifecycle_lock)
}

fn php_selector(database: &Database) -> Result<TrackSelector, ExecuteError> {
    if let Some(track) = database.global_php_default_track()? {
        return Ok(TrackSelector::Track(TrackName::new(track)?));
    }

    Ok(TrackSelector::Latest)
}

fn installed_composer_phar(database: &Database) -> Result<Utf8PathBuf, ExecuteError> {
    let Some(record) = database
        .managed_resource_tracks()?
        .into_iter()
        .find(|record| {
            record.resource_name == "composer"
                && record.track == COMPOSER_TRACK
                && record.desired_state == ManagedResourceDesiredState::Installed
                && record.installed_version.is_some()
                && record.current_artifact_path.is_some()
        })
    else {
        return Err(CliError::MissingComposer.into());
    };
    let release = record
        .current_artifact_path
        .ok_or(CliError::MissingComposer)?;
    let adapter = resources::composer_adapter()?;
    adapter.validate_installation(&release)?;

    Ok(adapter.executable_path(&release))
}

fn pv_paths(environment: &impl Environment) -> Result<PvPaths, ExecuteError> {
    let home = environment.home_dir().ok_or(StateError::MissingHome)?;
    let home = Utf8PathBuf::from_path_buf(home).map_err(|path| StateError::NonUtf8Home { path })?;

    Ok(PvPaths::for_home(home))
}

fn resource_commands(
    paths: &PvPaths,
    environment: &impl Environment,
) -> Result<ManagedResourceCommands, ExecuteError> {
    Ok(ManagedResourceCommands::new(
        paths.clone(),
        artifact_manifest_url(environment),
        target_platform(environment)?,
    ))
}

fn target_platform(environment: &impl Environment) -> Result<TargetPlatform, ExecuteError> {
    if let Some(target_platform) = environment.target_platform() {
        return Ok(target_platform);
    }

    Ok(TargetPlatform::current()?)
}

fn with_resource_http_client<T>(
    environment: &impl Environment,
    operation: impl FnOnce(&dyn ResourceHttpClient) -> Result<T, resources::ManagedResourceCommandError>,
) -> Result<T, ExecuteError> {
    if let Some(client) = environment.resource_http_client() {
        return Ok(operation(client)?);
    }

    let client = UreqResourceHttpClient::default();
    Ok(operation(&client)?)
}
