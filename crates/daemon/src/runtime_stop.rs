use std::collections::BTreeSet;
use std::io;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use platform::clock::{self, Deadline, Limit};
#[cfg(target_os = "linux")]
use platform::{BootSessionId, current_boot_session_id};
use serde::{Deserialize, Serialize};
use state::{MonitorReservation, PvPaths, StateError, fs};

use crate::supervisor::{PostgresLock, monitor_subject, read_postgres_lock};
use crate::{DaemonError, ProcessSupervisor, RuntimeReconciliationFailure, monitor};

/// How long the previous daemon gets to exit after PV unloads its LaunchAgent.
pub const DAEMON_EXIT_GRACE: Limit = Limit::new("daemon exit", Duration::from_secs(10));
/// How long finding a daemon to stop waits to connect to its socket.
#[cfg(unix)]
const DAEMON_CONNECT_FOR_STOP_TIMEOUT: Limit =
    Limit::new("daemon connect for stop", Duration::from_secs(3));
/// How long stopping the Gateway waits for a monitor that is still starting to publish its record.
const GATEWAY_MONITOR_START: Limit = Limit::new("Gateway monitor startup", Duration::from_secs(10));
const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Captured process identity to wait on after unloading the LaunchAgent.
#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub struct DaemonProcess {
    pid: u32,
    start_identity: platform::ProcessStartIdentity,
    #[cfg(target_os = "linux")]
    boot_session_id: BootSessionId,
}

impl DaemonProcess {
    pub fn wait_for_exit(&self) -> Result<(), DaemonError> {
        let deadline = Deadline::after(&DAEMON_EXIT_GRACE);
        while self.matches_current_process()? && !platform::process_is_zombie(self.pid)? {
            if deadline.is_expired() {
                return Err(DaemonError::RuntimeCleanupUnproven {
                    pid: self.pid,
                    reason: "daemon is still running after its service stopped".to_owned(),
                });
            }
            clock::poll_blocking(Duration::from_millis(25));
        }
        Ok(())
    }

    fn matches_current_process(&self) -> Result<bool, DaemonError> {
        #[cfg(target_os = "linux")]
        if self.boot_session_id != current_boot_session_id()? {
            return Ok(false);
        }
        Ok(platform::inspect_process_start_identity(self.pid)? == Some(self.start_identity))
    }
}

pub(crate) fn record_daemon_process(paths: &PvPaths) -> Result<DaemonProcess, DaemonError> {
    // Shared admission permits concurrent bootstraps. Listener acquisition
    // serializes publication, so repeat the early check after acquiring it.
    require_previous_daemon_exited(paths)?;
    let pid = std::process::id();
    let start_identity = platform::inspect_process_start_identity(pid)?.ok_or_else(|| {
        DaemonError::MissingProcessIdentity {
            name: "daemon".to_owned(),
            pid,
        }
    })?;
    let record = DaemonProcess {
        pid,
        start_identity,
        #[cfg(target_os = "linux")]
        boot_session_id: current_boot_session_id()?,
    };
    fs::write_sensitive_file(
        &paths.daemon_process_record(),
        &serde_json::to_string(&record)?,
    )?;
    Ok(record)
}

fn read_daemon_process_record(paths: &PvPaths) -> Result<Option<DaemonProcess>, DaemonError> {
    let path = paths.daemon_process_record();
    if fs::path_entry_exists(&path)? && !fs::path_is_file(&path)? {
        return Err(DaemonError::InvalidRuntimeRecord { path });
    }
    match fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map(Some)
            .map_err(|source| DaemonError::InvalidDaemonProcessRecord { path, source }),
        Err(state::StateError::Filesystem { source, .. })
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn require_previous_daemon_exited(paths: &PvPaths) -> Result<(), DaemonError> {
    if let Some(record) = read_daemon_process_record(paths)?
        && record.matches_current_process()?
        && !platform::process_is_zombie(record.pid)?
    {
        return Err(DaemonError::RuntimeCleanupUnproven {
            pid: record.pid,
            reason: "previous daemon is still running; its process record must remain available"
                .to_owned(),
        });
    }
    Ok(())
}

/// Captures the daemon before stopping registration, including one whose listener has closed.
pub fn daemon_process_for_stop(paths: &PvPaths) -> Result<Option<DaemonProcess>, DaemonError> {
    platform::require_capability(platform::PlatformCapability::DaemonIpc)?;
    if let Some(record) = read_daemon_process_record(paths)?
        && record.matches_current_process()?
    {
        if verify_daemon_process(paths, record.pid)?.start_identity != record.start_identity {
            return Err(DaemonError::RuntimeProcessIdentityChanged { pid: record.pid });
        }
        return Ok(Some(record));
    }
    #[cfg(unix)]
    return super::build_runtime()?.block_on(async {
        match clock::timeout(&DAEMON_CONNECT_FOR_STOP_TIMEOUT, crate::ipc::connect(paths)).await {
            Ok(Ok(stream)) => {
                let peer_pid = stream
                    .peer_cred()?
                    .pid()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .ok_or_else(|| DaemonError::InvalidRuntimeRecord {
                        path: paths.daemon_socket(),
                    })?;
                let identity = verify_daemon_process(paths, peer_pid)?;
                Ok(Some(DaemonProcess {
                    pid: peer_pid,
                    start_identity: identity.start_identity,
                    #[cfg(target_os = "linux")]
                    boot_session_id: current_boot_session_id()?,
                }))
            }
            Ok(Err(DaemonError::Io(error)))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Ok(Err(error)) => Err(error),
            Err(error) => Err(io::Error::new(io::ErrorKind::TimedOut, error).into()),
        }
    });
    #[cfg(not(unix))]
    Ok(None)
}

fn verify_daemon_process(
    paths: &PvPaths,
    pid: u32,
) -> Result<platform::ProcessIdentity, DaemonError> {
    let identity = platform::inspect_process_identity(pid)?
        .ok_or(DaemonError::RuntimeProcessIdentityChanged { pid })?;
    // procfs reports the resolved executable, with " (deleted)" appended once the release is
    // replaced, so compare it with the resolved binaries directory.
    #[cfg(target_os = "linux")]
    let binaries = fs::canonicalize(paths.bin())?;
    #[cfg(not(target_os = "linux"))]
    let binaries = paths.bin();
    if identity.arguments != ["daemon:run"] || !identity.executable.starts_with(binaries) {
        return Err(DaemonError::RuntimeProcessIdentityChanged { pid });
    }
    Ok(identity)
}

/// Stops recorded runtimes without opening the database or loading artifacts.
/// The caller must first close lifecycle admission and verify daemon termination.
pub fn stop_recorded_runtimes_blocking(paths: PvPaths) -> Result<(), DaemonError> {
    super::build_runtime()?.block_on(stop_recorded_runtimes(paths))
}

/// Stops exact recorded runtimes without opening the database.
/// The caller must hold exclusive lifecycle admission and verify daemon termination.
pub async fn stop_recorded_runtimes(paths: PvPaths) -> Result<(), DaemonError> {
    platform::require_capability(platform::PlatformCapability::ProcessContainment)?;
    if !fs::path_entry_exists(paths.run())? {
        return require_runtimes_stopped(&paths);
    }
    require_directory(paths.run())?;
    let _jobs_lock = state::JobsLock::acquire(&paths)?;
    let records = runtime_records(&paths)?;
    let supervisor = ProcessSupervisor::new(paths.clone());
    let mut failures = Vec::new();
    let mut stopped_subjects = BTreeSet::new();
    // A published monitor record is enough even when the runtime metadata was never written.
    for subject in monitor::recorded_monitor_subjects(&paths)? {
        match supervisor.stop_monitored_for_shutdown(&subject).await {
            Ok(true) => {
                stopped_subjects.insert(subject);
            }
            Ok(false) => {}
            Err(error) => failures.push(RuntimeReconciliationFailure::new(subject, error)),
        }
    }
    // Only proofs remain once a monitored runtime is gone; one still running keeps them.
    for metadata_path in records {
        let subject = monitor_subject(&paths, &metadata_path)?;
        if let Err(error) = remove_record_without_monitor(
            &paths,
            &supervisor,
            &metadata_path,
            &subject,
            stopped_subjects.contains(&subject),
        ) {
            failures.push(RuntimeReconciliationFailure::new(
                metadata_path.to_string(),
                error,
            ));
        }
    }
    if failures.is_empty() {
        require_runtimes_stopped(&paths)
    } else {
        Err(DaemonError::RuntimeStopFailures { failures })
    }
}

/// Checks for pending monitor starts and live Postgres clusters after the daemon has stopped.
/// The caller must hold exclusive lifecycle admission.
pub fn require_runtimes_stopped(paths: &PvPaths) -> Result<(), DaemonError> {
    MonitorReservation::require_none_held(paths).map_err(shutdown_reservation_error)?;
    // A monitor may have published and exited since the initial shutdown scan. Read records
    // after checking reservations, as publication precedes permission for a runtime to start.
    if !monitor::recorded_monitor_subjects(paths)?.is_empty() {
        return Err(DaemonError::RuntimeStillStarting);
    }
    for track in fs::read_dir_paths(&paths.resources().join("postgres"))? {
        if fs::path_is_directory(&track)?
            && let Some(PostgresLock::Live(path)) = read_postgres_lock(&track.join("data"))?
        {
            return Err(DaemonError::PostgresDataMayBeInUse { path });
        }
    }
    Ok(())
}

fn shutdown_reservation_error(error: StateError) -> DaemonError {
    match error {
        StateError::CoordinationLockHeld { .. } => DaemonError::RuntimeStillStarting,
        error => error.into(),
    }
}

/// Stops the recorded Gateway, so it no longer holds ports 80 and 443 when launchd opens them for
/// a newly loaded LaunchAgent. The caller must verify daemon termination first; the next daemon
/// starts a fresh Gateway on the new sockets.
pub fn stop_recorded_gateway_blocking(paths: PvPaths) -> Result<(), DaemonError> {
    super::build_runtime()?.block_on(stop_recorded_gateway(paths))
}

async fn stop_recorded_gateway(paths: PvPaths) -> Result<(), DaemonError> {
    if !fs::path_entry_exists(paths.run())? {
        return Ok(());
    }
    let metadata_path = paths.gateway_runtime_metadata();
    let subject = monitor_subject(&paths, &metadata_path)?;
    let supervisor = ProcessSupervisor::new(paths.clone());
    // A monitor that is still starting holds the listeners and its reservation before it publishes
    // the record a stop needs, so stop until no monitor holds the reservation.
    let deadline = Deadline::after(&GATEWAY_MONITOR_START);
    let mut stop_proven = false;
    loop {
        stop_proven |= supervisor.stop_monitored_for_shutdown(&subject).await?;
        match MonitorReservation::acquire(&paths, &subject) {
            Ok(_reservation) => break,
            Err(StateError::CoordinationLockHeld { .. }) if !deadline.is_expired() => {
                clock::poll(MONITOR_POLL_INTERVAL).await;
            }
            Err(error) => return Err(error.into()),
        }
    }

    remove_record_without_monitor(&paths, &supervisor, &metadata_path, &subject, stop_proven)
}

fn remove_record_without_monitor(
    paths: &PvPaths,
    supervisor: &ProcessSupervisor,
    metadata_path: &Utf8Path,
    subject: &str,
    stop_proven: bool,
) -> Result<(), DaemonError> {
    if monitor::recorded_monitor_instance(paths, subject)?.is_some() {
        return Ok(());
    }
    let _reservation =
        MonitorReservation::acquire(paths, subject).map_err(shutdown_reservation_error)?;
    if monitor::recorded_monitor_instance(paths, subject)?.is_some() {
        return Ok(());
    }
    if !stop_proven {
        supervisor.require_no_unmonitored_runtime(metadata_path, subject)?;
    }
    Ok(fs::remove_file_if_exists(metadata_path)?)
}

/// The path of every runtime's JSON record.
fn runtime_records(paths: &PvPaths) -> Result<BTreeSet<Utf8PathBuf>, DaemonError> {
    let mut records = BTreeSet::new();
    let gateway = paths.gateway_runtime_metadata();
    if fs::path_entry_exists(&gateway)? {
        records.insert(gateway);
    }
    collect_records(&paths.run().join("workers"), &mut records)?;
    let resources = paths.run().join("resources");
    if fs::path_entry_exists(&resources)? {
        require_directory(&resources)?;
    }
    for resource in fs::read_dir_paths(&resources)? {
        // Sockets, such as MySQL's, are ancillary entries, not runtime record directories.
        if resource.extension() == Some("sock") {
            continue;
        }
        // MySQL keeps its initialization SQL beside the per-resource directories.
        if fs::path_is_file(&resource)? && resource.extension() != Some("json") {
            continue;
        }
        require_directory(&resource)?;
        collect_records(&resource, &mut records)?;
    }

    Ok(records)
}

fn collect_records(
    directory: &Utf8Path,
    records: &mut BTreeSet<Utf8PathBuf>,
) -> Result<(), DaemonError> {
    if !fs::path_entry_exists(directory)? {
        return Ok(());
    }
    require_directory(directory)?;
    for path in fs::read_dir_paths(directory)? {
        if path.extension() == Some("json") {
            if !fs::path_is_file(&path)? {
                return Err(DaemonError::InvalidRuntimeRecord { path });
            }
            records.insert(path);
        }
    }
    Ok(())
}

fn require_directory(path: &Utf8Path) -> Result<(), DaemonError> {
    if !fs::path_is_directory(path)? {
        return Err(DaemonError::InvalidRuntimeRecord {
            path: path.to_owned(),
        });
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Child;
    use std::time::Duration;

    use platform::clock::{self, real};

    use anyhow::{Result, ensure};
    use camino_tempfile::tempdir;
    use pv_fake::{EventKind, Persona, install};
    use state::{PvPaths, fs};

    use super::verify_daemon_process;

    #[expect(
        clippy::disallowed_types,
        reason = "native identity test starts a controlled fake daemon"
    )]
    type TestCommand = std::process::Command;

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _kill_result = self.0.kill();
            let _wait_result = self.0.wait();
        }
    }

    #[test]
    fn daemon_identity_accepts_a_symlinked_home_and_a_replaced_binary() -> Result<()> {
        let directory = tempdir()?;
        let home = directory.path().join("actual-home");
        let linked_home = directory.path().join("linked-home");
        fs::ensure_user_dir(&home)?;
        fs::symlink_file(&home, &linked_home)?;
        let paths = PvPaths::for_home(&linked_home);
        let fake = install(&paths.bin().join("fake-daemon"), Persona::LongRunning)?;
        let child = ChildGuard(
            TestCommand::new(fake.executable())
                .arg("daemon:run")
                .spawn()?,
        );
        let deadline = real::now() + Duration::from_secs(5);
        while !fake
            .events()?
            .into_iter()
            .any(|event| matches!(event.kind, EventKind::Started { .. }))
        {
            ensure!(real::now() < deadline, "fake daemon never started");
            clock::poll_blocking(Duration::from_millis(10));
        }

        let identity = verify_daemon_process(&paths, child.0.id())?;
        assert_eq!(identity.arguments, ["daemon:run"]);

        fs::delete_file(fake.executable())?;
        let mut expected_identity = identity;
        expected_identity.executable = format!("{} (deleted)", expected_identity.executable).into();
        assert_eq!(
            verify_daemon_process(&paths, child.0.id())?,
            expected_identity
        );
        Ok(())
    }
}
