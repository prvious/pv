#[cfg(test)]
mod artifact_fixture;
pub mod caddy_admin;
mod client;
mod dns;
mod error;
pub mod gateway;
pub mod gateway_config;
mod health;
mod hooks;
mod host;
mod ipc;
mod jobs;
mod managed_resources;
mod monitor;
mod project_env;
mod reconciliation;
mod runtime_stop;
mod server;
mod structured_log;
pub mod supervisor;
#[cfg(test)]
#[path = "../tests/it/host.rs"]
mod test_host;
mod watcher;
mod worktrees;
#[cfg(test)]
mod worktrees_tests;

use std::future::Future;
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use state::{Database, PvPaths, StateError};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub use caddy_admin::{
    CADDY_ADMIN_REQUEST_TIMEOUT, CaddyAdminError, CaddyAdminOperation, CaddyLoad,
    MAX_RESPONSE_DETAIL_BYTES, load_caddyfile, wait_until_ready,
};
#[cfg(windows)]
pub use client::restart_php_workers_after_trust_change;
pub use client::{
    CompletedJob, DAEMON_RESPONSE_TIMEOUT, JobDownloadProgress, JobEventHandler, ProtocolCheck,
    health, managed_resource_update_check, run_job, submit_job, wait_until_healthy,
};
pub use dns::dns_port_available;
pub use error::{DaemonError, Result};
pub use health::RUNTIME_HEALTH_SCAN;
#[cfg(target_os = "macos")]
pub use host::OpenSslCaHost;
pub use host::{
    DnsRepair, GatewayListenerHolder, HostIntegration, gateway_failure_is_port_conflict,
};
pub use jobs::JobSuccess;
pub use managed_resources::RuntimeCatalog;
pub use monitor::{
    LiveRuntime, MONITOR_RUN_COMMAND, MonitorCleanup, MonitorErrorKind, MonitorExit, MonitorHooks,
    MonitorPause, MonitorStart, MonitorState, MonitorStop, live_runtime, monitor_state,
    recorded_monitor_instance, recorded_monitor_subjects, recover_monitor, release_monitor,
    run_monitor_blocking, start_monitor, stop_monitor,
};
#[cfg(unix)]
pub use monitor::{MONITOR_GATE_COMMAND, run_monitor_gate};
pub use project_env::resolve_project_php_extensions;
pub use protocol::PROTOCOL_VERSION;
pub use reconciliation::{ReconciliationScope, ReconciliationScopeParseError};
pub use runtime_stop::{
    DAEMON_EXIT_GRACE, DaemonProcess, daemon_process_for_stop, require_runtimes_stopped,
    stop_recorded_gateway, stop_recorded_runtimes,
};
pub use structured_log::ReconciliationPhaseLog;
pub use supervisor::{
    ManagedProcess, OwnedRuntime, ProcessSpec, READINESS_PROBE_TIMEOUT, ReadinessCheck, StopSignal,
};
pub use worktrees::hook_approval_folder;

fn random_hex() -> std::result::Result<String, getrandom::Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

#[derive(Debug)]
pub struct RunningDaemon {
    paths: PvPaths,
    server: DaemonTask,
    dns: DaemonTask,
}

#[derive(Debug)]
struct DaemonTask {
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<()>>,
}

impl DaemonTask {
    fn spawn<F>(run: impl FnOnce(oneshot::Receiver<()>) -> F) -> Self
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let (shutdown, receiver) = oneshot::channel();
        Self {
            shutdown,
            task: tokio::spawn(run(receiver)),
        }
    }

    async fn wait(&mut self) -> Result<()> {
        (&mut self.task).await?
    }

    async fn shutdown(self) -> Result<()> {
        let _ = self.shutdown.send(());
        self.task.await?
    }
}

impl RunningDaemon {
    pub async fn start(paths: PvPaths, host: HostIntegration) -> Result<Self> {
        Self::start_with_catalog(paths, host, RuntimeCatalog::production()?).await
    }

    pub async fn start_with_catalog(
        paths: PvPaths,
        host: HostIntegration,
        runtime_catalog: RuntimeCatalog,
    ) -> Result<Self> {
        let _runtime_lifecycle_lock = state::RuntimeLifecycleLock::acquire_shared(&paths)?;
        Self::launch(paths.clone(), host, runtime_catalog)
            .await
            .inspect_err(|error| write_startup_failure_marker(&paths, error))
    }

    async fn launch(
        paths: PvPaths,
        host: HostIntegration,
        runtime_catalog: RuntimeCatalog,
    ) -> Result<Self> {
        runtime_stop::require_previous_daemon_exited(&paths)?;
        let mut database = Database::open(&paths)?;
        let listener = ipc::bind(&paths).await?;
        let gateway_listeners = Arc::new(GatewayListenerHolder::new(host.gateway_listeners));
        // The last pipe handle releases a Windows endpoint, including on startup errors.
        #[cfg(windows)]
        let cleanup = std::convert::identity::<DaemonError>;
        #[cfg(unix)]
        let cleanup = |error| startup_error_after_cleanup(error, ipc::remove_endpoint(&paths));
        database
            .fail_running_jobs("daemon was interrupted before job completed")
            .map_err(|error| cleanup(error.into()))?;
        state::fs::remove_file_if_exists(&paths.daemon_startup_error())
            .map_err(|error| cleanup(error.into()))?;
        let project_config_watcher =
            watcher::ProjectConfigWatcher::start(paths.clone(), &database).map_err(cleanup)?;
        let dns = dns::start(&paths, host.dns_repair).await.map_err(cleanup)?;
        structured_log::daemon_started(&paths);
        let server_paths = paths.clone();
        let runtime_catalog = Arc::new(runtime_catalog);
        let server = DaemonTask::spawn(|shutdown| async move {
            // Held open so no other connection closes last while the daemon runs. The last close
            // checkpoints the WAL under an exclusive lock, and a slow fsync there outlasts other
            // processes' busy timeout.
            let _database = database;
            server::serve(
                server_paths,
                listener,
                shutdown,
                runtime_catalog,
                gateway_listeners,
                host,
                project_config_watcher,
            )
            .await
        });

        Ok(Self { paths, server, dns })
    }

    pub async fn shutdown(self) -> Result<()> {
        // Keep DNS available until the server has drained its jobs.
        finish_shutdown(&self.paths, self.server.shutdown().await, self.dns).await
    }
}

#[derive(Deserialize, Serialize)]
pub struct StartupFailureMarker {
    pub kind: String,
    pub message: String,
}

fn write_startup_failure_marker(paths: &PvPaths, error: &DaemonError) {
    let marker = StartupFailureMarker {
        kind: startup_failure_kind(error).into(),
        message: error.to_string(),
    };
    let Ok(json) = serde_json::to_string(&marker) else {
        return;
    };

    let _result = state::fs::write_sensitive_file(&paths.daemon_startup_error(), &json);
}

fn startup_failure_kind(error: &DaemonError) -> &'static str {
    match error {
        DaemonError::StartupCleanupFailed { source, .. } => startup_failure_kind(source),
        DaemonError::State(
            StateError::MigrationFailed { .. } | StateError::MigrationNameMismatch { .. },
        ) => "migration_failed",
        _ => "startup_failed",
    }
}

fn startup_error_after_cleanup(
    startup_error: DaemonError,
    cleanup_result: Result<()>,
) -> DaemonError {
    match cleanup_result {
        Ok(()) => startup_error,
        Err(cleanup) => DaemonError::StartupCleanupFailed {
            source: Box::new(startup_error),
            cleanup: Box::new(cleanup),
        },
    }
}

pub fn run_blocking(paths: PvPaths, host: HostIntegration) -> Result<()> {
    #[cfg(windows)]
    platform::windows::registration::hide_private_console();
    // If bootstrap fails before identity publication, admission must outlive
    // runtime destruction too: canceled blocking work can still be running.
    let mut admission = Some(state::RuntimeLifecycleLock::acquire_shared(&paths)?);
    block_on(async {
        #[cfg(windows)]
        let stop = platform::windows::pipe::Listener::bind(&paths.run().join("daemon-stop"))?;
        let daemon = RunningDaemon::start(paths.clone(), host).await?;
        let daemon = publish_started_daemon(&paths, daemon).await?;
        drop(admission.take());
        // Keep the identity record through runtime teardown and OS process exit.
        // The next startup replaces it after acquiring lifecycle admission.
        #[cfg(unix)]
        let signal = termination_signal();
        #[cfg(windows)]
        let signal = termination_signal(stop);
        wait_for_shutdown(daemon, signal).await
    })
}

async fn publish_started_daemon(paths: &PvPaths, daemon: RunningDaemon) -> Result<RunningDaemon> {
    if let Err(source) = runtime_stop::record_daemon_process(paths) {
        let error = match daemon.shutdown().await {
            Ok(()) => source,
            Err(cleanup) => DaemonError::RuntimeCleanupFailed {
                runtime: "daemon startup".to_owned(),
                source: Box::new(source),
                cleanup: Box::new(cleanup),
            },
        };
        write_startup_failure_marker(paths, &error);
        return Err(error);
    }
    Ok(daemon)
}

/// Run an asynchronous operation on a synchronous caller's thread.
pub fn block_on<T, E: From<io::Error>>(
    operation: impl Future<Output = std::result::Result<T, E>>,
) -> std::result::Result<T, E> {
    platform::current_thread_runtime()?.block_on(operation)
}

async fn wait_for_shutdown(
    mut daemon: RunningDaemon,
    shutdown_signal: impl Future<Output = io::Result<()>>,
) -> Result<()> {
    // Keep the signal subscription alive while the other task drains.
    tokio::pin!(shutdown_signal);
    let (first, remaining) = tokio::select! {
        signal = &mut shutdown_signal => {
            signal?;
            return daemon.shutdown().await;
        }
        result = daemon.server.wait() => (result, daemon.dns),
        result = daemon.dns.wait() => (result, daemon.server),
    };
    finish_shutdown(&daemon.paths, first, remaining).await
}

async fn finish_shutdown(paths: &PvPaths, first: Result<()>, remaining: DaemonTask) -> Result<()> {
    // Attempt both cleanups even on failure. Cleanup errors take precedence.
    let cleanup = remaining.shutdown().await;
    #[cfg(unix)]
    ipc::remove_endpoint(paths)?;
    cleanup?;
    first?;
    structured_log::daemon_stopped(paths);
    Ok(())
}

#[cfg(windows)]
async fn termination_signal(stop: platform::windows::pipe::Listener) -> io::Result<()> {
    let mut close = tokio::signal::windows::ctrl_close()?;
    let mut logoff = tokio::signal::windows::ctrl_logoff()?;
    let mut shutdown = tokio::signal::windows::ctrl_shutdown()?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = close.recv() => Ok(()),
        _ = logoff.recv() => Ok(()),
        _ = shutdown.recv() => Ok(()),
        result = platform::windows::registration::wait_for_stop(stop) => result,
    }
}

#[cfg(unix)]
async fn termination_signal() -> io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use crate::test_host::test_host;

    use std::{future, io, time::Duration};

    use insta::assert_debug_snapshot;
    use platform::clock::real;
    use state::testing::{initialized_home, test_home};

    use super::{
        DaemonError, DaemonTask, RunningDaemon, RuntimeCatalog, publish_started_daemon,
        startup_error_after_cleanup, wait_for_shutdown,
    };

    #[test]
    fn startup_cleanup_failure_keeps_startup_error_primary() {
        let startup_error = DaemonError::DnsBind {
            protocol: "UDP",
            port: 5353,
            source: io::Error::new(io::ErrorKind::AddrInUse, "dns port is busy"),
        };
        let cleanup_error = DaemonError::Io(io::Error::other("socket cleanup failed"));

        let error = startup_error_after_cleanup(startup_error, Err(cleanup_error));
        let message = error.to_string();

        assert!(matches!(
            error,
            DaemonError::StartupCleanupFailed { source, .. }
                if matches!(
                    *source,
                    DaemonError::DnsBind {
                        protocol: "UDP",
                        port: 5353,
                        ..
                    }
                )
        ));
        let address = platform::DNS_LISTEN_ADDRESS;
        assert!(
            message.starts_with(&format!(
                "DNS resolver failed to bind UDP on {address}:5353"
            )),
            "{message}"
        );
        assert!(message.contains("socket cleanup failed"), "{message}");
    }

    #[tokio::test]
    async fn daemon_publication_failure_records_startup_and_cleanup_errors() -> anyhow::Result<()> {
        for cleanup_fails in [false, true] {
            let (tempdir, paths) = initialized_home()?;
            state::fs::ensure_user_dir(&paths.daemon_process_record())?;
            let daemon = RunningDaemon {
                paths: paths.clone(),
                server: DaemonTask::spawn(|shutdown| async move {
                    shutdown.await.unwrap();
                    if cleanup_fails {
                        Err(io::Error::other("server cleanup failed").into())
                    } else {
                        Ok(())
                    }
                }),
                dns: DaemonTask::spawn(|shutdown| async {
                    shutdown.await.unwrap();
                    Ok(())
                }),
            };
            let error = match publish_started_daemon(&paths, daemon).await {
                Ok(daemon) => {
                    daemon.shutdown().await?;
                    return Err(anyhow::anyhow!("publication unexpectedly succeeded"));
                }
                Err(error) => error,
            };
            if cleanup_fails {
                assert!(
                    matches!(&error, DaemonError::RuntimeCleanupFailed { source, .. }
                    if matches!(**source, DaemonError::InvalidRuntimeRecord { .. }))
                );
            } else {
                assert!(matches!(&error, DaemonError::InvalidRuntimeRecord { .. }));
            }
            let marker: serde_json::Value =
                serde_json::from_str(&state::fs::read_to_string(&paths.daemon_startup_error())?)?;
            let mut settings = insta::Settings::clone_current();
            settings.add_filter(tempdir.path().as_str(), "<tempdir>");
            settings.bind(|| {
                assert_debug_snapshot!(
                    if cleanup_fails {
                        "daemon_publication_and_cleanup_failure"
                    } else {
                        "daemon_publication_failure"
                    },
                    marker,
                )
            });
        }
        Ok(())
    }

    #[tokio::test]
    async fn startup_records_invalid_previous_daemon_record() -> anyhow::Result<()> {
        let (_tempdir, paths) = initialized_home()?;
        state::fs::ensure_user_dir(&paths.daemon_process_record())?;
        let error = match RunningDaemon::start(paths.clone(), test_host()?).await {
            Ok(daemon) => {
                daemon.shutdown().await?;
                return Err(anyhow::anyhow!("startup unexpectedly succeeded"));
            }
            Err(error) => error,
        };
        assert!(matches!(&error, DaemonError::InvalidRuntimeRecord { .. }));
        let marker: serde_json::Value =
            serde_json::from_str(&state::fs::read_to_string(&paths.daemon_startup_error())?)?;
        assert_eq!(
            marker,
            serde_json::json!({ "kind": "startup_failed", "message": error.to_string() })
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_early_failure_stops_the_other_task_and_removes_the_socket() -> anyhow::Result<()> {
        for failed in ["server", "dns"] {
            let (_tempdir, paths) = initialized_home()?;
            drop(tokio::net::UnixListener::bind(paths.daemon_socket())?);
            let task = |name| {
                DaemonTask::spawn(|shutdown| async move {
                    if failed == name {
                        return Err(io::Error::other(format!("{name} stopped early")).into());
                    }
                    shutdown.await.unwrap();
                    Ok(())
                })
            };
            let daemon = RunningDaemon {
                paths: paths.clone(),
                server: task("server"),
                dns: task("dns"),
            };
            let result = real::timeout(
                Duration::from_millis(100),
                wait_for_shutdown(daemon, future::pending()),
            )
            .await?;
            assert!(
                matches!(result, Err(DaemonError::Io(error)) if error.to_string() == format!("{failed} stopped early"))
            );
            assert!(!paths.daemon_socket().exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn daemon_start_and_shutdown_write_structured_daemon_log() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        pv_fake::seed_dns_port(&paths)?;
        let daemon = RunningDaemon::start_with_catalog(
            paths.clone(),
            test_host()?,
            RuntimeCatalog::without_adapters()?,
        )
        .await?;

        daemon.shutdown().await?;

        let content = state::fs::read_to_string(&paths.daemon_log())?;
        let events = content
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<serde_json::Result<Vec<_>>>()?;

        assert!(
            events
                .iter()
                .any(|event| event["event"] == "daemon_started")
        );
        assert!(
            events
                .iter()
                .any(|event| event["event"] == "daemon_stopped")
        );
        assert!(
            events
                .iter()
                .filter(|event| {
                    event["event"] == "daemon_started" || event["event"] == "daemon_stopped"
                })
                .all(|event| event["target"] == "daemon")
        );

        Ok(())
    }
}
