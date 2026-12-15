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
use tokio::runtime::Runtime;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub use caddy_admin::{
    CADDY_ADMIN_REQUEST_TIMEOUT, CaddyAdminError, CaddyAdminOperation, MAX_RESPONSE_DETAIL_BYTES,
    load_caddyfile, wait_until_ready,
};
pub use client::{
    CompletedJob, DAEMON_RESPONSE_TIMEOUT, JobDownloadProgress, JobEventHandler, ProtocolCheck,
    health, managed_resource_update_check, run_job, submit_job, wait_until_healthy,
};
pub use dns::dns_port_available;
pub use error::DaemonError;
pub use health::RUNTIME_HEALTH_SCAN;
#[cfg(target_os = "macos")]
pub use host::OpenSslCaHost;
pub use host::{
    DnsRepair, GatewayListenerHolder, HostIntegration, gateway_failure_is_port_conflict,
};
pub use jobs::JobSuccess;
pub use managed_resources::RuntimeCatalog;
pub use monitor::{
    LiveRuntime, MONITOR_GATE_COMMAND, MONITOR_RUN_COMMAND, MonitorCleanup, MonitorErrorKind,
    MonitorExit, MonitorHooks, MonitorPause, MonitorStart, MonitorState, MonitorStop, live_runtime,
    monitor_state, recorded_monitor_instance, recorded_monitor_subjects, recover_monitor,
    release_monitor, run_monitor_blocking, run_monitor_gate, start_monitor, stop_monitor,
};
pub use project_env::resolve_project_php_extensions;
pub use protocol::PROTOCOL_VERSION;
pub use reconciliation::{
    ReconciliationDebouncer, ReconciliationScope, ReconciliationScopeParseError,
};
pub use runtime_stop::{
    DAEMON_EXIT_GRACE, DaemonProcess, daemon_process_for_stop, require_runtimes_stopped,
    stop_recorded_gateway, stop_recorded_runtimes,
};
pub use structured_log::ReconciliationPhaseLog;
pub use supervisor::{
    ManagedProcess, OwnedRuntime, ProcessSpec, READINESS_PROBE_TIMEOUT, ReadinessCheck, StopSignal,
    wait_for_readiness,
};
pub use worktrees::hook_approval_folder;

fn random_hex() -> Result<String, getrandom::Error> {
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
    task: JoinHandle<Result<(), DaemonError>>,
}

impl DaemonTask {
    fn spawn<F>(run: impl FnOnce(oneshot::Receiver<()>) -> F) -> Self
    where
        F: Future<Output = Result<(), DaemonError>> + Send + 'static,
    {
        let (shutdown, receiver) = oneshot::channel();
        Self {
            shutdown,
            task: tokio::spawn(run(receiver)),
        }
    }

    async fn wait(&mut self) -> Result<(), DaemonError> {
        (&mut self.task).await?
    }

    async fn shutdown(self) -> Result<(), DaemonError> {
        let _ = self.shutdown.send(());
        self.task.await?
    }
}

impl RunningDaemon {
    pub async fn start(paths: PvPaths, host: HostIntegration) -> Result<Self, DaemonError> {
        Self::start_with_catalog(paths, host, RuntimeCatalog::production()?).await
    }

    pub async fn start_with_catalog(
        paths: PvPaths,
        host: HostIntegration,
        runtime_catalog: RuntimeCatalog,
    ) -> Result<Self, DaemonError> {
        let _runtime_lifecycle_lock = state::RuntimeLifecycleLock::acquire_shared(&paths)?;
        Self::launch(paths.clone(), host, runtime_catalog)
            .await
            .inspect_err(|error| write_startup_failure_marker(&paths, error))
    }

    async fn launch(
        paths: PvPaths,
        host: HostIntegration,
        runtime_catalog: RuntimeCatalog,
    ) -> Result<Self, DaemonError> {
        runtime_stop::require_previous_daemon_exited(&paths)?;
        let mut database = Database::open(&paths)?;
        ipc::prepare_endpoint(&paths).await?;
        let listener = ipc::bind(&paths)?;
        let gateway_listeners = Arc::new(GatewayListenerHolder::new(host.gateway_listeners));
        let cleanup =
            |error| startup_error_after_endpoint_cleanup(error, ipc::remove_endpoint(&paths));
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

    pub async fn shutdown(self) -> Result<(), DaemonError> {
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

fn startup_error_after_endpoint_cleanup(
    startup_error: DaemonError,
    cleanup_result: Result<(), DaemonError>,
) -> DaemonError {
    match cleanup_result {
        Ok(()) => startup_error,
        Err(cleanup) => DaemonError::StartupCleanupFailed {
            source: Box::new(startup_error),
            cleanup: Box::new(cleanup),
        },
    }
}

pub fn run_blocking(paths: PvPaths, host: HostIntegration) -> Result<(), DaemonError> {
    // If bootstrap fails before identity publication, admission must outlive
    // runtime destruction too: canceled blocking work can still be running.
    let mut admission = Some(state::RuntimeLifecycleLock::acquire_shared(&paths)?);
    block_on(async {
        let daemon = RunningDaemon::start(paths.clone(), host).await?;
        let daemon = publish_started_daemon(&paths, daemon).await?;
        drop(admission.take());
        // Keep the identity record through runtime teardown and OS process exit.
        // The next startup replaces it after acquiring lifecycle admission.
        wait_for_shutdown(daemon, termination_signal()).await
    })
}

async fn publish_started_daemon(
    paths: &PvPaths,
    daemon: RunningDaemon,
) -> Result<RunningDaemon, DaemonError> {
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
    operation: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    build_runtime()?.block_on(operation)
}

fn build_runtime() -> io::Result<Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
}

async fn wait_for_shutdown(
    mut daemon: RunningDaemon,
    shutdown_signal: impl Future<Output = io::Result<()>>,
) -> Result<(), DaemonError> {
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

async fn finish_shutdown(
    paths: &PvPaths,
    first: Result<(), DaemonError>,
    remaining: DaemonTask,
) -> Result<(), DaemonError> {
    // Attempt both cleanups even on failure. Cleanup errors take precedence.
    let cleanup = remaining.shutdown().await;
    ipc::remove_endpoint(paths)?;
    cleanup?;
    first?;
    structured_log::daemon_stopped(paths);
    Ok(())
}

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
    use platform::clock::{self, real};
    use state::testing::test_home;

    use super::{
        DaemonError, DaemonTask, RunningDaemon, RuntimeCatalog, build_runtime,
        publish_started_daemon, startup_error_after_endpoint_cleanup, wait_for_shutdown,
    };

    #[test]
    fn daemon_runtime_enables_tokio_timers() -> anyhow::Result<()> {
        let runtime = build_runtime()?;

        runtime.block_on(async {
            clock::poll(std::time::Duration::from_millis(1)).await;
        });

        Ok(())
    }

    #[test]
    fn startup_cleanup_failure_keeps_startup_error_primary() {
        let startup_error = DaemonError::DnsBind {
            protocol: "UDP",
            port: 5353,
            source: io::Error::new(io::ErrorKind::AddrInUse, "dns port is busy"),
        };
        let cleanup_error = DaemonError::Io(io::Error::other("socket cleanup failed"));

        let error = startup_error_after_endpoint_cleanup(startup_error, Err(cleanup_error));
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
            let (tempdir, paths) = test_home()?;
            state::fs::ensure_layout(&paths)?;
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
        let (_tempdir, paths) = test_home()?;
        state::fs::ensure_layout(&paths)?;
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
            let (_tempdir, paths) = test_home()?;
            state::fs::ensure_layout(&paths)?;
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
            .collect::<Result<Vec<_>, _>>()?;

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
