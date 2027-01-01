use std::io::ErrorKind;

use ::daemon::{DaemonError, ProtocolCheck, block_on, health, submit_job, wait_until_healthy};
use camino::{Utf8Path, Utf8PathBuf};
use platform::{
    DAEMON_REGISTRATION_NAME, DaemonRegistrationConfig, DaemonRegistrationFileState as Registration,
};
use state::PvPaths;

use super::pv_paths;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Output};

const RECONCILE_KIND: &str = "reconcile";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum StartReason {
    Setup,
    Enable,
    Restart,
}

pub(super) fn start(context: &mut CommandContext<'_>, reason: StartReason) -> ExecuteResult<()> {
    let environment = context.environment;
    let paths = pv_paths(environment)?;
    state::fs::ensure_layout(&paths)?;
    let config = DaemonRegistrationConfig::for_paths(&paths);
    let path = daemon_registration_path(environment)?;
    let state = editable_registration(&path, Some(&config), &mut context.err)?;
    let output = &mut context.out;
    let restart = reason == StartReason::Restart;

    if matches!(state, Registration::Current { .. }) {
        if restart && cfg!(target_os = "macos") {
            restart_daemon_without_reconciliation(
                environment,
                &paths,
                &path,
                ProtocolCheck::Current,
            )?;
        } else {
            #[cfg(target_os = "linux")]
            environment.enable_daemon_registration(&path)?;
            environment.restart_daemon_registration()?;
        }
        if !restart {
            output.note(format!("{DAEMON_REGISTRATION_NAME} already installed"))?;
        }
    } else {
        if matches!(state, Registration::Stale { .. }) {
            unload_and_wait_for_daemon(environment, &paths)?;
        }
        platform::write_daemon_registration_file(&path, &config)?;
        register_and_start_daemon(environment, &path)?;
        output.success(Line::field(
            &format!("{DAEMON_REGISTRATION_NAME} installed: "),
            &path,
        ))?;
    }

    output.success(match (restart, output.surface.decorated) {
        (true, true) => "PV restarted",
        (true, false) => "Daemon restarted",
        (false, true) => "PV started · starts at login",
        (false, false) => "Daemon started",
    })?;
    block_on(wait_until_healthy(&paths, ProtocolCheck::Current))?;
    output.success("Daemon healthy")?;

    // Setup runs its own foreground reconciliation with progress.
    if reason != StartReason::Setup {
        let job_id = block_on(submit_job(&paths, RECONCILE_KIND, super::SYSTEM_SCOPE))?;
        super::write_reconciliation_requested(output, &job_id)?;
    }
    Ok(())
}

pub(crate) fn disable(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let environment = context.environment;
    let path = daemon_registration_path(environment)?;
    let state = editable_registration(&path, None, &mut context.err)?;
    let paths = pv_paths(environment)?;
    unload_and_wait_for_daemon(environment, &paths)?;
    block_on(::daemon::stop_recorded_runtimes(&paths))?;

    let output = &mut context.out;
    if matches!(state, Registration::Missing { .. }) {
        output.note(if output.surface.decorated {
            "PV is already disabled".to_string()
        } else {
            format!("{DAEMON_REGISTRATION_NAME} already absent")
        })?;
    } else {
        environment.remove_daemon_registration(&path)?;
        output.success(if output.surface.decorated {
            "PV stopped · automatic startup disabled"
        } else {
            "Daemon disabled"
        })?;
        output.success(Line::field(
            &format!("{DAEMON_REGISTRATION_NAME} removed: "),
            &path,
        ))?;
    }
    Ok(())
}

pub(crate) fn unload_and_wait_for_daemon(
    environment: &dyn Environment,
    paths: &PvPaths,
) -> ExecuteResult<()> {
    let daemon = environment.daemon_process_for_stop(paths)?;
    stop_daemon_registration_if_loaded(environment)?;
    // Startup can publish the daemon identity while the registration is stopping.
    let daemon = match daemon {
        Some(daemon) => Some(daemon),
        None => environment.daemon_process_for_stop(paths)?,
    };
    if let Some(daemon) = daemon {
        daemon.wait_for_exit()?;
    }
    // A running Gateway would keep launchd's sockets on ports 80 and 443, and launchd couldn't
    // open new ones when the LaunchAgent loads again. The next daemon starts the Gateway again, so
    // `.test` is down for a few seconds; workers and resources keep running.
    #[cfg(target_os = "macos")]
    block_on(::daemon::stop_recorded_gateway(paths))?;
    Ok(())
}

/// Refuse foreign or unreadable registrations before stopping a daemon or changing its files.
fn editable_registration(
    path: &Utf8Path,
    config: Option<&DaemonRegistrationConfig>,
    stderr: &mut Output<'_>,
) -> ExecuteResult<Registration> {
    let state = platform::inspect_daemon_registration_file(path, config);
    let message = match state {
        Registration::Conflict { path } => {
            format!(
                "{DAEMON_REGISTRATION_NAME} file is not PV-owned; leaving it unchanged\npath: {path}"
            )
        }
        Registration::Unreadable { message, .. } => {
            format!(
                "{DAEMON_REGISTRATION_NAME} file is unreadable; leaving it unchanged\n{message}"
            )
        }
        Registration::Missing { .. }
        | Registration::Current { .. }
        | Registration::Stale { .. } => return Ok(state),
    };
    stderr.error(&message)?;

    Err(ExecuteError::Reported)
}

fn stop_daemon_registration_if_loaded(environment: &dyn Environment) -> ExecuteResult<()> {
    match environment.stop_daemon_registration() {
        Ok(()) => Ok(()),
        Err(error) if daemon_registration_is_already_stopped(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn daemon_registration_is_already_stopped(error: &platform::PlatformError) -> bool {
    let platform::PlatformError::LaunchAgent(message) = error else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    [
        "already unloaded",
        "not loaded",
        "not running",
        "no such process",
    ]
    .iter()
    .any(|reason| message.contains(reason))
}

pub(super) fn daemon_registration_path(
    environment: &dyn Environment,
) -> ExecuteResult<Utf8PathBuf> {
    Utf8PathBuf::from_path_buf(environment.daemon_registration_path())
        .map_err(|path| CliError::NonUtf8Path { path }.into())
}

pub(super) enum SocketHealth {
    Missing,
    Healthy,
    Denied,
    Unhealthy(DaemonError),
}

pub(super) fn inspect_daemon(
    environment: &dyn Environment,
    paths: &PvPaths,
) -> ExecuteResult<(Registration, SocketHealth)> {
    let path = daemon_registration_path(environment)?;
    let registration = platform::inspect_daemon_registration_file(&path, None);
    let socket = if paths.daemon_socket().exists() {
        match block_on(health(paths)) {
            Ok(()) => SocketHealth::Healthy,
            // A sandbox can deny access even when the daemon is healthy.
            Err(DaemonError::Io(error)) if error.kind() == ErrorKind::PermissionDenied => {
                SocketHealth::Denied
            }
            Err(error) => SocketHealth::Unhealthy(error),
        }
    } else {
        SocketHealth::Missing
    };
    Ok((registration, socket))
}

/// Unloads the daemon, waits for it to exit, and loads its registration again. launchd opens a
/// LaunchAgent's sockets only when it loads the agent, so this also picks up ports 80 and 443
/// after a conflict cleared.
pub(super) fn restart_daemon_without_reconciliation(
    environment: &dyn Environment,
    paths: &PvPaths,
    daemon_registration_path: &Utf8Path,
    protocol: ProtocolCheck,
) -> ExecuteResult<()> {
    unload_and_wait_for_daemon(environment, paths)?;
    // The new daemon writes this file when it can't start, so clear it before launchd starts one.
    state::fs::remove_file_if_exists(&paths.daemon_startup_error())?;
    register_and_start_daemon(environment, daemon_registration_path)?;
    block_on(wait_until_healthy(paths, protocol))?;
    Ok(())
}

/// Starts a daemon that isn't loaded. launchd starts a LaunchAgent as soon as it loads it. A
/// `kickstart -k` would kill that new daemon, and launchd starts a job only once in 10 seconds.
fn register_and_start_daemon(environment: &dyn Environment, path: &Utf8Path) -> ExecuteResult<()> {
    environment.enable_daemon_registration(path)?;
    #[cfg(target_os = "linux")]
    environment.restart_daemon_registration()?;
    Ok(())
}
