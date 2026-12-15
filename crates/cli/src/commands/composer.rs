use std::io;
use std::process::ExitCode;

use platform::hooks::composer_env_overlay;
use resources::{
    COMPOSER_TRACK, ManagedResourceUninstallOptions, ResourceAdapter, TrackName, TrackSelector,
};
use state::{Database, RuntimeLifecycleLock, installed_release};

use super::{PhpAction, download_resource, pv_paths, resource_commands};
use crate::args::{ComposerUninstallArgs, ShimArgs};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Streams};
use crate::prompt;

pub(crate) fn install(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let installed = download_resource(
        &paths,
        environment,
        &mut streams.err,
        |commands, client, progress| {
            let database = Database::open(&paths)?;
            let selector = php_selector(&database)?;
            Ok(commands.install_composer_with_php_pair(selector, client, progress)?)
        },
    )?;
    super::write_php_install(&installed.php_pair, PhpAction::Install, streams)?;
    super::write_track_install("Composer", &installed.composer, streams)?;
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
        |commands, client, progress| Ok(commands.update_composer(client, progress)?),
    )?;
    super::write_track_update("Composer", &updated.installs, streams)?;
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
    let options = ManagedResourceUninstallOptions {
        prune: args.prune,
        force: args.force,
    };
    commands.uninstall_composer(options)?;
    let output = &mut streams.out;

    let summary = if output.surface().decorated() {
        "Removal requested for Composer track "
    } else {
        "Queued removal for Composer track "
    };
    let displayed = (|| -> io::Result<()> {
        output.success(Line::field(summary, COMPOSER_TRACK))?;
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

    super::php::shim_with_args_and_env(shim_args, env, environment, runtime_lifecycle_lock)
}

fn php_selector(database: &Database) -> Result<TrackSelector, ExecuteError> {
    if let Some(track) = database.global_php_default_track()? {
        return Ok(TrackSelector::Track(TrackName::new(track)?));
    }

    Ok(TrackSelector::Latest)
}
