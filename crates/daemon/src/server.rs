#[cfg(target_os = "macos")]
use std::collections::{HashMap, hash_map::Entry};
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use platform::clock::{self, Limit};
#[cfg(target_os = "macos")]
use platform::{
    CaFileState, PlatformError, TrustDomainState, inspect_local_ca_files, inspect_system_ca_trust,
    openssl_ca_is_installed_with_hash,
};
use state::PvPaths;
use tokio::io::AsyncRead;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

#[cfg(target_os = "macos")]
use crate::OpenSslCaHost;
use crate::health::{
    RUNTIME_HEALTH_SCAN, RuntimeHealthScan, RuntimeRecoveryBackoff, scan_runtime_health,
};
use crate::hooks::DaemonHooks;
use crate::ipc::{LocalListener, LocalStream};
use crate::jobs::{
    BackgroundReconciliationError, complete_queued_background_reconciliation_job,
    complete_running_background_reconciliation_job, enqueue_background_reconciliation_job,
    record_background_reconciliation_error, run_job, run_startup_reconciliation_job,
};
use crate::managed_resources::ManagedResourceRuntimeCatalog;
use crate::reconciliation::{EnqueueResult, ReconciliationQueue, ReconciliationScope};
use crate::structured_log;
use crate::watcher::{ProjectConfigWatcher, WatchMessage};
use crate::{DaemonError, DnsRepair, GatewayListenerHolder, HostIntegration};
use protocol::{
    DaemonCommand, DaemonRequest, DaemonResponse, DaemonTransport, PROTOCOL_VERSION, write_line,
};

const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);
const PROJECT_CONFIG_DEBOUNCE: Duration = Duration::from_millis(50);
/// How long the daemon waits for a connected client to send its request.
const REQUEST_LINE_TIMEOUT: Limit = Limit::new("daemon request line", Duration::from_secs(30));

pub(crate) async fn serve(
    paths: PvPaths,
    listener: LocalListener,
    mut shutdown: oneshot::Receiver<()>,
    runtime_catalog: Option<Arc<ManagedResourceRuntimeCatalog>>,
    gateway_listeners: Arc<GatewayListenerHolder>,
    host: HostIntegration,
    (project_config_watcher, watch_messages): (
        ProjectConfigWatcher,
        mpsc::UnboundedReceiver<WatchMessage>,
    ),
) -> Result<(), DaemonError> {
    let mut connections = JoinSet::new();
    let mut background_tasks = JoinSet::new();
    let hooks = DaemonHooks::new(paths.clone());
    let queue = ReconciliationQueue::watching_project_configs(
        project_config_watcher.clone(),
        hooks.clone(),
    );
    let startup_paths = paths.clone();
    let startup_queue = queue.clone();
    let startup_runtime_catalog = runtime_catalog.clone();
    let startup_gateway_listeners = Arc::clone(&gateway_listeners);
    let (startup_shutdown, startup_shutdown_receiver) = oneshot::channel();
    let mut startup_shutdown = Some(startup_shutdown);
    let mut startup_task = Some(tokio::spawn(async move {
        run_startup_reconciliation_job(
            startup_paths,
            &startup_gateway_listeners,
            startup_queue,
            startup_runtime_catalog.as_deref(),
            startup_shutdown_receiver,
        )
        .await
    }));
    let (background_scope_sender, mut background_scope_receiver) = mpsc::unbounded_channel();
    let mut background_scopes_open = true;
    let (background_shutdown, background_shutdown_receiver) = watch::channel(false);
    let debouncer = crate::reconciliation::ReconciliationDebouncer::new(
        PROJECT_CONFIG_DEBOUNCE,
        move |scope| {
            let _send_result = background_scope_sender.send(scope);
        },
    );
    let (hook_shutdown, hook_shutdown_receiver) = watch::channel(false);
    let runner = hooks.clone();
    let hook_debouncer = debouncer.clone();
    let mut hook_task =
        tokio::spawn(async move { runner.run(hook_debouncer, hook_shutdown_receiver).await });
    let mut hook_task_finished = false;
    let mut watcher_task =
        tokio::spawn(project_config_watcher.run(watch_messages, debouncer.clone()));
    let mut watcher_task_finished = false;
    let mut runtime_health_task: Option<JoinHandle<Result<RuntimeHealthScan, DaemonError>>> = None;
    let mut recovery_backoff = RuntimeRecoveryBackoff::default();
    let mut next_health_scan: Option<Instant> = None;
    let dns_repair = host.dns_repair;
    #[cfg(target_os = "macos")]
    let openssl_ca = host.openssl_ca.map(|host| {
        Arc::new(Mutex::new(OpenSslCaHealth {
            host,
            hashes: HashMap::new(),
            last_error: None,
        }))
    });

    let result = loop {
        tokio::select! {
            outcome = &mut hook_task => {
                hook_task_finished = true;
                break outcome.map_err(DaemonError::from);
            }
            _ = &mut shutdown => {
                break Ok(());
            }
            watcher_result = &mut watcher_task => {
                watcher_task_finished = true;
                break match watcher_result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(error),
                    Err(error) if error.is_panic() => Err(error.into()),
                    Err(_error) => Ok(()),
                };
            }
            startup_result = async {
                match startup_task.as_mut() {
                    Some(task) => Some(task.await),
                    None => None,
                }
            }, if startup_task.is_some() => {
                startup_task = None;
                startup_shutdown = None;
                if let Some(startup_result) = startup_result
                    && let Err(error) = handle_startup_task_result(&paths, startup_result)
                {
                    break Err(error);
                }
                next_health_scan = Some(recovery_backoff.next_scan_at(clock::now()));
            }
            runtime_health_result = async {
                match runtime_health_task.as_mut() {
                    Some(task) => Some(task.await),
                    None => None,
                }
            }, if runtime_health_task.is_some() => {
                runtime_health_task = None;
                let now = clock::now();
                if let Some(runtime_health_result) = runtime_health_result {
                    match runtime_health_result {
                        Ok(Ok(scan)) => {
                            for error in &scan.errors {
                                structured_log::runtime_health_probe_failed(
                                    &paths,
                                    &error.subject,
                                    &error.scope,
                                    &error.error,
                                );
                            }
                            if let Err(error) =
                                recovery_backoff.record_exhausted_failures(&paths, &scan)
                            {
                                structured_log::runtime_health_scan_failed(
                                    &paths,
                                    &error.to_string(),
                                );
                            }
                            if let Err(error) =
                                recovery_backoff.record_healthy_resets(&paths, &scan, now)
                            {
                                structured_log::runtime_health_scan_failed(
                                    &paths,
                                    &error.to_string(),
                                );
                            }
                            let runtime_scopes = recovery_backoff.scopes_due(now, &scan);
                            for scope in runtime_scopes {
                                let scope_text = scope.to_string();
                                match enqueue_runtime_recovery_job(
                                    &paths,
                                    &queue,
                                    &mut recovery_backoff,
                                    now,
                                    &scan,
                                    &scope,
                                ) {
                                    Ok(Some(EnqueueResult::Queued(queued))) => {
                                        let completion_paths = paths.clone();
                                        let completion_runtime_catalog = runtime_catalog.clone();
                                        let completion_gateway_listeners =
                                            Arc::clone(&gateway_listeners);
                                        background_tasks.spawn(async move {
                                            let result = complete_queued_background_reconciliation_job(
                                                &completion_paths,
                                                &completion_gateway_listeners,
                                                queued,
                                                completion_runtime_catalog.as_deref(),
                                            )
                                            .await;
                                            let _result = handle_background_reconciliation_result(
                                                &completion_paths,
                                                &scope_text,
                                                result,
                                            );
                                        });
                                    }
                                    Ok(Some(EnqueueResult::Coalesced(_)) | None) => {}
                                    Err(error) => {
                                        let _result = handle_background_reconciliation_result(
                                            &paths,
                                            &scope_text,
                                            Err(error),
                                        );
                                    }
                                }
                            }
                            for scope in scan.maintenance_scopes {
                                debouncer.request(scope).await;
                            }
                            next_health_scan = Some(recovery_backoff.next_scan_at(now));
                        }
                        Ok(Err(error)) => {
                            structured_log::runtime_health_scan_failed(&paths, &error.to_string());
                            next_health_scan = Some(recovery_backoff.next_scan_at(now));
                        }
                        Err(error) if error.is_panic() => break Err(error.into()),
                        Err(error) => {
                            structured_log::runtime_health_scan_failed(&paths, &error.to_string());
                            next_health_scan = Some(recovery_backoff.next_scan_at(now));
                        }
                    }
                }
            }
            _ = async {
                if let Some(next_health_scan) = next_health_scan {
                    clock::sleep_until(&RUNTIME_HEALTH_SCAN, next_health_scan).await;
                }
            }, if next_health_scan.is_some() && runtime_health_task.is_none() => {
                let health_paths = paths.clone();
                let health_runtime_catalog = runtime_catalog.clone();
                let health_hooks = hooks.clone();
                let gateway_ports = gateway_listeners.source().ports();
                #[cfg(target_os = "macos")]
                let openssl_ca = openssl_ca.clone();
                runtime_health_task = Some(tokio::spawn(async move {
                    if dns_repair == DnsRepair::Helper {
                        crate::dns::keep_system_resolver(&health_paths).await;
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(openssl_ca) = openssl_ca {
                        keep_openssl_ca(&health_paths, openssl_ca).await;
                    }
                    scan_runtime_health(
                        health_paths,
                        health_runtime_catalog,
                        Some(health_hooks),
                        gateway_ports,
                    )
                    .await
                }));
            }
            scope = background_scope_receiver.recv(), if background_scopes_open => {
                match scope {
                    Some(scope) => {
                        let task_paths = paths.clone();
                        let task_queue = queue.clone();
                        let task_runtime_catalog = runtime_catalog.clone();
                        let task_gateway_listeners = Arc::clone(&gateway_listeners);
                        let task_shutdown = background_shutdown_receiver.clone();

                        background_tasks.spawn(async move {
                            let scope_text = scope.to_string();
                            let result = run_debounced_reconciliation_job(
                                task_paths.clone(),
                                &task_gateway_listeners,
                                task_queue,
                                scope,
                                task_runtime_catalog.as_deref(),
                                task_shutdown,
                            )
                            .await;
                            let _result = handle_background_reconciliation_result(
                                &task_paths,
                                &scope_text,
                                result,
                            );
                        });
                    }
                    None => {
                        background_scopes_open = false;
                    }
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _address)) => {
                        let connection_paths = paths.clone();
                        let connection_queue = queue.clone();
                        let connection_runtime_catalog = runtime_catalog.clone();
                        let connection_gateway_listeners = Arc::clone(&gateway_listeners);

                        connections.spawn(async move {
                            handle_connection(
                                connection_paths,
                                &connection_gateway_listeners,
                                connection_queue,
                                stream,
                                connection_runtime_catalog,
                            )
                            .await
                        });
                    }
                    Err(_error) => {
                        clock::poll(ACCEPT_ERROR_BACKOFF).await;
                    }
                }
            }
            joined = connections.join_next(), if !connections.is_empty() => {
                match joined {
                    Some(Ok(Ok(()))) | None => {}
                    Some(Ok(Err(_error))) => {}
                    Some(Err(error)) if error.is_panic() => break Err(error.into()),
                    Some(Err(_error)) => {}
                }
            }
            joined = background_tasks.join_next(), if !background_tasks.is_empty() => {
                match joined {
                    Some(Ok(())) | None => {}
                    Some(Err(error)) if error.is_panic() => break Err(error.into()),
                    Some(Err(_error)) => {}
                }
            }
        }
    };

    hooks.begin_shutdown();
    hook_shutdown.send_replace(true);

    if !watcher_task_finished {
        watcher_task.abort();
        let _join_result = watcher_task.await;
    }
    if let Some(task) = runtime_health_task.take() {
        task.abort();
        let _join_result = task.await;
    }
    let _send_result = background_shutdown.send(true);
    let startup_result =
        stop_startup_task(&paths, startup_shutdown.take(), startup_task.take()).await;
    connections.abort_all();
    while background_tasks.join_next().await.is_some() {}
    while connections.join_next().await.is_some() {}

    let hook_result = if hook_task_finished {
        Ok(())
    } else {
        hook_task.await.map_err(DaemonError::from)
    };

    let mut result = result;
    for secondary in [hook_result, startup_result] {
        if let Err(error) = secondary {
            if result.is_err() {
                structured_log::runtime_config_cleanup_failed(
                    &paths,
                    "daemon shutdown",
                    &error.to_string(),
                );
            } else {
                result = Err(error);
            }
        }
    }
    result
}

async fn run_debounced_reconciliation_job(
    paths: PvPaths,
    gateway_listeners: &GatewayListenerHolder,
    queue: ReconciliationQueue,
    scope: ReconciliationScope,
    runtime_catalog: Option<&ManagedResourceRuntimeCatalog>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), BackgroundReconciliationError> {
    let mut waiting_for_jobs_lock = false;
    let result = loop {
        match enqueue_background_reconciliation_job(&paths, &queue, scope.clone()) {
            Ok(Some(result)) => break result,
            Ok(None) => return Ok(()),
            Err(BackgroundReconciliationError::Admission(error))
                if matches!(
                    error.as_ref(),
                    DaemonError::State(state::StateError::CoordinationLockHeld { path })
                        if path == &paths.jobs_lock()
                ) =>
            {
                if !waiting_for_jobs_lock {
                    waiting_for_jobs_lock = true;
                    structured_log::reconciliation_waiting_for_jobs_lock(
                        &paths,
                        &scope.to_string(),
                    );
                }
                tokio::select! {
                    () = clock::poll(PROJECT_CONFIG_DEBOUNCE) => {}
                    () = wait_for_background_shutdown(&mut shutdown) => return Ok(()),
                }
            }
            Err(error) => return Err(error),
        }
    };

    let EnqueueResult::Queued(queued) = result else {
        return Ok(());
    };
    let running = tokio::select! {
        biased;
        _ = wait_for_background_shutdown(&mut shutdown) => return Ok(()),
        running = queued.wait_for_turn() => running,
    };

    complete_running_background_reconciliation_job(
        &paths,
        gateway_listeners,
        running,
        runtime_catalog,
        None,
    )
    .await
}

/// Resolves once daemon shutdown is requested, or once the shutdown signal can no
/// longer arrive because the server task is being torn down.
///
/// Watching `changed()` alone would miss a shutdown that was already requested, so
/// the current value is checked first.
async fn wait_for_background_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }

    let _changed = shutdown.changed().await;
}

fn enqueue_runtime_recovery_job(
    paths: &PvPaths,
    queue: &ReconciliationQueue,
    recovery_backoff: &mut RuntimeRecoveryBackoff,
    now: Instant,
    scan: &RuntimeHealthScan,
    scope: &ReconciliationScope,
) -> Result<Option<EnqueueResult>, BackgroundReconciliationError> {
    let result = enqueue_background_reconciliation_job(paths, queue, scope.clone())?;
    if matches!(&result, Some(EnqueueResult::Queued(_))) {
        recovery_backoff.record_accepted_recovery(now, scan, scope);
    }

    Ok(result)
}

fn handle_startup_task_result(
    paths: &PvPaths,
    result: Result<Result<(), BackgroundReconciliationError>, tokio::task::JoinError>,
) -> Result<(), DaemonError> {
    match result {
        Ok(result) => handle_background_reconciliation_result(paths, "system", result),
        Err(error) => Err(error.into()),
    }
}

fn handle_background_reconciliation_result(
    paths: &PvPaths,
    scope: &str,
    result: Result<(), BackgroundReconciliationError>,
) -> Result<(), DaemonError> {
    match result {
        Ok(()) => Ok(()),
        Err(BackgroundReconciliationError::Execution {
            recording_error: None,
            ..
        }) => Ok(()),
        Err(BackgroundReconciliationError::Execution {
            job_id,
            error,
            recording_error: Some(recording_error),
        }) => {
            structured_log::job_failure_recording_failed(
                paths,
                &job_id,
                "reconcile",
                scope,
                &error.to_string(),
                &recording_error.to_string(),
            );
            Err(*recording_error)
        }
        Err(BackgroundReconciliationError::Admission(error)) => {
            let result = record_background_reconciliation_error(paths, scope, &error);
            if let Err(recording_error) = &result {
                structured_log::background_reconciliation_error_recording_failed(
                    paths,
                    scope,
                    &error.to_string(),
                    &recording_error.to_string(),
                );
            }

            result
        }
    }
}

async fn stop_startup_task(
    paths: &PvPaths,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<Result<(), BackgroundReconciliationError>>>,
) -> Result<(), DaemonError> {
    if let Some(shutdown) = shutdown {
        let _send_result = shutdown.send(());
    }
    let Some(task) = task else {
        return Ok(());
    };

    handle_startup_task_result(paths, task.await)
}

async fn handle_connection(
    paths: PvPaths,
    gateway_listeners: &GatewayListenerHolder,
    queue: ReconciliationQueue,
    stream: LocalStream,
    runtime_catalog: Option<Arc<ManagedResourceRuntimeCatalog>>,
) -> Result<(), DaemonError> {
    let mut transport = protocol::transport(stream);
    let request = match read_request_line(&mut transport).await {
        Ok(Some(line)) => serde_json::from_str::<DaemonRequest>(&line).map_err(|error| {
            let detail = error.to_string();
            format!("{detail:.256}")
        }),
        Ok(None) => return Ok(()),
        Err(error) => Err(error.to_string()),
    };
    let request = match request {
        Ok(request) => request,
        Err(error) => {
            write_line(
                &mut transport,
                &DaemonResponse::error(format!("invalid daemon request: {error}")),
            )
            .await?;
            return Ok(());
        }
    };

    if request.protocol_version != PROTOCOL_VERSION
        && !matches!(request.command, DaemonCommand::Health)
    {
        write_line(
            &mut transport,
            &DaemonResponse::error("daemon protocol mismatch; run `pv daemon:restart`"),
        )
        .await?;

        return Ok(());
    }

    match request.command {
        DaemonCommand::Health => {
            write_line(&mut transport, &DaemonResponse::ok("daemon healthy")).await?;

            Ok(())
        }
        DaemonCommand::RunJob { kind, scope } => {
            run_job(
                paths,
                gateway_listeners,
                queue,
                transport,
                &kind,
                &scope,
                runtime_catalog.as_deref(),
            )
            .await
        }
        DaemonCommand::ManagedResourceUpdateCheck => {
            let update_paths = paths.clone();
            let update_catalog = runtime_catalog.clone();
            let update_check_result = tokio::task::spawn_blocking(move || {
                crate::managed_resources::update_check(update_paths, update_catalog.as_deref())
            })
            .await?;
            match update_check_result {
                Ok(update_check) => {
                    write_line(
                        &mut transport,
                        &DaemonResponse::ok_update_check(
                            "Managed Resource update check completed",
                            update_check,
                        ),
                    )
                    .await?;
                }
                Err(error) => {
                    write_line(&mut transport, &DaemonResponse::error(error.to_string())).await?;
                }
            }

            Ok(())
        }
        DaemonCommand::Unknown => {
            write_line(
                &mut transport,
                &DaemonResponse::error(
                    "unrecognized daemon command; if PV was updated, run `pv daemon:restart`",
                ),
            )
            .await?;

            Ok(())
        }
    }
}

async fn read_request_line<Stream>(
    transport: &mut DaemonTransport<Stream>,
) -> Result<Option<String>, DaemonError>
where
    Stream: AsyncRead + Unpin,
{
    match clock::timeout(&REQUEST_LINE_TIMEOUT, transport.next()).await {
        Ok(Some(line)) => Ok(Some(line?)),
        Ok(None) | Err(_) => Ok(None),
    }
}

#[cfg(target_os = "macos")]
async fn keep_openssl_ca(paths: &PvPaths, health: Arc<Mutex<OpenSslCaHealth>>) {
    let health_paths = paths.clone();
    let scan = Arc::clone(&health);
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let mut scan = scan.lock().unwrap_or_else(PoisonError::into_inner);
        let result = scan.repair_if_needed(&health_paths);
        scan.report(&health_paths, result.map_err(|error| error.to_string()));
    })
    .await
    {
        health
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .report(paths, Err(error.to_string()));
    }
}

#[cfg(target_os = "macos")]
struct OpenSslCaHealth {
    host: Arc<dyn OpenSslCaHost>,
    hashes: HashMap<String, String>,
    last_error: Option<String>,
}

#[cfg(target_os = "macos")]
impl OpenSslCaHealth {
    fn repair_if_needed(&mut self, paths: &PvPaths) -> Result<bool, PlatformError> {
        let certificate = paths.ca_certificate();
        let CaFileState::Current { metadata, .. } =
            inspect_local_ca_files(&certificate, &paths.ca_private_key())
        else {
            return Ok(false);
        };
        let hash = match self.hashes.entry(metadata.fingerprint.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(self.host.subject_hash(&certificate)?),
        };
        if openssl_ca_is_installed_with_hash(self.host.directory(), hash, &metadata.fingerprint)? {
            return Ok(false);
        }
        match inspect_system_ca_trust(Some(&metadata), self.host.as_ref()) {
            TrustDomainState::Current { fingerprint } => {
                self.host.repair(&fingerprint)?;
                Ok(true)
            }
            TrustDomainState::Unreadable { message } => Err(PlatformError::Keychain(message)),
            _ => Ok(false),
        }
    }

    fn report(&mut self, paths: &PvPaths, result: Result<bool, String>) {
        match result {
            Ok(repaired) => {
                let failure_cleared = self.last_error.take().is_some();
                if repaired {
                    structured_log::openssl_ca_repaired(paths);
                } else if failure_cleared {
                    structured_log::openssl_ca_repair_failure_cleared(paths);
                }
            }
            Err(error) if self.last_error.as_ref() != Some(&error) => {
                structured_log::openssl_ca_not_repaired(paths, &error);
                self.last_error = Some(error);
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    /// Two test ports for the Gateway, shared by every reconciliation in a test, as the daemon
    /// shares its listeners.
    fn test_gateway_listeners() -> anyhow::Result<crate::GatewayListenerHolder> {
        let [http_port, https_port] = pv_fake::ports()?;

        Ok(crate::GatewayListenerHolder::new(
            platform::GatewayListenerSource::Bind {
                http_port,
                https_port,
            },
        ))
    }

    #[cfg(unix)]
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Result, anyhow};
    use camino::Utf8Path;
    use camino_tempfile::tempdir;
    use platform::clock::{self, real};
    use rcgen::{
        CertificateParams, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair, KeyUsagePurpose,
        PKCS_ECDSA_P256_SHA256,
    };

    use state::{
        Database, JobDiagnosticSubject, JobStatus, JobsLock, LinkProjectInput, ProjectRecord,
        PvPaths,
    };
    use time::{Duration as CertificateDuration, OffsetDateTime};
    use tokio::io::duplex;
    use tokio::sync::watch;

    #[cfg(unix)]
    use super::enqueue_runtime_recovery_job;
    use super::{
        REQUEST_LINE_TIMEOUT, handle_startup_task_result, read_request_line,
        run_debounced_reconciliation_job,
    };
    use crate::health::collect_project_tls_health_scopes;
    #[cfg(unix)]
    use crate::health::{RuntimeRecoveryBackoff, scan_runtime_health};
    use crate::jobs::BackgroundReconciliationError;
    #[cfg(unix)]
    use crate::managed_resources::ManagedResourceRuntimeCatalog;
    #[cfg(unix)]
    use crate::reconciliation::EnqueueResult;
    use crate::reconciliation::{ReconciliationQueue, ReconciliationScope};
    use protocol::transport;

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_recovery_backoff_counts_only_new_queue_jobs() -> Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let project_path = tempdir.path().join("project");
        let config_path = project_path.join("pv.yml");
        state::fs::write_sensitive_file(&config_path, "php: \"8.4\"\n")?;
        state::fs::write_sensitive_file(&paths.ca_certificate(), "unused certificate")?;
        state::fs::write_sensitive_file(&paths.ca_private_key(), "unused private key")?;
        let project_input = LinkProjectInput {
            path: project_path.clone(),
            original_path: project_path,
            primary_hostname: "health-queue.test".to_owned(),
            config_path,
            desired_php_track: Some("8.4".to_owned()),
        };
        let mut database = Database::open(&paths)?;
        let project = database.link_project(project_input)?.project;
        database.record_managed_resource_track_installed(
            "frankenphp",
            "8.4",
            "8.4.0-pv1",
            &tempdir.path().join("frankenphp-8.4"),
        )?;
        drop(database);

        let scan = scan_runtime_health(
            paths.clone(),
            Some(Arc::new(ManagedResourceRuntimeCatalog::without_adapters()?)),
            None,
            gateway_listeners.source().ports(),
        )
        .await?;
        let queue = ReconciliationQueue::new();
        let mut backoff = RuntimeRecoveryBackoff::default();
        let detected_at = clock::now();
        assert!(backoff.scopes_due(detected_at, &scan).is_empty());

        let first_attempt_at = detected_at + Duration::from_secs(1);
        let scope = backoff
            .scopes_due(first_attempt_at, &scan)
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("expected a due runtime recovery scope"))?;
        let first_result = enqueue_runtime_recovery_job(
            &paths,
            &queue,
            &mut backoff,
            first_attempt_at,
            &scan,
            &scope,
        )
        .map_err(BackgroundReconciliationError::into_error)?;
        let Some(EnqueueResult::Queued(first_queued)) = first_result else {
            return Err(anyhow!("expected the first recovery to be queued"));
        };
        assert_eq!(
            backoff.next_scan_at(first_attempt_at),
            first_attempt_at + Duration::from_secs(5)
        );

        let coalesced_at = first_attempt_at + Duration::from_secs(5);
        assert!(matches!(
            enqueue_runtime_recovery_job(
                &paths,
                &queue,
                &mut backoff,
                coalesced_at,
                &scan,
                &scope,
            )
            .map_err(BackgroundReconciliationError::into_error)?,
            Some(EnqueueResult::Coalesced(_))
        ));
        assert_eq!(
            backoff.next_scan_at(coalesced_at),
            coalesced_at + Duration::from_secs(1)
        );
        drop(first_queued);

        let jobs_lock = JobsLock::acquire(&paths)?;
        let rejected_at = coalesced_at + Duration::from_secs(1);
        assert!(matches!(
            enqueue_runtime_recovery_job(&paths, &queue, &mut backoff, rejected_at, &scan, &scope,),
            Err(BackgroundReconciliationError::Admission(_))
        ));
        assert_eq!(
            backoff.next_scan_at(rejected_at),
            rejected_at + Duration::from_secs(1)
        );
        drop(jobs_lock);

        let accepted_at = rejected_at + Duration::from_secs(1);
        assert!(matches!(
            enqueue_runtime_recovery_job(&paths, &queue, &mut backoff, accepted_at, &scan, &scope,)
                .map_err(BackgroundReconciliationError::into_error)?,
            Some(EnqueueResult::Queued(_))
        ));
        assert_eq!(
            backoff.next_scan_at(accepted_at),
            accepted_at + Duration::from_secs(15)
        );

        let jobs_before_obsolete_scope = Database::open(&paths)?.recent_jobs()?.len();
        Database::open(&paths)?.unlink_project(&project.id)?;
        let obsolete_at = accepted_at + Duration::from_secs(15);
        assert!(
            enqueue_runtime_recovery_job(&paths, &queue, &mut backoff, obsolete_at, &scan, &scope,)
                .map_err(BackgroundReconciliationError::into_error)?
                .is_none()
        );
        assert_eq!(
            Database::open(&paths)?.recent_jobs()?.len(),
            jobs_before_obsolete_scope
        );
        assert_eq!(
            backoff.next_scan_at(obsolete_at),
            obsolete_at + Duration::from_secs(1)
        );

        Ok(())
    }

    #[tokio::test]
    async fn request_line_read_times_out_for_idle_connection() -> Result<()> {
        let clock = platform::clock::install_fake_for_test();
        let (_client, server) = duplex(1024);
        let mut transport = transport(server);

        let (line, ()) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(read_request_line(&mut transport).await?) },
            async { Ok(clock.advance_when_waiting(&REQUEST_LINE_TIMEOUT).await?) },
        )?;

        assert!(line.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn watcher_reconciliation_retries_after_jobs_lock_contention() -> Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let project = link_health_project(
            &paths,
            &tempdir.path().join("invalid-project"),
            "invalid-project.test",
            "php: [\n",
        )?;
        let jobs_lock = JobsLock::acquire(&paths)?;
        let task_paths = paths.clone();
        let scope = ReconciliationScope::project(project.id)?;
        let (_shutdown_sender, shutdown_receiver) = watch::channel(false);
        let task = tokio::spawn(async move {
            run_debounced_reconciliation_job(
                task_paths,
                &gateway_listeners,
                ReconciliationQueue::new(),
                scope,
                None,
                shutdown_receiver,
            )
            .await
        });

        clock::poll(Duration::from_millis(100)).await;
        assert!(Database::open(&paths)?.recent_jobs()?.is_empty());
        drop(jobs_lock);

        let result = real::timeout(Duration::from_secs(1), task).await??;
        assert!(matches!(
            result,
            Err(BackgroundReconciliationError::Execution { .. })
        ));
        assert_eq!(Database::open(&paths)?.recent_jobs()?.len(), 1);

        Ok(())
    }

    #[tokio::test]
    async fn watcher_reconciliation_stops_retrying_when_shutdown_is_requested() -> Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let project = link_health_project(
            &paths,
            &tempdir.path().join("invalid-project"),
            "invalid-project.test",
            "php: [\n",
        )?;
        let jobs_lock = JobsLock::acquire(&paths)?;
        let task_paths = paths.clone();
        let scope = ReconciliationScope::project(project.id)?;
        let (shutdown_sender, shutdown_receiver) = watch::channel(false);
        let task = tokio::spawn(async move {
            run_debounced_reconciliation_job(
                task_paths,
                &gateway_listeners,
                ReconciliationQueue::new(),
                scope,
                None,
                shutdown_receiver,
            )
            .await
        });

        clock::poll(Duration::from_millis(100)).await;
        assert!(Database::open(&paths)?.recent_jobs()?.is_empty());
        shutdown_sender
            .send(true)
            .map_err(|_error| anyhow!("watcher shutdown receiver was dropped"))?;
        let result = real::timeout(Duration::from_secs(1), task).await??;
        drop(jobs_lock);

        assert!(result.is_ok());
        assert!(Database::open(&paths)?.recent_jobs()?.is_empty());

        Ok(())
    }

    #[test]
    fn completed_startup_failure_is_not_reinserted_after_later_success() -> Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let error = crate::DaemonError::Io(std::io::Error::other("startup failed"));
        let mut database = Database::open(&paths)?;
        let failed = database.start_job("reconcile", "system")?;
        database.fail_job(&failed.id, &error.to_string())?;
        let repaired = database.start_job("reconcile", "system")?;
        database.complete_job_with_coverage(
            &repaired.id,
            "System reconciled",
            &[JobDiagnosticSubject::SystemReconciliation],
        )?;
        drop(database);

        handle_startup_task_result(
            &paths,
            Ok(Err(BackgroundReconciliationError::Execution {
                job_id: failed.id.clone(),
                error: Box::new(error),
                recording_error: None,
            })),
        )?;

        let database = Database::open(&paths)?;
        let jobs = database.recent_jobs()?;
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().any(|job| {
            job.id == failed.id
                && job.status == JobStatus::Failed
                && job.error.as_deref() == Some("I/O error: startup failed")
        }));
        assert!(jobs.iter().any(|job| {
            job.id == repaired.id && job.status == JobStatus::Succeeded && job.error.is_none()
        }));
        assert!(database.unresolved_job_failures()?.is_empty());

        Ok(())
    }

    #[test]
    fn tls_health_poll_targets_only_expiring_tls_project() -> Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let local_ca = platform::generate_local_ca()?;
        state::fs::write_sensitive_file(&paths.ca_certificate(), &local_ca.certificate_pem)?;
        state::fs::write_sensitive_file(&paths.ca_private_key(), &local_ca.private_key_pem)?;

        let valid_project = link_health_project(
            &paths,
            &tempdir.path().join("valid"),
            "m-valid.test",
            "env:\n  CERT: \"${tls.cert}\"\n",
        )?;
        let non_tls_project = link_health_project(
            &paths,
            &tempdir.path().join("non-tls"),
            "n-non-tls.test",
            "php: \"8.4\"\n",
        )?;
        let invalid_project = link_health_project(
            &paths,
            &tempdir.path().join("invalid"),
            "a-invalid.test",
            "env: [\n",
        )?;
        assert!(config::ProjectConfigFile::read_from_root(&invalid_project.path).is_err());
        let malformed_cert_only_project = link_health_project(
            &paths,
            &tempdir.path().join("malformed-cert-only"),
            "b-malformed-cert-only.test",
            "env: [\n",
        )?;
        let malformed_key_only_project = link_health_project(
            &paths,
            &tempdir.path().join("malformed-key-only"),
            "c-malformed-key-only.test",
            "env: [\n",
        )?;
        let expiring_project = link_health_project(
            &paths,
            &tempdir.path().join("expiring"),
            "z-expiring.test",
            "env:\n  CERT: \"${tls.cert}\"\n",
        )?;
        write_project_certificate(&paths, &valid_project, &local_ca, 365)?;
        write_project_certificate(&paths, &expiring_project, &local_ca, 7)?;
        write_project_certificate(&paths, &invalid_project, &local_ca, 7)?;
        write_project_certificate(&paths, &malformed_cert_only_project, &local_ca, 7)?;
        write_project_certificate(&paths, &malformed_key_only_project, &local_ca, 7)?;
        state::fs::remove_file(&paths.project_tls_private_key(&malformed_cert_only_project.id))?;
        state::fs::remove_file(&paths.project_tls_certificate(&malformed_key_only_project.id))?;

        let Some(database) = Database::open_read_only(&paths)? else {
            anyhow::bail!("health test database was not created");
        };
        let scopes = collect_project_tls_health_scopes(&paths, &database)?;
        let mut expected_scopes = vec![
            ReconciliationScope::project(expiring_project.id.clone())?,
            ReconciliationScope::project(invalid_project.id.clone())?,
            ReconciliationScope::project(malformed_cert_only_project.id.clone())?,
            ReconciliationScope::project(malformed_key_only_project.id.clone())?,
        ];
        expected_scopes.sort();

        assert_eq!(scopes, expected_scopes);
        assert!(state::fs::path_entry_exists(
            &paths.project_tls_certificate(&valid_project.id)
        )?);
        assert!(!state::fs::path_entry_exists(
            &paths.project_tls_certificate(&non_tls_project.id)
        )?);

        Ok(())
    }

    #[test]
    fn tls_health_collector_skips_malformed_project_without_existing_tls_artifacts() -> Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let local_ca = platform::generate_local_ca()?;
        state::fs::write_sensitive_file(&paths.ca_certificate(), &local_ca.certificate_pem)?;
        state::fs::write_sensitive_file(&paths.ca_private_key(), &local_ca.private_key_pem)?;

        let project = link_health_project(
            &paths,
            &tempdir.path().join("invalid"),
            "invalid.test",
            "env: [\n",
        )?;

        let Some(database) = Database::open_read_only(&paths)? else {
            anyhow::bail!("health test database was not created");
        };
        assert!(collect_project_tls_health_scopes(&paths, &database)?.is_empty());
        assert!(!state::fs::path_entry_exists(
            &paths.project_tls_certificate(&project.id)
        )?);

        Ok(())
    }

    fn link_health_project(
        paths: &PvPaths,
        project_path: &Utf8Path,
        primary_hostname: &str,
        config_source: &str,
    ) -> Result<ProjectRecord> {
        let config_path = project_path.join("pv.yml");
        state::fs::write_sensitive_file(&config_path, config_source)?;
        let mut database = Database::open(paths)?;
        Ok(database
            .link_project(LinkProjectInput {
                path: project_path.to_path_buf(),
                original_path: project_path.to_path_buf(),
                primary_hostname: primary_hostname.to_owned(),
                config_path,
                desired_php_track: None,
            })?
            .project)
    }

    fn write_project_certificate(
        paths: &PvPaths,
        project: &ProjectRecord,
        local_ca: &platform::GeneratedLocalCa,
        remaining_days: i64,
    ) -> Result<()> {
        let ca_key_pair = KeyPair::from_pem(&local_ca.private_key_pem)?;
        let issuer = Issuer::from_ca_cert_pem(&local_ca.certificate_pem, ca_key_pair)?;
        let primary_hostname = project
            .primary_hostname
            .as_deref()
            .ok_or_else(|| anyhow!("expected Project `{}` to have a hostname", project.slug))?;
        let mut params = CertificateParams::new(vec![primary_hostname.to_string()])?;
        let now = OffsetDateTime::now_utc();
        params.not_before = now - CertificateDuration::days(1);
        params.not_after = now + CertificateDuration::days(remaining_days);
        params
            .distinguished_name
            .push(DnType::CommonName, primary_hostname);
        params.use_authority_key_identifier_extension = true;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let certificate = params.signed_by(&key_pair, &issuer)?;
        state::fs::write_sensitive_file(
            &paths.project_tls_certificate(&project.id),
            &format!("{}{}", certificate.pem(), local_ca.certificate_pem),
        )?;
        state::fs::write_sensitive_file(
            &paths.project_tls_private_key(&project.id),
            &key_pair.serialize_pem(),
        )?;

        Ok(())
    }
}
