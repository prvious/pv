use std::process::ExitCode;

use ::daemon::MonitorHooks;
use camino::{Utf8Path, Utf8PathBuf};
use platform::{DAEMON_REGISTRATION_NAME, DaemonRegistrationConfig, DaemonRegistrationFileState};
use state::PvPaths;

use super::pv_paths;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Output, Streams};

const RECONCILE_KIND: &str = "reconcile";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum StartReason {
    Setup,
    Enable,
    Restart,
}

pub(super) fn start(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
    reason: StartReason,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    state::fs::ensure_layout(&paths)?;
    let config = DaemonRegistrationConfig::for_paths(&paths);
    let path = daemon_registration_path(environment)?;
    let state = platform::inspect_daemon_registration_file(&path, Some(&config));
    let output = &mut streams.out;
    let restart = reason == StartReason::Restart;

    match state {
        DaemonRegistrationFileState::Current { .. } => {
            if restart && cfg!(target_os = "macos") {
                restart_daemon_without_reconciliation(
                    environment,
                    &paths,
                    &path,
                    DaemonHealthCheck::RequireCompatibleProtocol,
                )?;
            } else {
                #[cfg(target_os = "linux")]
                environment.enable_daemon_registration(&path)?;
                environment.restart_daemon_registration()?;
            }
            if !restart {
                output.note(format!("{DAEMON_REGISTRATION_NAME} already installed"))?;
            }
        }
        DaemonRegistrationFileState::Missing { .. } | DaemonRegistrationFileState::Stale { .. } => {
            if matches!(state, DaemonRegistrationFileState::Stale { .. }) {
                unload_and_wait_for_daemon(environment, &paths)?;
            }
            platform::write_daemon_registration_file(&path, &config)?;
            environment.enable_daemon_registration(&path)?;
            environment.restart_daemon_registration()?;
            output.success(Line::field(
                &format!("{DAEMON_REGISTRATION_NAME} installed: "),
                &path,
            ))?;
        }
        DaemonRegistrationFileState::Conflict { .. }
        | DaemonRegistrationFileState::Unreadable { .. } => {
            return refuse_daemon_registration(&mut streams.err, &state);
        }
    }

    output.success(match (restart, output.surface().decorated()) {
        (true, true) => "PV restarted",
        (true, false) => "Daemon restarted",
        (false, true) => "PV started · starts at login",
        (false, false) => "Daemon started",
    })?;
    ::daemon::wait_until_healthy_blocking(paths.clone())?;
    output.success("Daemon healthy")?;

    // Setup runs its own foreground reconciliation with progress.
    if reason != StartReason::Setup {
        let submitted = ::daemon::submit_job_blocking(paths, RECONCILE_KIND, super::SYSTEM_SCOPE)?;
        super::write_reconciliation_requested(output, &submitted.id)?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn disable(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let path = daemon_registration_path(environment)?;
    let state = platform::inspect_daemon_registration_file(&path, None);
    let output = &mut streams.out;

    match state {
        DaemonRegistrationFileState::Missing { .. } => {
            stop_daemon_and_runtimes(environment)?;
            output.note(if output.surface().decorated() {
                "PV is already disabled".to_string()
            } else {
                format!("{DAEMON_REGISTRATION_NAME} already absent")
            })?;

            Ok(ExitCode::SUCCESS)
        }
        DaemonRegistrationFileState::Current { .. } | DaemonRegistrationFileState::Stale { .. } => {
            stop_daemon_and_runtimes(environment)?;
            environment.remove_daemon_registration(&path)?;
            output.success(if output.surface().decorated() {
                "PV stopped · automatic startup disabled"
            } else {
                "Daemon disabled"
            })?;
            output.success(Line::field(
                &format!("{DAEMON_REGISTRATION_NAME} removed: "),
                &path,
            ))?;

            Ok(ExitCode::SUCCESS)
        }
        DaemonRegistrationFileState::Conflict { .. }
        | DaemonRegistrationFileState::Unreadable { .. } => {
            refuse_daemon_registration(&mut streams.err, &state)
        }
    }
}

fn stop_daemon_and_runtimes(environment: &impl Environment) -> Result<(), ExecuteError> {
    let paths = pv_paths(environment)?;
    unload_and_wait_for_daemon(environment, &paths)?;
    ::daemon::stop_recorded_runtimes_blocking(paths)?;
    Ok(())
}

pub(crate) fn unload_and_wait_for_daemon(
    environment: &impl Environment,
    paths: &PvPaths,
) -> Result<(), ExecuteError> {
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
    ::daemon::stop_recorded_gateway_blocking(paths.clone())?;
    Ok(())
}

pub(crate) fn run() -> Result<ExitCode, ExecuteError> {
    let paths = PvPaths::default_home()?;

    ::daemon::run_blocking(paths, ::daemon::HostIntegration::production())?;

    Ok(ExitCode::SUCCESS)
}

pub(crate) fn run_monitor() -> Result<ExitCode, ExecuteError> {
    let paths = PvPaths::default_home()?;

    ::daemon::run_monitor_blocking(paths, MonitorHooks::default())?;

    Ok(ExitCode::SUCCESS)
}

/// Returns only when the runtime could not start: on success, the runtime replaces this process.
pub(crate) fn run_monitor_gate() -> Result<ExitCode, ExecuteError> {
    ::daemon::run_monitor_gate(&MonitorHooks::default())?;

    Ok(ExitCode::SUCCESS)
}

/// Returns success when PV may touch the registration file; otherwise writes
/// the refusal to stderr and returns failure, for a file PV does not own or
/// cannot read.
fn refuse_daemon_registration(
    stderr: &mut Output<'_>,
    state: &DaemonRegistrationFileState,
) -> Result<ExitCode, ExecuteError> {
    let message = match state {
        DaemonRegistrationFileState::Conflict { path } => {
            format!(
                "{DAEMON_REGISTRATION_NAME} file is not PV-owned; leaving it unchanged\npath: {path}"
            )
        }
        DaemonRegistrationFileState::Unreadable { message, .. } => {
            format!(
                "{DAEMON_REGISTRATION_NAME} file is unreadable; leaving it unchanged\n{message}"
            )
        }
        DaemonRegistrationFileState::Missing { .. }
        | DaemonRegistrationFileState::Current { .. }
        | DaemonRegistrationFileState::Stale { .. } => return Ok(ExitCode::SUCCESS),
    };
    stderr.error(&message)?;

    Ok(ExitCode::FAILURE)
}

fn stop_daemon_registration_if_loaded(environment: &impl Environment) -> Result<(), ExecuteError> {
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
    environment: &impl Environment,
) -> Result<Utf8PathBuf, ExecuteError> {
    Utf8PathBuf::from_path_buf(environment.daemon_registration_path())
        .map_err(|path| CliError::NonUtf8Path { path }.into())
}

/// Unloads the daemon, waits for it to exit, and loads its registration again. launchd opens a
/// LaunchAgent's sockets only when it loads the agent, so this also picks up ports 80 and 443
/// after a conflict cleared.
pub(super) fn restart_daemon_without_reconciliation(
    environment: &impl Environment,
    paths: &PvPaths,
    daemon_registration_path: &Utf8Path,
    health_check: DaemonHealthCheck,
) -> Result<(), ExecuteError> {
    unload_and_wait_for_daemon(environment, paths)?;
    environment.enable_daemon_registration(daemon_registration_path)?;
    state::fs::remove_file_if_exists(&paths.daemon_startup_error())?;
    environment.restart_daemon_registration()?;
    match health_check {
        DaemonHealthCheck::RequireCompatibleProtocol => {
            ::daemon::wait_until_healthy_blocking(paths.clone())?
        }
        DaemonHealthCheck::AcceptProtocolMismatch => {
            ::daemon::wait_until_healthy_allowing_protocol_mismatch_blocking(paths.clone())?;
        }
    }

    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DaemonHealthCheck {
    RequireCompatibleProtocol,
    AcceptProtocolMismatch,
}
