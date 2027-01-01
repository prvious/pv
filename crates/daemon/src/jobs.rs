use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use crate::gateway::{
    CADDY_NOT_INSTALLED, ProjectGatewayOutcome, reconcile_all_gateway_runtimes,
    reconcile_gateway_runtimes, reconcile_project_gateway_runtimes, require_php_restart_eligible,
    restart_running_php_workers,
};
use crate::hooks::DaemonHooks;
use crate::ipc::LocalStream;
use crate::managed_resources::{
    ManagedResourceUpdateReport, RuntimeCatalog, install_missing_resource_tracks,
    reconcile_persisted_resource_track, reconcile_system_resources,
    require_resource_restart_eligible, restart_running_resource,
    stop_undemanded_system_resource_runtimes, system_installs_are_missing,
    verify_system_resource_installations,
};
use crate::project_env::{
    ProjectApplyStage, ProjectEnvReconciliationSummary, SystemDemand, apply_project_env,
    check_applied_dependencies, discover_project_demand, record_project_env_failure,
};
use crate::reconciliation::{
    EnqueueResult, QueueRequest, QueuedReconciliation, ReconciliationQueue, ReconciliationScope,
    RunningReconciliation, UpdateScope,
};
use crate::structured_log::{
    self, PhaseOutcome, ReconciliationPhase, ReconciliationPhaseLog, usize_as_u64,
};
use crate::{DaemonError, GatewayListenerHolder, Result, sweep};
use platform::clock::{self, Limit};
use protocol::{DaemonEvent, DaemonResponse, DaemonTransport, JobDownloadProgress, write_line};
use resources::{
    ManagedResourceCommandError, ManagedResourceUpdate, ResourceOperation, ResourceOperationOutcome,
};
use state::{
    Database, JobDiagnosticSubject, ManagedResourceDesiredState, ManagedResourceTrackRecord,
    ProjectEnvObservedStatus, ProjectRecord, PvPaths, ResourceAllocationStatus, ResourceTrack,
    RuntimeObservedStatus, RuntimeSubject, StateError, fs,
};
use tokio::io::AsyncWrite;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::{oneshot, watch};

const FOREGROUND_JOB_HEARTBEAT_INTERVAL: Limit =
    Limit::new("job heartbeat", Duration::from_secs(10));
/// How long one write to a job's stream may take before PV stops streaming to that client.
const FOREGROUND_JOB_STREAM_WRITE_TIMEOUT: Limit =
    Limit::new("job stream write", Duration::from_millis(100));
const FOREGROUND_JOB_PROGRESS_BUFFER: usize = 16;
const FOREGROUND_JOB_QUEUE_HEARTBEAT: &str = "Waiting for the reconciliation slot";
const JOBS_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug)]
enum ForegroundJobEvent {
    Heartbeat,
    Log {
        message: String,
        delivered: oneshot::Sender<()>,
    },
    DownloadProgress(JobDownloadProgress),
}

pub(crate) struct ForegroundJobProgress(Sender<ForegroundJobEvent>);

impl ForegroundJobProgress {
    pub(crate) async fn log(&self, message: impl Into<String>) {
        let (delivered, acknowledgement) = oneshot::channel();
        if self
            .0
            .send(ForegroundJobEvent::Log {
                message: message.into(),
                delivered,
            })
            .await
            .is_ok()
        {
            let _result = acknowledgement.await;
        }
    }
}

pub struct JobSuccess {
    pub summary: String,
    pub(crate) coverage: Vec<JobDiagnosticSubject>,
}

impl JobSuccess {
    pub(crate) fn skipped_resource_restart(resource_name: &str, track: &str, state: &str) -> Self {
        Self {
            summary: format!(
                "Restart of {resource_name} track {track} skipped because the track is no longer {state}"
            ),
            coverage: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DaemonDownloadProgress {
    sender: Option<Sender<ForegroundJobEvent>>,
    phase_log: Arc<ReconciliationPhaseLog>,
    manifest_snapshot: Arc<OnceLock<resources::Result<resources::ArtifactManifest>>>,
    install_failures: Arc<Mutex<BTreeMap<String, String>>>,
    suppress_operation_phases: bool,
}

impl DaemonDownloadProgress {
    fn new(log: ReconciliationPhaseLog, sender: Option<Sender<ForegroundJobEvent>>) -> Self {
        Self {
            sender,
            phase_log: Arc::new(log),
            manifest_snapshot: Arc::default(),
            install_failures: Arc::default(),
            suppress_operation_phases: false,
        }
    }

    pub(crate) fn set_install_failure(&self, label: String, failure: Option<String>) {
        let mut failures = self
            .install_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(failure) = failure {
            failures.insert(label, failure);
        } else {
            failures.remove(&label);
        }
    }

    pub(crate) fn install_failure(&self, label: &str) -> Option<String> {
        let failures = self
            .install_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        failures.get(label).cloned()
    }

    /// Keeps foreground download reporting and structured diagnostics but stops writing timed
    /// operation records, so work already covered by an open phase is not timed again inside
    /// it.
    fn suppressing_operation_phases(mut self) -> Self {
        self.suppress_operation_phases = true;
        self
    }

    /// A clone for retrying the Resources phase. A cached snapshot failure must not be replayed,
    /// so the retry gets a fresh cell and re-fetches; a cached success is kept, so one successful
    /// refresh is still shared across the pass.
    fn retrying_manifest_snapshot(&self) -> Self {
        let mut retry = self.clone();
        if matches!(self.manifest_snapshot.get(), Some(Err(_))) {
            retry.manifest_snapshot = Arc::new(OnceLock::new());
        }

        retry
    }

    pub(crate) fn manifest_snapshot(
        &self,
        policy: resources::ManifestPolicy,
        commands: &resources::ManagedResourceCommands,
        client: &dyn resources::ResourceHttpClient,
    ) -> Result<&resources::ArtifactManifest> {
        self.manifest_snapshot
            .get_or_init(|| commands.manifest_snapshot(policy, client, self))
            .as_ref()
            .map_err(|error| resources::ManagedResourceCommandError::from(error.clone()).into())
    }
}

impl resources::DownloadProgress for DaemonDownloadProgress {
    fn report(
        &self,
        artifact: &resources::ManifestArtifact,
        event: resources::DownloadProgressEvent,
    ) {
        let Some(sender) = &self.sender else {
            return;
        };
        let _sent = sender.try_send(ForegroundJobEvent::DownloadProgress(JobDownloadProgress {
            resource: artifact.resource_name().as_str().to_string(),
            track: artifact.track().as_str().to_string(),
            artifact_version: artifact.artifact_version().as_str().to_string(),
            downloaded_bytes: event.downloaded_bytes(),
            total_bytes: artifact.size(),
        }));
    }

    fn operation_started(&self, operation: ResourceOperation<'_>) {
        self.phase_log
            .report_progress(resource_operation_phase(operation));
    }

    fn manifest_warning(&self, warning: &str) {
        self.phase_log.artifact_manifest_warning(warning);
    }

    fn operation_finished(&self, event: resources::ResourceOperationEvent<'_>) {
        let phase_log = &self.phase_log;
        if self.suppress_operation_phases {
            // The owning phase already times this work, but a cached-manifest fallback still
            // has to be reported, so it is recorded as a plain diagnostic instead.
            if let ResourceOperation::Manifest = event.operation
                && let ResourceOperationOutcome::Fallback { reason } = event.outcome
            {
                phase_log.artifact_manifest_fallback(reason);
            }

            return;
        }
        let phase = resource_operation_phase(event.operation);
        let (subject, counts): (_, &[(&str, u64)]) = match event.operation {
            ResourceOperation::Manifest => {
                ("artifact_manifest".to_owned(), &[("manifest_count", 1)])
            }
            ResourceOperation::Download(artifact) => (
                artifact_subject(artifact),
                &[("artifact_count", 1), ("artifact_bytes", artifact.size())],
            ),
            ResourceOperation::Install(artifact) => {
                (artifact_subject(artifact), &[("artifact_count", 1)])
            }
        };
        let (outcome, fields): (_, &[(&str, &str)]) = match event.outcome {
            ResourceOperationOutcome::Succeeded if phase == ReconciliationPhase::Manifest => {
                (PhaseOutcome::Succeeded, &[("manifest_source", "latest")])
            }
            ResourceOperationOutcome::Succeeded => (PhaseOutcome::Succeeded, &[]),
            ResourceOperationOutcome::Failed => (PhaseOutcome::Failed, &[]),
            ResourceOperationOutcome::Skipped => (PhaseOutcome::Skipped, &[]),
            ResourceOperationOutcome::Fallback { reason } => (
                PhaseOutcome::Fallback,
                &[("manifest_source", "cached"), ("fallback_reason", reason)],
            ),
        };
        phase_log.completed_with_fields(phase, &subject, outcome, event.elapsed, counts, fields);
    }
}

fn resource_operation_phase(operation: ResourceOperation<'_>) -> ReconciliationPhase {
    match operation {
        ResourceOperation::Manifest => ReconciliationPhase::Manifest,
        ResourceOperation::Download(_artifact) => ReconciliationPhase::Download,
        ResourceOperation::Install(_artifact) => ReconciliationPhase::Install,
    }
}

fn artifact_subject(artifact: &resources::ManifestArtifact) -> String {
    format!(
        "{}:{}:{}",
        artifact.resource_name(),
        artifact.track(),
        artifact.artifact_version()
    )
}

pub(crate) async fn run_job(
    gateway_listeners: &GatewayListenerHolder,
    queue: Arc<ReconciliationQueue>,
    mut transport: DaemonTransport<LocalStream>,
    kind: &str,
    scope: &str,
    runtime_catalog: &RuntimeCatalog,
) -> Result<()> {
    let paths = &queue.paths;
    let request = match QueueRequest::foreground(kind, scope) {
        Ok(request) => request,
        Err(message) => {
            return Ok(write_line(&mut transport, &DaemonResponse::error(message)).await?);
        }
    };
    let mut restart_database = None;
    let admission = match &request {
        QueueRequest::Reconcile(scope) => enqueue_foreground_reconciliation_job(&queue, scope),
        QueueRequest::RestartResource(ReconciliationScope::Resource(resource)) => {
            let resource = resource.get();
            let mut database = Database::open(paths)?;
            let result = queue.enqueue_with(request.clone(), |kind, scope| {
                if resource.resource_name == "php" {
                    require_php_restart_eligible(paths, &database, &resource.track)?;
                } else {
                    require_resource_restart_eligible(paths, &database, resource)?;
                }
                Ok(database.start_job(kind, scope)?)
            });
            restart_database = Some(database);
            result
        }
        _ => queue.enqueue(request),
    };
    let queued = match admission {
        Ok(EnqueueResult::Queued(queued)) => queued,
        Ok(EnqueueResult::Coalesced(job_id)) => {
            let response = if kind == "reconcile" {
                DaemonResponse::accepted("reconciliation already queued or running", job_id)
            } else {
                DaemonResponse::error(format!("{kind} already queued or running"))
            };
            return Ok(write_line(&mut transport, &response).await?);
        }
        Err(error) => {
            let message = match &error {
                DaemonError::State(error @ StateError::CoordinationLockHeld { .. }) => {
                    error.to_string()
                }
                DaemonError::State(error @ StateError::ProjectNotFound { .. })
                    if kind == "reconcile" =>
                {
                    error.to_string()
                }
                DaemonError::ManagedResourceCommand(
                    error @ ManagedResourceCommandError::TrackNotInstalled { .. },
                ) => error.to_string(),
                DaemonError::ManagedResourceNotRunning { .. }
                | DaemonError::NoRunningPhpWorkers { .. }
                | DaemonError::PhpWorkerConfigNotApplied { .. } => error.to_string(),
                _ => return Err(error),
            };
            return Ok(write_line(&mut transport, &DaemonResponse::error(message)).await?);
        }
    };

    stream_foreground_job(
        &mut transport,
        queued,
        runtime_catalog,
        gateway_listeners,
        restart_database,
    )
    .await
}

pub(crate) type JobResult<T> = std::result::Result<T, JobError>;

pub(crate) enum JobError {
    Admission(Box<DaemonError>),
    Execution {
        job_id: String,
        error: Box<DaemonError>,
        recording_error: Option<Box<DaemonError>>,
    },
}

impl JobError {
    pub(crate) fn admission(error: impl Into<DaemonError>) -> Self {
        Self::Admission(Box::new(error.into()))
    }

    pub(crate) fn into_error(self) -> DaemonError {
        match self {
            Self::Admission(error) => *error,
            Self::Execution {
                error,
                recording_error,
                ..
            } => *recording_error.unwrap_or(error),
        }
    }
}

pub(crate) fn enqueue_background_reconciliation_job(
    queue: &Arc<ReconciliationQueue>,
    scope: ReconciliationScope,
) -> Result<Option<EnqueueResult>> {
    if let ReconciliationScope::Project(id) = &scope
        && !project_exists(&queue.paths, id.get())?
    {
        return Ok(None);
    }

    queue.enqueue(QueueRequest::Reconcile(scope)).map(Some)
}

fn project_exists(paths: &PvPaths, project_id: &str) -> Result<bool> {
    Ok(Database::open(paths)?.project_by_id(project_id)?.is_some())
}

pub(crate) enum ScheduledReconciliation {
    Startup,
    Debounced(ReconciliationScope),
}

impl ScheduledReconciliation {
    pub(crate) async fn run(
        self,
        gateway_listeners: &GatewayListenerHolder,
        queue: &Arc<ReconciliationQueue>,
        runtime_catalog: &RuntimeCatalog,
        mut shutdown: watch::Receiver<bool>,
    ) -> JobResult<()> {
        let paths = &queue.paths;
        let mut waiting_for_jobs_lock = false;
        let queued = loop {
            let admission = match &self {
                Self::Startup => {
                    // Always drain admission, including on shutdown. An enqueue error still
                    // needs reporting and a queued job must be abandoned by its owner.
                    let queue = queue.clone();
                    tokio::task::spawn_blocking(move || queue.enqueue(QueueRequest::StartupSystem))
                        .await
                        .map_err(JobError::admission)?
                        .map(Some)
                }
                Self::Debounced(scope) => {
                    enqueue_background_reconciliation_job(queue, scope.clone())
                }
            };
            match admission {
                Ok(Some(EnqueueResult::Queued(queued))) => break queued,
                Ok(Some(EnqueueResult::Coalesced(_)) | None) => return Ok(()),
                Err(DaemonError::State(StateError::CoordinationLockHeld { path }))
                    if path == paths.jobs_lock() =>
                {
                    if matches!(self, Self::Startup) && *shutdown.borrow() {
                        return Ok(());
                    }
                    if !waiting_for_jobs_lock {
                        waiting_for_jobs_lock = true;
                        let scope = match &self {
                            Self::Startup => &ReconciliationScope::System,
                            Self::Debounced(scope) => scope,
                        };
                        structured_log::reconciliation_waiting_for_jobs_lock(
                            paths,
                            &scope.to_string(),
                        );
                    }
                    tokio::select! {
                        () = clock::poll(JOBS_LOCK_RETRY_INTERVAL) => {}
                        _ = shutdown.wait_for(|stop| *stop) => return Ok(()),
                    }
                }
                Err(error) => return Err(JobError::admission(error)),
            }
        };

        let Some(running) = wait_for_background_turn(queued, &mut shutdown).await else {
            return Ok(());
        };
        let startup_shutdown = matches!(self, Self::Startup).then_some(&shutdown);
        complete_running_background_reconciliation_job(
            gateway_listeners,
            running,
            runtime_catalog,
            startup_shutdown,
        )
        .await
    }
}

async fn wait_for_background_turn(
    queued: QueuedReconciliation,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<RunningReconciliation> {
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|stop| *stop) => None,
        running = queued.wait_for_turn() => Some(running),
    }
}

pub(crate) async fn complete_queued_background_reconciliation_job(
    gateway_listeners: &GatewayListenerHolder,
    queued: QueuedReconciliation,
    runtime_catalog: &RuntimeCatalog,
) -> JobResult<()> {
    let running = queued.wait_for_turn().await;

    complete_running_background_reconciliation_job(
        gateway_listeners,
        running,
        runtime_catalog,
        None,
    )
    .await
}

async fn complete_running_background_reconciliation_job(
    gateway_listeners: &GatewayListenerHolder,
    running: RunningReconciliation,
    runtime_catalog: &RuntimeCatalog,
    shutdown: Option<&watch::Receiver<bool>>,
) -> JobResult<()> {
    let result = complete_job(
        &running,
        runtime_catalog,
        gateway_listeners,
        JobSource::Background(shutdown),
    )
    .await;
    running.finish();
    result.map(drop)
}

fn enqueue_foreground_reconciliation_job(
    queue: &Arc<ReconciliationQueue>,
    scope: &ReconciliationScope,
) -> Result<EnqueueResult> {
    let require_project = || -> state::Result<()> {
        if let ReconciliationScope::Project(id) = scope {
            Database::open(&queue.paths)?.require_project(id.get())?;
        }
        Ok(())
    };
    require_project()?;
    let result = queue.enqueue(QueueRequest::Reconcile(scope.clone()))?;
    if matches!(result, EnqueueResult::Coalesced(_)) {
        require_project()?;
    }
    Ok(result)
}

async fn wait_for_foreground_turn<Stream: AsyncWrite + Unpin>(
    queued: QueuedReconciliation,
    transport: &mut DaemonTransport<Stream>,
    mut stream_is_open: bool,
) -> (RunningReconciliation, bool) {
    let job_id = queued.job_id().to_string();
    let wait_for_turn = queued.wait_for_turn();
    tokio::pin!(wait_for_turn);
    let heartbeat = clock::sleep(&FOREGROUND_JOB_HEARTBEAT_INTERVAL);
    tokio::pin!(heartbeat);

    loop {
        tokio::select! {
            biased;
            running = &mut wait_for_turn => return (running, stream_is_open),
            _ = &mut heartbeat, if stream_is_open => {
                heartbeat.set(clock::sleep(&FOREGROUND_JOB_HEARTBEAT_INTERVAL));
                let event = DaemonEvent::Log {
                    job_id: &job_id,
                    message: FOREGROUND_JOB_QUEUE_HEARTBEAT,
                };
                if write_foreground_event(transport, &event).await.is_err() {
                    stream_is_open = false;
                }
            }
        }
    }
}

async fn stream_foreground_job(
    transport: &mut DaemonTransport<LocalStream>,
    queued: QueuedReconciliation,
    runtime_catalog: &RuntimeCatalog,
    gateway_listeners: &GatewayListenerHolder,
    mut restart_database: Option<Database>,
) -> Result<()> {
    let response = DaemonResponse::accepted("job accepted", queued.job_id());
    let accepted = if restart_database.is_some() {
        write_foreground_event(transport, &response).await
    } else {
        write_line(transport, &response)
            .await
            .map_err(DaemonError::from)
    };
    let (running, open) = wait_for_foreground_turn(queued, transport, accepted.is_ok()).await;
    let job_id = running.job_id();
    let request = running.request();
    let scope = request.scope_text();
    let kind = request.kind();
    let (message, heartbeat) = match request {
        QueueRequest::RestartResource(_) => (None, "Managed Resource restart still running"),
        QueueRequest::Update(_) => (
            Some("Managed Resource update started"),
            "Managed Resource update still running",
        ),
        _ => (
            Some(reconciliation_started_message(running.scope())),
            "Reconciliation still running",
        ),
    };
    let start = DaemonEvent::JobStarted {
        job_id,
        kind,
        scope: &scope,
    };
    let started = if !open {
        Ok(())
    } else if let Some(message) = message {
        async {
            write_line(transport, &start).await?;
            write_line(transport, &DaemonEvent::Log { job_id, message }).await
        }
        .await
        .map_err(DaemonError::from)
    } else {
        write_foreground_event(transport, &start).await
    };

    // Admission commits the daemon to finishing the job even if the client has left.
    let streaming = open && started.is_ok();
    let (sender, events) = channel(FOREGROUND_JOB_PROGRESS_BUFFER);
    let (phase_sender, phases) = watch::channel(Vec::new());
    let execute = async {
        if let QueueRequest::RestartResource(ReconciliationScope::Resource(resource)) = request {
            let resource = resource.get();
            let progress = ForegroundJobProgress(sender);
            let paths = running.paths();
            return if resource.resource_name == "php" {
                restart_running_php_workers(paths, &resource.track, progress).await
            } else {
                restart_running_resource(paths, resource, runtime_catalog, progress).await
            };
        }
        // On the heap, because the futures around it would each take its size on the stack.
        Box::pin(complete_job(
            &running,
            runtime_catalog,
            gateway_listeners,
            JobSource::Foreground(streaming.then_some((sender, phase_sender))),
        ))
        .await
        .map_err(JobError::into_error)
    };
    let (result, subscriber) = stream_progress(
        streaming.then_some(transport),
        job_id,
        heartbeat,
        execute,
        events,
        phases,
    )
    .await;

    // A restart retains the connection used to check eligibility and create its job.
    // A failed write leaves the reservation responsible for marking it abandoned.
    if let Some(database) = &mut restart_database {
        let paths = running.paths();
        match &result {
            Ok(JobSuccess { summary, coverage }) => {
                database.finish_job(job_id, Ok(summary), coverage)?;
                structured_log::job_completed(paths, job_id, kind, &scope, summary);
            }
            Err(error) => {
                let message = error.to_string();
                database.fail_job(job_id, &message)?;
                structured_log::job_failed(paths, job_id, kind, &scope, &message);
            }
        }
    }
    let streamed = if let Some(transport) = subscriber {
        write_job_result(
            transport,
            job_id,
            result
                .map(|job| job.summary)
                .map_err(|error| error.to_string()),
        )
        .await
    } else if restart_database.is_some() {
        Ok(())
    } else {
        started.and(result.map(drop)).and(accepted)
    };
    running.finish();
    streamed
}

async fn write_job_result<Stream: AsyncWrite + Unpin>(
    transport: &mut DaemonTransport<Stream>,
    job_id: &str,
    result: std::result::Result<String, String>,
) -> Result<()> {
    let event = match &result {
        Ok(summary) => DaemonEvent::JobCompleted { job_id, summary },
        Err(error) => DaemonEvent::JobFailed { job_id, error },
    };
    write_foreground_event(transport, &event).await
}

async fn stream_progress<'a, Stream: AsyncWrite + Unpin, Output>(
    transport: Option<&'a mut DaemonTransport<Stream>>,
    job_id: &str,
    heartbeat_message: &'static str,
    completion: impl Future<Output = Output>,
    mut events: Receiver<ForegroundJobEvent>,
    mut phases: watch::Receiver<Vec<ReconciliationPhase>>,
) -> (Output, Option<&'a mut DaemonTransport<Stream>>) {
    let Some(transport) = transport else {
        drop(events);
        return (completion.await, None);
    };
    let heartbeat = clock::sleep(&FOREGROUND_JOB_HEARTBEAT_INTERVAL);
    tokio::pin!(heartbeat);
    tokio::pin!(completion);
    let mut phases_open = true;
    let mut next_phase = 0;

    let result = loop {
        let event = tokio::select! {
            biased;
            changed = phases.changed(), if phases_open => {
                phases_open = changed.is_ok()
                    && write_pending_phases(transport, job_id, &mut phases, &mut next_phase).await;
                continue;
            }
            result = &mut completion => break result,
            Some(event) = events.recv() => event,
            _ = &mut heartbeat => {
                heartbeat.set(clock::sleep(&FOREGROUND_JOB_HEARTBEAT_INTERVAL));
                ForegroundJobEvent::Heartbeat
            }
        };
        let (message, acknowledgement) = match event {
            ForegroundJobEvent::Log {
                ref message,
                delivered,
            } => (DaemonEvent::Log { job_id, message }, Some(delivered)),
            ForegroundJobEvent::Heartbeat => (
                DaemonEvent::Log {
                    job_id,
                    message: heartbeat_message,
                },
                None,
            ),
            ForegroundJobEvent::DownloadProgress(ref progress) => {
                (DaemonEvent::DownloadProgress { job_id, progress }, None)
            }
        };
        let write = write_foreground_event(transport, &message);
        let write_result = if let Some(delivered) = acknowledgement {
            // Offer the warning before allowing the restart to proceed, even if the write fails.
            let result = write.await;
            let _result = delivered.send(());
            result
        } else {
            tokio::select! {
                result = &mut completion => break result,
                written = write => written,
            }
        };
        if write_result.is_err() {
            // A disconnected or stalled caller never owns the job.
            drop(events);
            return (completion.await, None);
        }
    };

    if phases.borrow().len() > next_phase {
        write_pending_phases(transport, job_id, &mut phases, &mut next_phase).await;
    }
    (result, Some(transport))
}

async fn write_pending_phases<Stream: AsyncWrite + Unpin>(
    transport: &mut DaemonTransport<Stream>,
    job_id: &str,
    phases: &mut watch::Receiver<Vec<ReconciliationPhase>>,
    next_phase: &mut usize,
) -> bool {
    let pending = {
        let phases = phases.borrow_and_update();
        phases.get(*next_phase..).unwrap_or_default().to_vec()
    };
    *next_phase += pending.len();

    for phase in pending {
        let event = DaemonEvent::Progress {
            job_id,
            message: phase.as_str(),
        };
        if write_foreground_event(transport, &event).await.is_err() {
            return false;
        }
    }

    true
}

async fn write_foreground_event<Stream: AsyncWrite + Unpin>(
    transport: &mut DaemonTransport<Stream>,
    event: &impl serde::Serialize,
) -> Result<()> {
    let write = write_line(transport, event);
    match clock::timeout(&FOREGROUND_JOB_STREAM_WRITE_TIMEOUT, write).await {
        Ok(result) => result.map_err(DaemonError::from),
        Err(_error) => Err(DaemonError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "foreground job terminal event write timed out",
        ))),
    }
}

/// Refuse drifted dependencies and established resources that are not ready.
/// New demands without allocations or environment values can still be provisioned.
fn unready_established_resource_projects<'a>(
    paths: &PvPaths,
    database: &Database,
    projects: &'a [ProjectRecord],
    reconciled: &ResourceTrack,
) -> Result<Vec<(&'a ProjectRecord, DaemonError)>> {
    let tracks = database.managed_resource_tracks()?;
    let observations = database.runtime_observed_states()?;
    let mut failures = Vec::new();
    for project in projects {
        let demands = database.project_managed_resources(&project.id)?;
        if demands.is_empty() {
            continue;
        }
        if let Err(error) = check_applied_dependencies(paths, database, project, &demands) {
            failures.push((project, error));
            continue;
        }
        for demand in demands {
            let mut allocations =
                database.resource_allocations(&project.id, &demand.resource_name)?;
            allocations
                .retain(|allocation| allocation.status != ResourceAllocationStatus::Inactive);
            if allocations.is_empty()
                && ManagedResourceTrackRecord::find(&tracks, &demand.resource_name, &demand.track)
                    .is_none_or(|track| track.env.is_empty())
            {
                continue;
            }

            // This scope repairs its own allocations during Resources. For any sibling,
            // a running shared runtime cannot vouch for an unready Project allocation.
            if &demand != reconciled
                && let Some(allocation) = allocations
                    .into_iter()
                    .find(|allocation| allocation.status != ResourceAllocationStatus::Ready)
            {
                failures.push((
                    project,
                    config::ConfigError::MissingAllocationEnvContext {
                        resource: demand.resource_name,
                        allocation: allocation.allocation_name,
                    }
                    .into(),
                ));
                break;
            }
            let observed = observations.iter().find(|observed| {
                matches!(
                    &observed.subject,
                    RuntimeSubject::Resource { name, track }
                        if name == &demand.resource_name && track == &demand.track
                )
            });
            let problem = match observed {
                Some(observed) if observed.status == RuntimeObservedStatus::Running => continue,
                Some(observed) => format!(
                    "is {}: {}",
                    observed.status.as_str(),
                    observed
                        .message
                        .as_deref()
                        .unwrap_or("no diagnostic recorded")
                ),
                None => "has no observed state".to_owned(),
            };
            failures.push((
                project,
                DaemonError::ProjectEnvDependenciesNotApplied {
                    project_id: project.id.clone(),
                    reason: format!(
                        "required resource {} track {} {problem}",
                        demand.resource_name, demand.track
                    ),
                },
            ));
            break;
        }
    }
    // Diagnostics have always been recorded in ID order, independent of listing order.
    failures.sort_unstable_by_key(|(project, _)| &project.id);
    Ok(failures)
}

enum JobSource<'a> {
    // A disconnected foreground job still runs, without a subscriber.
    Foreground(
        Option<(
            Sender<ForegroundJobEvent>,
            watch::Sender<Vec<ReconciliationPhase>>,
        )>,
    ),
    // Only the startup system reconciliation observes shutdown during execution.
    Background(Option<&'a watch::Receiver<bool>>),
}

async fn complete_job(
    running: &RunningReconciliation,
    runtime_catalog: &RuntimeCatalog,
    gateway_listeners: &GatewayListenerHolder,
    source: JobSource<'_>,
) -> JobResult<JobSuccess> {
    let paths = running.paths();
    let job_id = running.job_id();
    let kind = running.request().kind();
    let update = matches!(running.request(), QueueRequest::Update(_));
    let background = matches!(source, JobSource::Background(_));
    let (subscriber, shutdown) = match source {
        JobSource::Foreground(subscriber) => (subscriber, None),
        JobSource::Background(shutdown) => (None, shutdown),
    };
    let scope = running.scope();
    let scope_text = running.request().scope_text();
    let (sender, phases) = subscriber.unzip();
    let log = ReconciliationPhaseLog::new(paths, job_id, kind, &scope_text).with_progress(phases);
    let job = Reconciliation {
        paths,
        catalog: runtime_catalog,
        hooks: running.hooks(),
        progress: DaemonDownloadProgress::new(log, sender),
    };
    let phase_log = &job.progress.phase_log;
    phase_log.completed(
        ReconciliationPhase::Queue,
        "job",
        PhaseOutcome::Succeeded,
        running.queue_wait(),
        &[],
    );
    let mut failure_subject = None;
    let result = match scope.effective() {
        ReconciliationScope::System => match running.request() {
            QueueRequest::Update(scope) => {
                job.apply_update(*scope, gateway_listeners, &mut failure_subject)
                    .await
            }
            _ => {
                job.reconcile_system(gateway_listeners, shutdown, None)
                    .await
            }
        },
        ReconciliationScope::Resource(resource)
            if gateway_runtime_resource(&resource.get().resource_name) =>
        {
            reconcile_gateway_runtimes(paths, gateway_listeners, phase_log).await
        }
        ReconciliationScope::Resource(resource) => job.reconcile_resource(resource.get()).await,
        ReconciliationScope::Project(id) => {
            job.reconcile_project(
                gateway_listeners,
                id.get(),
                background,
                &mut failure_subject,
            )
            .await
        }
    };
    // Whatever the job's outcome: a failing Project must not let leftovers pile up.
    if let ReconciliationScope::System = scope.effective() {
        sweep::remove_leftovers(paths).await;
    }

    let coverage_count = result
        .as_ref()
        .map_or(0, |completed| completed.coverage.len());
    let finalization_timer = phase_log.start(ReconciliationPhase::Finalization, "job");
    let completion = record_job_result(running, &scope_text, result, failure_subject);
    let outcome = PhaseOutcome::from_succeeded(completion.is_ok());
    if update {
        finalization_timer.finish(outcome, &[]);
    } else {
        finalization_timer.finish(
            outcome,
            &[
                (
                    "total_execution_ms",
                    structured_log::elapsed_milliseconds(running.execution_elapsed()),
                ),
                ("coverage_count", usize_as_u64(coverage_count)),
            ],
        );
    }
    completion
}

fn record_job_result(
    running: &RunningReconciliation,
    scope: &str,
    result: Result<JobSuccess>,
    failure_subject: Option<JobDiagnosticSubject>,
) -> JobResult<JobSuccess> {
    let paths = running.paths();
    let job_id = running.job_id();
    let kind = running.request().kind();
    let update = matches!(running.request(), QueueRequest::Update(_));
    let record = |outcome: std::result::Result<&str, &str>, subjects: &[JobDiagnosticSubject]| {
        let recorded = Database::open(paths)
            .and_then(|mut database| database.finish_job(job_id, outcome, subjects))
            .map_err(DaemonError::from);
        if recorded.is_ok() || update {
            structured_log::job_finished(
                paths,
                job_id,
                kind,
                scope,
                outcome,
                recorded.as_ref().err(),
            );
        }
        recorded
    };
    let failed = |error, recording_error| JobError::Execution {
        job_id: job_id.to_owned(),
        error: Box::new(error),
        recording_error,
    };
    let error = match result {
        Ok(mut completed) => {
            if update {
                completed
                    .coverage
                    .insert(0, JobDiagnosticSubject::from_job_identity(kind, scope));
            }
            let Err(error) = record(Ok(&completed.summary), &completed.coverage) else {
                return Ok(completed);
            };
            // A write failure cannot turn already applied updates into a failed update.
            // Reconciliation still records the failure as a failed job.
            if update {
                return Err(failed(error, None));
            }
            error
        }
        Err(error) => error,
    };
    let recording_error = record(Err(&error.to_string()), failure_subject.as_slice())
        .err()
        .map(Box::new);
    Err(failed(error, recording_error))
}

/// An update or a promoted project continues the same job, sharing its manifest and phases.
struct Reconciliation<'a> {
    paths: &'a PvPaths,
    catalog: &'a RuntimeCatalog,
    hooks: Option<&'a DaemonHooks>,
    progress: DaemonDownloadProgress,
}

#[derive(Default)]
struct UpdateReconciliation {
    gateway_failure: Option<JobDiagnosticSubject>,
    failed_php_tracks: BTreeSet<String>,
}

enum ProjectPass<'a> {
    RecordAll,
    Apply(&'a [ProjectRecord], &'a SystemDemand),
}

impl Reconciliation<'_> {
    async fn apply_projects(
        &self,
        database: &mut Database,
        pass: ProjectPass<'_>,
        skip: &BTreeSet<&str>,
    ) -> Result<ProjectReport> {
        let timer = self
            .progress
            .phase_log
            .start(ReconciliationPhase::ProjectApply, "linked_projects");
        let Self { paths, catalog, .. } = *self;
        let (projects, demand, stage) = match pass {
            ProjectPass::RecordAll => (
                &database.projects()?[..],
                &SystemDemand::default(),
                ProjectApplyStage::RecordRequirements,
            ),
            ProjectPass::Apply(projects, demand) => (
                projects,
                demand,
                ProjectApplyStage::CompleteStagedApply(self.hooks),
            ),
        };
        let mut report = ProjectReport {
            total: projects.len(),
            ..ProjectReport::default()
        };
        for project in projects {
            if skip.contains(project.id.as_str()) {
                continue;
            }
            // Applying a Project often finishes without waiting for anything. On the daemon's one
            // thread, a pass over many Projects would then leave every command unanswered.
            tokio::task::yield_now().await;
            match apply_project_env(paths, database, &project.id, catalog, demand, stage).await {
                Ok(summary) => report.successes.push((project.id.clone(), summary.message)),
                Err(error @ DaemonError::ProjectEnvFailureRecordingFailed { .. }) => {
                    timer.finish(PhaseOutcome::Failed, &ProjectReport::default().counts());
                    return Err(error);
                }
                Err(error) => report.fail(project, error),
            }
        }
        timer.finish(
            PhaseOutcome::from_succeeded(report.failures.is_empty()),
            &report.counts(),
        );
        Ok(report)
    }

    fn verify_resources(&self, report: Option<&ProjectReport>) -> Result<()> {
        let database = Database::open(self.paths)?;
        // Successful applications persisted their selected tracks. Rediscovery could reselect PHP.
        let applied = report
            .into_iter()
            .flat_map(|report| &report.successes)
            .map(|(id, _)| id)
            .collect::<BTreeSet<_>>();
        let mut demand = BTreeSet::new();
        for project in database.projects()? {
            if !applied.contains(&project.id) {
                let (tracks, _) = discover_project_demand(self.paths, &database, &project)?;
                demand.extend(tracks);
            }
        }
        verify_system_resource_installations(
            self.paths,
            &database,
            self.catalog,
            &demand,
            &self.progress,
        )
    }

    async fn apply_update(
        &self,
        scope: UpdateScope,
        gateway_listeners: &GatewayListenerHolder,
        failure_subject: &mut Option<JobDiagnosticSubject>,
    ) -> Result<JobSuccess> {
        let ManagedResourceUpdateReport {
            installed_count,
            mut update,
            failure,
        } = crate::managed_resources::update_installed_with_progress(
            scope,
            self.paths.clone(),
            self.catalog,
            self.progress.clone(),
        )
        .await?;

        let blocked_tracks = update.blocked_tracks.join("; ");
        let updated_count = update.installs.len();
        // A new CA also needs a system pass, after any available Caddy
        // replacement has been installed. Keep ordinary no-op updates cheap.
        if updated_count == 0
            && (scope != UpdateScope::System
                || !fs::path_entry_exists(&self.paths.pending_ca_reconciliation())?)
        {
            if let Some(error) = failure {
                return Err(with_blocked_tracks(error, blocked_tracks));
            }
            let summary = if scope == UpdateScope::Php {
                "Updated 0 PHP runtime artifact(s)".to_owned()
            } else if !blocked_tracks.is_empty() {
                blocked_tracks
            } else if installed_count == 0 {
                "none installed".to_owned()
            } else {
                "current".to_owned()
            };
            return Ok(JobSuccess {
                summary,
                coverage: Vec::new(),
            });
        }

        // Even a partial update can leave running processes on replaced artifacts.
        let reconciliation = self
            .reconcile_update(gateway_listeners, &mut update, failure_subject)
            .await;
        // Recovery removes restored pairs. Warn about every fallback that remains installed.
        if scope == UpdateScope::Php
            && let Some(sender) = &self.progress.sender
        {
            let progress = ForegroundJobProgress(sender.clone());
            for install in &update.installs {
                if let Some(warning) = install.revoked_latest_warning() {
                    progress.log(format!("warning: {warning}")).await;
                }
            }
        }
        if let Some(source) = failure {
            *failure_subject = None;
            let mut error = if update.installs.is_empty() {
                source
            } else {
                DaemonError::ManagedResourcePartialUpdateFailed {
                    update,
                    source: Box::new(source),
                }
            };
            if let Err(reconciliation) = reconciliation {
                error = DaemonError::PartialUpdateReconciliationFailed {
                    source: Box::new(error),
                    reconciliation: Box::new(reconciliation),
                };
            }
            return Err(with_blocked_tracks(error, blocked_tracks));
        }

        let mut completed = match reconciliation {
            Ok(completed) => completed,
            Err(error) => return Err(with_blocked_tracks(error, blocked_tracks)),
        };
        if scope == UpdateScope::Php {
            completed.summary = format!("Updated {updated_count} PHP runtime artifact(s)");
            for install in &update.installs {
                completed.summary.push_str(&format!(
                    "\n  {} {}  {}",
                    install.resource_name(),
                    install.track(),
                    install.artifact_version()
                ));
            }
        } else {
            if update.updated_php_without_blockers() {
                completed
                    .coverage
                    .push(JobDiagnosticSubject::from_job_identity("update", "php"));
            }
            completed.summary = format!(
                "updated {updated_count} artifact(s); reconciled: {}",
                completed.summary
            );
            if !blocked_tracks.is_empty() {
                completed.summary.push_str("; ");
                completed.summary.push_str(&blocked_tracks);
            }
        }
        Ok(completed)
    }

    async fn reconcile_update(
        &self,
        listeners: &GatewayListenerHolder,
        update: &mut ManagedResourceUpdate,
        failure_subject: &mut Option<JobDiagnosticSubject>,
    ) -> Result<JobSuccess> {
        let mut failed = UpdateReconciliation::default();
        let mut error = match self
            .reconcile_system(listeners, None, Some(&mut failed))
            .await
        {
            Ok(completed) => return Ok(completed),
            Err(error) => error,
        };
        *failure_subject = Some(JobDiagnosticSubject::SystemReconciliation);
        // Each retry consumes at least one install. A failed worker may have prevented
        // validation of the new Caddy, or of another worker during planning.
        while !update.installs.is_empty()
            && let Some(subject) = failed.gateway_failure.take()
        {
            *failure_subject = Some(subject);
            let mut restored = Vec::new();
            let manifest = self
                .progress
                .manifest_snapshot
                .get()
                .and_then(|result| result.as_ref().ok())
                .expect("installed updates came from this job's manifest");
            for track in std::mem::take(&mut failed.failed_php_tracks) {
                match update.rollback_php_pair(
                    self.paths,
                    &track,
                    manifest,
                    self.catalog.target_platform,
                ) {
                    Ok(true) => restored.push(track),
                    Ok(false) => {}
                    Err(recovery) => error = error.with_recovery_failure(recovery),
                }
            }
            if restored.is_empty() {
                match update.rollback_caddy(self.paths) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(recovery) => return Err(error.with_recovery_failure(recovery)),
                }
            } else {
                error = DaemonError::PhpUpdateRolledBack {
                    source: Box::new(error),
                    tracks: restored.join(", "),
                };
            }
            // Reapply Projects too: the candidate may have changed the loaded extensions.
            match self
                .reconcile_system(listeners, None, Some(&mut failed))
                .await
            {
                Ok(_) => {
                    *failure_subject = None;
                    break;
                }
                Err(recovery) => {
                    *failure_subject = Some(JobDiagnosticSubject::SystemReconciliation);
                    error = error.with_recovery_failure(recovery);
                }
            }
        }
        Err(error)
    }

    async fn reconcile_system(
        &self,
        gateway_listeners: &GatewayListenerHolder,
        shutdown: Option<&watch::Receiver<bool>>,
        update: Option<&mut UpdateReconciliation>,
    ) -> Result<JobSuccess> {
        let paths = self.paths;
        let phase_log = &self.progress.phase_log;
        // Worktree discovery links, moves, and unlinks Projects, so it runs before PV reads them.
        if let Some(context) = self.hooks {
            context.stop_obsolete().await?;
            if let Err(error) = context.delete_unlinked_logs() {
                structured_log::cleanup_failed(paths, &error.to_string());
            }
        }
        crate::worktrees::discover_worktrees(paths, self.hooks)?;
        let discovery_timer =
            phase_log.start(ReconciliationPhase::DemandDiscovery, "linked_projects");
        let discovery_result = SystemDemand::discover(paths);
        finish_demand_discovery_phase(discovery_timer, &discovery_result);
        let mut demand = discovery_result?;

        // Only the startup pass gets `shutdown`. After a restart or a reboot every site is down until
        // it starts the Gateway. The work below repeats this in full and reports what fails, except
        // for Projects whose service used up its startup time. Waiting for that service again would
        // hold up every other Project, and no download can help it.
        let mut timed_out = Vec::new();
        if shutdown.is_some() {
            timed_out = self
                .serve_installed_projects(gateway_listeners, &demand)
                .await
                .unwrap_or_default();
        }

        let install = async |demand: &SystemDemand, progress: &DaemonDownloadProgress| {
            let timer = phase_log.start(ReconciliationPhase::Resources, "desired_resources");
            let result = reconcile_system_resources(
                paths,
                self.catalog,
                &demand.tracks,
                progress.clone().suppressing_operation_phases(),
            )
            .await;
            timer.finish(PhaseOutcome::from_succeeded(result.is_ok()), &[]);
            result
        };
        let mut resources_progress = self.progress.clone();
        let mut resources_result = install(&demand, &resources_progress).await;
        // Retry the install once before applying the Projects. No Project Apply downloads, so a
        // retry after one could never recover the apply that needed the artifact. The retry is its
        // own timed phase and suppresses nested operation records, so the log stays coherent. If it
        // still fails, the later read-only check decides whether current applied demand still needs it.
        // Skip the retry when shutdown was already requested: a second blocking download would
        // hold the shutdown drain with no one left to consume its result.
        let shutdown_requested = shutdown.is_some_and(|shutdown| *shutdown.borrow());
        if resources_result.is_err() && !shutdown_requested {
            resources_progress = self.progress.retrying_manifest_snapshot();
            resources_result = install(&demand, &resources_progress).await;
        }
        if demand.discover_new_projects(paths)? {
            resources_result = install(&demand, &resources_progress).await;
        }
        let mut database = Database::open(paths)?;
        let projects = database.projects()?;
        timed_out.retain(|(id, _)| projects.iter().any(|project| project.id == *id));
        let skip = timed_out.iter().map(|(id, _)| id.as_str()).collect();
        let mut project_result = self
            .apply_projects(&mut database, ProjectPass::Apply(&projects, &demand), &skip)
            .await;
        if let Ok(report) = &mut project_result {
            report.failures.extend(timed_out);
        }
        drop(database);
        let cleanup_result = stop_undemanded_system_resource_runtimes(paths, self.catalog).await;
        if resources_result.is_err()
            || project_result
                .as_ref()
                .is_ok_and(|report| !report.failures.is_empty())
        {
            resources_result = self.verify_resources(project_result.as_ref().ok());
        }
        let mut failed_php_tracks = BTreeSet::new();
        let gateway_result = reconcile_all_gateway_runtimes(
            paths,
            gateway_listeners,
            phase_log,
            &BTreeSet::new(),
            &mut failed_php_tracks,
        )
        .await;
        // Runs once the Gateway has moved Projects off their old PHP workers, and before the cleanup
        // below, which drops the entries whose data directory was pruned.
        let removal_result = {
            // Dropping this job wouldn't stop a deletion, only release the lock that keeps an
            // install from putting files where it deletes.
            let _deleting = self.catalog.initializers.read().await;
            crate::managed_resources::remove_uninstalled_tracks(paths, gateway_result.is_ok()).await
        };
        // The Gateway now runs without removed Projects' routes, so data that waited long enough can
        // go. Cleanup keeps its failures on the cleanup list instead of failing this job.
        if gateway_result.is_ok() {
            // Git or a terminal unlink may have changed since discovery's initial barrier.
            // A stopped group, not a removed Project row, admits allocation deletion.
            if let Some(context) = self.hooks {
                context.stop_obsolete().await?;
            }
            if let Err(error) =
                crate::managed_resources::clean_up_removed_allocations(paths, self.catalog).await
            {
                structured_log::cleanup_failed(paths, &error.to_string());
            }
        }
        let (project_report, gateway) = match (
            resources_result,
            project_result,
            cleanup_result,
            gateway_result,
            removal_result,
        ) {
            (Ok(()), Ok(project_report), Ok(()), Ok(gateway), Ok(())) => (project_report, gateway),
            (resources, projects, cleanup, gateway, removal) => {
                // Project failures alone narrow successful coverage. Include them when another
                // phase fails the job, preserving the order in which the phases ran.
                let mut failures = Vec::new();
                failures.extend(resources.err());
                match projects {
                    Ok(report) => {
                        failures.extend(report.failures.into_iter().map(|(_, error)| error));
                    }
                    Err(error) => failures.push(error),
                }
                failures.extend(cleanup.err());
                // Retiring an old signing key can fail after the new Caddy is ready.
                // Rolling back a working binary cannot repair file permissions.
                if let Err(error) = &gateway
                    && !matches!(error, DaemonError::GatewayCertificateCleanup { .. })
                    && let Some(update) = update
                {
                    update.failed_php_tracks = failed_php_tracks;
                    update.gateway_failure = Some(if failures.is_empty() {
                        JobDiagnosticSubject::GatewayRuntime
                    } else {
                        JobDiagnosticSubject::SystemReconciliation
                    });
                }
                failures.extend(gateway.err());
                failures.extend(removal.err());
                return Err(combined_system_reconciliation_error(failures));
            }
        };
        let completed = project_report.complete_system(paths, gateway)?;
        fs::remove_file_if_exists(&paths.pending_ca_reconciliation())?;
        Ok(completed)
    }

    /// Serves what is installed when something else still has to be downloaded, because a download
    /// can take minutes or get no answer. The Projects that wait for it keep the site they last
    /// served, and nothing else about them changes. Returns the failures of Projects whose service
    /// didn't get ready in time.
    async fn serve_installed_projects(
        &self,
        gateway_listeners: &GatewayListenerHolder,
        demand: &SystemDemand,
    ) -> Result<Vec<(String, DaemonError)>> {
        let paths = self.paths;
        if !system_installs_are_missing(paths, self.catalog, &demand.tracks)? {
            return Ok(Vec::new());
        }
        let mut database = Database::open(paths)?;
        let projects = database.projects()?;
        let records = database.managed_resource_tracks()?;
        let mut waiting = BTreeSet::new();
        for project in &projects {
            let (tracks, selections) = discover_project_demand(paths, &database, project)?;
            let installed = tracks.iter().all(|track| {
                ManagedResourceTrackRecord::find(&records, &track.resource_name, &track.track)
                    .is_some_and(ManagedResourceTrackRecord::has_desired_artifact)
            });
            // Unresolved demand can still depend on the manifest that the install fetches. A new
            // worktree's setup hook can need any tool, such as Composer.
            if installed && selections.is_some() && !project.is_held() {
                continue;
            }
            // A waiting Project may have no site yet. A parent's wildcard would then answer for it.
            if let Some((_, parent)) = project.hostname_or_default().split_once('.')
                && projects
                    .iter()
                    .any(|project| project.hostname_or_default() == parent)
            {
                return Ok(Vec::new());
            }
            waiting.insert(project.id.as_str());
        }
        let mut report = self
            .apply_projects(
                &mut database,
                ProjectPass::Apply(&projects, demand),
                &waiting,
            )
            .await?;
        drop(database);
        let _served = reconcile_all_gateway_runtimes(
            paths,
            gateway_listeners,
            &self.progress.phase_log,
            &waiting,
            &mut BTreeSet::new(),
        )
        .await;
        report
            .failures
            .retain(|(_, error)| service_never_got_ready(error));
        Ok(report.failures)
    }

    async fn reconcile_resource(&self, resource: &ResourceTrack) -> Result<JobSuccess> {
        let (name, track) = resource.key();
        let paths = self.paths;
        let phase_log = &self.progress.phase_log;
        let mut database = Database::open(paths)?;
        let dependent_projects = database.projects_demanding_managed_resource_track(name, track)?;
        let strict_failures =
            unready_established_resource_projects(paths, &database, &dependent_projects, resource)?;
        let mut skip_projects = BTreeSet::new();
        for (project, error) in &strict_failures {
            // Keep the original cause when the recheck finds an already failed Project.
            if database
                .project_env_observed_state(&project.id)?
                .is_none_or(|observed| observed.status != ProjectEnvObservedStatus::Failed)
            {
                record_project_env_failure(&mut database, &project.id, &error.to_string())?;
            }
            skip_projects.insert(project.id.as_str());
        }

        self.apply_projects(&mut database, ProjectPass::RecordAll, &skip_projects)
            .await?;

        let subject = format!("{name}:{track}");
        let resources_timer = phase_log.start(ReconciliationPhase::Resources, &subject);
        let resources_result = reconcile_persisted_resource_track(
            paths,
            &mut database,
            resource,
            self.catalog,
            &dependent_projects,
            self.progress.clone().suppressing_operation_phases(),
        )
        .await;
        resources_timer.finish(
            match resources_result {
                Ok((false, _)) => PhaseOutcome::Skipped,
                Ok((true, _)) => PhaseOutcome::Succeeded,
                Err(_) => PhaseOutcome::Failed,
            },
            &[("resource_count", 1)],
        );
        let (_, resource_failures) = resources_result?;
        for (project_id, error) in &resource_failures {
            record_project_env_failure(&mut database, project_id, &error.to_string())?;
            skip_projects.insert(project_id.as_str());
        }

        // The staged apply covers established dependents only: Projects that never
        // demanded this track have no persisted state for it, and recording their
        // requirements above must not pull them into this scope's apply.
        let mut project_report = self
            .apply_projects(
                &mut database,
                ProjectPass::Apply(&dependent_projects, &SystemDemand::default()),
                &skip_projects,
            )
            .await?;
        for (project, error) in strict_failures {
            project_report.fail(project, error);
        }
        let message = format!("Managed Resource {name} track {track} reconciled");
        let summary = match project_report.summary() {
            Some(projects) => format!("{message}; {projects}"),
            None => message,
        };
        let mut coverage = vec![JobDiagnosticSubject::Resource(resource.clone())];
        coverage.extend(project_report.into_project_coverage());

        Ok(JobSuccess { summary, coverage })
    }

    async fn reconcile_project(
        &self,
        gateway_listeners: &GatewayListenerHolder,
        id: &str,
        background: bool,
        failure_subject: &mut Option<JobDiagnosticSubject>,
    ) -> Result<JobSuccess> {
        let paths = self.paths;
        let phase_log = &self.progress.phase_log;
        if background && !project_exists(paths, id)? {
            phase_log.skipped(ReconciliationPhase::ProjectApply, id, &[]);
            return Ok(JobSuccess {
                summary: "Project was removed before background reconciliation; skipped".to_owned(),
                coverage: Vec::new(),
            });
        }
        let project = match self.apply_project_env(id).await {
            Ok(summary) => summary.message,
            Err(project_error) => {
                return match reconcile_gateway_runtimes(paths, gateway_listeners, phase_log).await {
                    Ok(_summary) => Err(project_error),
                    Err(gateway_error) => Err(combined_system_reconciliation_error(vec![
                        project_error,
                        gateway_error,
                    ])),
                };
            }
        };
        let gateway_outcome =
            reconcile_project_gateway_runtimes(paths, gateway_listeners, id, phase_log).await?;
        let mut coverage = vec![JobDiagnosticSubject::Project(id.to_owned())];
        let summary = match gateway_outcome {
            ProjectGatewayOutcome::Evaluated(gateway) => {
                coverage.push(JobDiagnosticSubject::GatewayRuntime);
                if gateway == CADDY_NOT_INSTALLED {
                    project.to_owned()
                } else {
                    format!("{project}; {gateway}")
                }
            }
            ProjectGatewayOutcome::Unchanged(reason) => format!("{project}; {reason}"),
            ProjectGatewayOutcome::PromoteSystem => {
                *failure_subject = Some(JobDiagnosticSubject::SystemReconciliation);
                return self.reconcile_system(gateway_listeners, None, None).await;
            }
        };
        Ok(JobSuccess { summary, coverage })
    }

    async fn apply_project_env(&self, project_id: &str) -> Result<ProjectEnvReconciliationSummary> {
        let paths = self.paths;
        let phase_log = &self.progress.phase_log;
        let apply = async |stage| {
            let timer = phase_log.start(ReconciliationPhase::ProjectApply, project_id);
            let result = async {
                apply_project_env(
                    paths,
                    &mut Database::open(paths)?,
                    project_id,
                    self.catalog,
                    &SystemDemand::default(),
                    stage,
                )
                .await
            }
            .await;
            timer.finish(
                PhaseOutcome::from_succeeded(result.is_ok()),
                &[("project_count", 1)],
            );
            result
        };
        let recorded = apply(ProjectApplyStage::RecordRequirements).await?;
        let timer = phase_log.start(ReconciliationPhase::Resources, "desired_resources");
        let progress = self.progress.clone().suppressing_operation_phases();
        let installed = install_missing_resource_tracks(
            paths,
            self.catalog,
            &recorded.recorded_tracks,
            progress.clone(),
        )
        .await?;

        // The system repair can fail on an unrelated track. Still apply this Project
        // and keep its error primary if both fail.
        let mut repair = Ok(());
        let outcome = if recorded.requested_php_extensions
            && missing_gateway_runtime_resource(paths)?
        {
            repair =
                reconcile_system_resources(paths, self.catalog, &BTreeSet::new(), progress).await;
            PhaseOutcome::from_succeeded(repair.is_ok())
        } else if installed {
            PhaseOutcome::Succeeded
        } else {
            PhaseOutcome::Skipped
        };
        timer.finish(outcome, &[]);

        let applied = apply(ProjectApplyStage::CompleteStagedApply(self.hooks)).await;
        match (applied, repair) {
            (result, Ok(())) => result,
            (Ok(_), Err(error)) => Err(error),
            (Err(source), Err(repair)) => Err(DaemonError::ProjectApplyAfterResourceRepairFailed {
                source: Box::new(source),
                repair: Box::new(repair),
            }),
        }
    }
}

fn finish_demand_discovery_phase(
    timer: structured_log::PhaseTimer<'_>,
    result: &Result<SystemDemand>,
) {
    let (outcome, project_count, fallback_count) = match result {
        Ok(report) if report.fallback_count > 0 => (
            PhaseOutcome::Fallback,
            report.projects.len(),
            report.fallback_count,
        ),
        Ok(report) => (PhaseOutcome::Succeeded, report.projects.len(), 0),
        Err(_) => (PhaseOutcome::Failed, 0, 0),
    };
    timer.finish(
        outcome,
        &[
            ("project_count", usize_as_u64(project_count)),
            ("fallback_count", usize_as_u64(fallback_count)),
        ],
    );
}

/// Whether a Project failed because one of its services used up its startup time.
fn service_never_got_ready(error: &DaemonError) -> bool {
    match error {
        DaemonError::ReadinessTimedOut { .. } => true,
        DaemonError::ProjectReconciliation { source, .. }
        | DaemonError::PostgresRuntimeStartFailed { source, .. } => service_never_got_ready(source),
        DaemonError::ManagedResourceProjectFailures { failures } => failures
            .iter()
            .any(|(_, error)| service_never_got_ready(error)),
        _ => false,
    }
}

fn missing_gateway_runtime_resource(paths: &PvPaths) -> Result<bool> {
    let database = Database::open(paths)?;
    Ok(database
        .managed_resource_tracks()?
        .into_iter()
        .any(|record| {
            gateway_runtime_resource(&record.resource_name)
                && record.desired_state == ManagedResourceDesiredState::Installed
                && record.current_artifact_path.is_none()
        }))
}

#[derive(Debug, Default)]
struct ProjectReport {
    total: usize,
    successes: Vec<(String, &'static str)>,
    failures: Vec<(String, DaemonError)>,
}

impl ProjectReport {
    fn counts(&self) -> [(&'static str, u64); 3] {
        [
            ("project_count", usize_as_u64(self.total)),
            ("succeeded_count", usize_as_u64(self.successes.len())),
            ("failed_count", usize_as_u64(self.failures.len())),
        ]
    }

    fn fail(&mut self, project: &ProjectRecord, error: DaemonError) {
        let error = DaemonError::ProjectReconciliation {
            project_label: project
                .primary_hostname
                .as_ref()
                .unwrap_or(&project.slug)
                .clone(),
            source: Box::new(error),
        };
        self.failures.push((project.id.clone(), error));
    }

    fn into_project_coverage(self) -> impl Iterator<Item = JobDiagnosticSubject> {
        self.successes
            .into_iter()
            .map(|(id, _)| JobDiagnosticSubject::Project(id))
    }

    fn summary(&self) -> Option<String> {
        if self.total == 0 {
            return None;
        }
        let count = self.successes.len();
        if !self.failures.is_empty() {
            let failures = self
                .failures
                .iter()
                .map(|(_, error)| error.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            return Some(format!(
                "Project env reconciled for {count} of {} Projects; failures: {failures}",
                self.total
            ));
        }
        Some(match self.successes.as_slice() {
            [(_, summary)] => (*summary).to_owned(),
            _ => format!("Project env reconciled for {count} Projects"),
        })
    }

    fn complete_system(self, paths: &PvPaths, gateway: JobSuccess) -> Result<JobSuccess> {
        let summary = match self.summary() {
            None => gateway.summary,
            Some(projects) if gateway.summary == CADDY_NOT_INSTALLED => projects,
            Some(projects) => format!("{projects}; {}", gateway.summary),
        };
        let database = Database::open(paths)?;
        let mut resources = BTreeSet::new();
        for (id, _) in &self.successes {
            resources.extend(database.project_managed_resources(id)?);
        }
        let mut coverage = vec![JobDiagnosticSubject::SystemReconciliation];
        coverage.extend(gateway.coverage);
        coverage.extend(self.into_project_coverage());
        coverage.extend(resources.into_iter().map(JobDiagnosticSubject::Resource));
        Ok(JobSuccess { summary, coverage })
    }
}

fn with_blocked_tracks(error: DaemonError, blocked_tracks: String) -> DaemonError {
    if blocked_tracks.is_empty() {
        error
    } else {
        DaemonError::ManagedResourceUpdateWithBlockedTracks {
            source: Box::new(error),
            blocked_tracks,
        }
    }
}

fn combined_system_reconciliation_error(mut failures: Vec<DaemonError>) -> DaemonError {
    if failures.len() == 1 {
        failures.remove(0)
    } else {
        DaemonError::SystemReconciliationFailures { failures }
    }
}

fn reconciliation_started_message(scope: &ReconciliationScope) -> &'static str {
    let effective_scope = scope.effective();
    match effective_scope {
        ReconciliationScope::Project(_) => "Project env reconciliation started",
        ReconciliationScope::System => "System reconciliation started",
        ReconciliationScope::Resource(resource)
            if gateway_runtime_resource(&resource.get().resource_name) =>
        {
            "Gateway runtime reconciliation started"
        }
        ReconciliationScope::Resource(_) => "Managed Resource runtime reconciliation started",
    }
}

fn gateway_runtime_resource(resource_name: &str) -> bool {
    matches!(resource_name, "caddy" | "php" | "frankenphp")
}

pub(crate) fn record_background_reconciliation_error(
    paths: &PvPaths,
    scope: &str,
    error: &DaemonError,
) -> Result<()> {
    let error_message = error.to_string();
    let mut database = Database::open(paths)?;
    let already_recorded = database
        .unresolved_job_failures()?
        .into_iter()
        .any(|failure| {
            failure.job.kind == "reconcile"
                && failure.job.scope == scope
                && failure.job.error.as_deref() == Some(error_message.as_str())
        });

    if already_recorded {
        return Ok(());
    }

    let job = database.start_job("reconcile", scope)?;
    structured_log::job_started(paths, &job.id, "reconcile", scope);
    database.fail_job(&job.id, &error_message)?;
    structured_log::job_failed(paths, &job.id, "reconcile", scope, &error_message);

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use pv_fs::set_mode;
    use std::assert_matches;
    use std::collections::{BTreeMap, BTreeSet};
    use std::future::poll_fn;
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use anyhow::Context;
    use camino::{Utf8Path, Utf8PathBuf};
    use camino_tempfile::tempdir;
    use config::ConfigError;
    use futures_util::StreamExt;
    use insta::{Settings, assert_debug_snapshot, assert_snapshot};
    use platform::clock::{self, real};
    use protocol::DaemonTransport;
    use pv_fake::{Persona, write_fixture};
    use resources::testing::{
        FixtureArtifact, ObservedClient, Request, ScriptedClient,
        manifest_with_resources as manifest, single_track, write_php_extensions,
    };
    use resources::{ManagedResourceCommandError, ResourcesError};
    use rusqlite::{Connection, Error as SqliteError};
    use serde_json::json;
    use state::testing::{
        env_context, project_input, rendered_project, resource_only_input, test_database, test_home,
    };
    use state::{
        Database, JobDiagnosticSubject, JobRecord, JobStatus, JobsLock,
        ManagedResourceDesiredState, ProjectEnvObservedStatus, ProjectEnvWarning, ProjectMode,
        ProjectPhpRuntimeInput, ProjectReconciliationStateInput, ProjectRecord, PvPaths,
        ResourceTrack, RuntimeObservedStatus, RuntimeSubject, StateError, UpdateLock,
        php_runtime_input,
    };
    use tokio::io::{AsyncRead, AsyncReadExt, DuplexStream, duplex};
    use tokio::net::UnixStream;
    use tokio::sync::{
        mpsc::{Sender, channel},
        oneshot, watch,
    };
    use tokio::task::JoinHandle;

    use crate::artifact_fixture::{TestArtifact, seed_mailpit_ports, seed_release, write_stub};
    use crate::gateway::{ProjectGatewayOutcome, reconcile_project_gateway_runtimes};
    use crate::managed_resources::tests::offline_catalog;
    use crate::managed_resources::{MailpitRuntimeAdapter, OFFLINE_MANIFEST_URL};
    use crate::test_host::{
        RuntimeGuard, assert_phase_time_within_execution, daemon_log_events,
        install_postgres_fakes, link_named_project, read_dotenv, reconcile_installed_gateway,
        reconciliation_phase_events, runtime_pid, test_gateway_listeners, write_project_config,
    };

    use super::{
        DaemonDownloadProgress, FOREGROUND_JOB_HEARTBEAT_INTERVAL, FOREGROUND_JOB_PROGRESS_BUFFER,
        FOREGROUND_JOB_STREAM_WRITE_TIMEOUT, ForegroundJobEvent, JobDownloadProgress, JobError,
        JobSuccess, ProjectPass, Reconciliation, RuntimeCatalog, ScheduledReconciliation,
        apply_project_env, complete_queued_background_reconciliation_job,
        enqueue_background_reconciliation_job, enqueue_foreground_reconciliation_job,
        record_background_reconciliation_error, run_job, stop_undemanded_system_resource_runtimes,
        stream_progress, unready_established_resource_projects, wait_for_background_turn,
        wait_for_foreground_turn, write_job_result,
    };
    use crate::project_env::{
        ProjectApplyStage, ProjectEnvReconciliationSummary, SystemDemand, discover_project_demand,
    };
    use crate::reconciliation::tests::queued;
    use crate::reconciliation::{
        EnqueueResult, QueueRequest, QueuedReconciliation, ReconciliationQueue,
        ReconciliationScope, UpdateScope,
    };
    use crate::structured_log::{ReconciliationPhase, ReconciliationPhaseLog};
    use crate::{DaemonError, GatewayListenerHolder, supervisor};

    const CADDY_TEST_TRACK: &str = "2";
    const CADDY_TEST_ARTIFACT_VERSION: &str = "2.11.4-pv1";
    const PHP_TEST_TRACK: &str = "8.5";
    const PHP_TEST_ARTIFACT_VERSION: &str = "8.5.0-pv1";
    const COMPOSER_TEST_TRACK: &str = "2";
    const COMPOSER_TEST_ARTIFACT_VERSION: &str = "2.8.0-pv1";
    const MAILPIT_TEST_TRACK: &str = "1.0";
    const MAILPIT_TEST_ARTIFACT_VERSION: &str = "1.0.0-pv1";

    #[tokio::test]
    async fn project_and_gateway_recovery_failures_are_both_reported() -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let (tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
        seed_installed_caddy(&paths)?;
        let project_path = tempdir.path().join("project");
        let config_path = project_path.join("pv.yml");
        write_fixture(&config_path, "php: [\n")?;
        let project = Database::open(&paths)?
            .link_project(project_input(&project_path, "project.test", Some("8.4")))?
            .project;
        // A valid peer needs the missing FrankenPHP worker during Gateway recovery.
        link_background_test_project(&paths, &tempdir.path().join("peer"), "peer.test")?;
        let (_, result) = background_job(
            &paths,
            &gateway_listeners,
            ReconciliationScope::project(project.id)?,
            &RuntimeCatalog::production()?,
        )
        .await?;
        let Err(DaemonError::SystemReconciliationFailures { failures }) = result else {
            anyhow::bail!("expected Project and Gateway failures, got {result:?}");
        };
        assert_matches!(
            failures.as_slice(),
            [
                DaemonError::Config(ConfigError::Parse { .. }),
                DaemonError::UnexpectedProtocolResponse { reason },
            ] if reason == "FrankenPHP is not installed for PHP track `8.4`"
        );
        caddy_guard.cleanup().await
    }

    fn resource_only_target(paths: &PvPaths, root: &Utf8Path) -> anyhow::Result<ProjectRecord> {
        let path = root.join("target");
        write_fixture(&path.join("pv.yml"), "serve: false\n")?;
        seed_installed_caddy(paths)?;
        Ok(Database::open(paths)?
            .link_project(resource_only_input(&path, None))?
            .project)
    }

    #[tokio::test]
    async fn stale_target_route_promotes_resource_only_job_to_system_reconciliation()
    -> anyhow::Result<()> {
        let listeners = test_gateway_listeners()?;
        let (directory, paths, mut runtimes) = RuntimeGuard::home()?;
        let target = resource_only_target(&paths, directory.path())?;
        write_fixture(
            &paths
                .gateway_projects_config_dir()
                .join(format!("{}.Caddyfile", target.id)),
            "# stale active target route\n",
        )?;
        let peer = link_named_project(&paths, directory.path(), "uncertain", "serve: false\n")?;
        let result =
            reconcile_linked_project(&paths, &listeners, &target.id, "stale-route").await?;
        assert!(paths.gateway_runtime_metadata().exists());
        assert_eq!(
            Database::open(&paths)?.require_project(&peer.id)?.mode,
            ProjectMode::ResourceOnly
        );
        assert_eq!(
            result.coverage,
            [
                JobDiagnosticSubject::SystemReconciliation,
                JobDiagnosticSubject::GatewayRuntime,
                JobDiagnosticSubject::Project(target.id),
                JobDiagnosticSubject::Project(peer.id),
            ]
        );
        runtimes.cleanup().await
    }

    #[tokio::test]
    async fn resource_only_job_skips_peers_but_checks_the_live_gateway() -> anyhow::Result<()> {
        let listeners = test_gateway_listeners()?;
        let (directory, paths, mut runtimes) = RuntimeGuard::home()?;
        let target = resource_only_target(&paths, directory.path())?;
        reconcile_installed_gateway(&paths, &listeners).await?;
        // The peer's persisted serving mode disagrees with its configuration.
        let peer = link_named_project(&paths, directory.path(), "uncertain", "serve: false\n")?;
        let mut database = Database::open(&paths)?;
        let record_failure = |database: &mut Database| {
            database.record_runtime_observed_snapshot(
                RuntimeSubject::Gateway,
                RuntimeObservedStatus::Failed,
                Some("previous gateway failure"),
            )
        };
        record_failure(&mut database)?;
        let job = "targeted-skip-gateway";
        let result = reconcile_linked_project(&paths, &listeners, &target.id, job).await?;
        assert!(paths.gateway_runtime_metadata().exists());
        assert_eq!(
            database.require_project(&peer.id)?.mode,
            ProjectMode::Served
        );
        assert_eq!(
            result.coverage,
            [JobDiagnosticSubject::Project(target.id.clone())]
        );
        let events = reconciliation_phase_events(&paths, job)?;
        for phase in ["workers", "gateway"] {
            let event = events.iter().find(|event| event["phase"] == phase).unwrap();
            assert_eq!(event["outcome"], "skipped");
            assert_eq!(event["elapsed_ms"], 0);
            assert_eq!(event["subject"], "target_project");
        }
        let [refreshed]: [_; 1] = database.runtime_observed_states()?.try_into().unwrap();
        assert_eq!(refreshed.subject, RuntimeSubject::Gateway);
        assert_eq!(refreshed.status, RuntimeObservedStatus::Running);
        assert_eq!(
            refreshed.message.as_deref(),
            Some("Gateway runtime reconciled")
        );

        // First the live Gateway no longer presents a trusted certificate, then its
        // monitor and metadata disappear. Neither case may clear the saved failure.
        pv_fake::seed_local_ca(&paths)?;
        record_failure(&mut database)?;
        let failed = database.runtime_observed_states()?;
        assert_eq!(failed[0].status, RuntimeObservedStatus::Failed);

        let log = ReconciliationPhaseLog::new(
            &paths,
            "failed-probe",
            "reconcile",
            &format!("project:{}", target.id),
        );
        let metadata = paths.gateway_runtime_metadata();
        for stopped in [false, true] {
            if stopped {
                assert!(supervisor::stop_subject(&paths, &metadata).await?);
                state::fs::remove_file_if_exists(&metadata)?;
            }
            assert_eq!(
                supervisor::subject_runtime_is_live(&paths, &metadata)?,
                !stopped
            );
            assert_matches!(
                reconcile_project_gateway_runtimes(&paths, &listeners, &target.id, &log).await?,
                ProjectGatewayOutcome::PromoteSystem
            );
            assert_eq!(database.runtime_observed_states()?, failed);
        }
        runtimes.cleanup().await
    }

    #[tokio::test]
    async fn targeted_resource_scope_records_exact_partial_and_success_coverage()
    -> anyhow::Result<()> {
        let (tempdir, paths, mut database) = test_database()?;
        let projects = mailpit_projects(tempdir.path(), &mut database)?;
        let [_, beta, _] = &projects;
        let mut settings = Settings::clone_current();
        settings.add_filter(&regex::escape(tempdir.path().as_str()), "<tempdir>");
        for project in &projects {
            settings.add_filter(&project.id, format!("<{}>", project.slug));
        }
        ready_mailpit(&mut database)?;
        record_installed_php(&paths, &mut database)?;
        database.replace_project_php_runtime(
            &beta.id,
            &ProjectPhpRuntimeInput {
                track: PHP_TEST_TRACK.to_owned(),
                requested_extensions: vec!["unsupported_fixture".to_owned()],
                loaded_extensions: Vec::new(),
                ignored_extensions: vec!["unsupported_fixture".to_owned()],
            },
        )?;
        let persisted_php_runtime = database.require_project(&beta.id)?.php_runtime;
        database.record_project_env_observed_snapshot(
            &beta.id,
            ProjectEnvObservedStatus::Warning,
            Some("Project runtime has warnings"),
            &[
                ProjectEnvWarning {
                    kind: "ignored_php_extension".to_owned(),
                    message: "ignored unsupported PHP extension `unsupported_fixture`".to_owned(),
                },
                ProjectEnvWarning {
                    kind: "duplicate_key".to_owned(),
                    message: "a previously duplicated env key".to_owned(),
                },
            ],
        )?;
        write_fixture(&beta.config_path, &MAILPIT_CONFIG.replace("1.0", "1.1"))?;
        let catalog = RuntimeCatalog::without_adapters()?;

        let capture = |job: JobSuccess| -> anyhow::Result<_> {
            let mut lines = vec![job.summary, format!("Coverage: {:?}", job.coverage)];
            for project in &projects {
                let resources = database.project_managed_resources(&project.id)?;
                let dotenv = state::fs::path_entry_exists(&project.path.join(".env"))?
                    .then(|| read_dotenv(project))
                    .transpose()?;
                lines.push(format!("{}: {resources:?}, env={dotenv:?}", project.slug));
                if let Some(state) = database.project_env_observed_state(&project.id)? {
                    lines.push(format!("  {:?}: {:?}", state.status, state.message));
                    for warning in state.warnings {
                        lines.push(format!("  {}: {}", warning.kind, warning.message));
                    }
                }
            }
            Ok(lines.join("\n"))
        };
        let partial_snapshot =
            capture(reconcile_mailpit(&paths, &catalog, "targeted-resource-partial").await?)?;

        write_fixture(
            &beta.config_path,
            &format!(
                "php:\n  version: \"8.5\"\n  extensions: [unsupported_fixture]\n{MAILPIT_CONFIG}"
            ),
        )?;
        write_fixture(&beta.path.join(".env"), "EXISTING=beta\n")?;
        let success_snapshot =
            capture(reconcile_mailpit(&paths, &catalog, "targeted-resource-success").await?)?;
        assert_eq!(
            database.require_project(&beta.id)?.php_runtime,
            persisted_php_runtime
        );

        settings.bind(|| {
            assert_snapshot!("targeted_resource_scope_partial_failure", partial_snapshot);
            assert_snapshot!("targeted_resource_scope_success", success_snapshot);
        });

        Ok(())
    }

    #[tokio::test]
    async fn targeted_resource_track_failure_records_dependent_project_failures()
    -> anyhow::Result<()> {
        for reject_observation in [false, true] {
            let (tempdir, paths, mut runtime_guard) = RuntimeGuard::home()?;
            seed_installed_mailpit(&paths)?;
            pv_fake::install(
                &paths.resources().join("mailpit/1.0/current/bin/mailpit"),
                Persona::LongRunning,
            )?;
            let mut database = Database::open(&paths)?;
            seed_mailpit_ports(&mut database, MAILPIT_TEST_TRACK)?;
            let projects = mailpit_projects(tempdir.path(), &mut database)?;
            for project in &projects {
                write_fixture(&project.path.join(".env"), PREVIOUS_ENV)?;
                database.record_project_env_observed_snapshot(
                    &project.id,
                    ProjectEnvObservedStatus::Rendered,
                    Some("last valid env"),
                    &[],
                )?;
            }
            let unrelated = &projects[2];
            let unrelated_before = database.project_env_observed_state(&unrelated.id)?;
            if reject_observation {
                Connection::open(paths.db().as_std_path())?.execute_batch(
                    "CREATE TRIGGER reject_project_failure BEFORE INSERT ON observed_states
                     WHEN NEW.subject_kind = 'project_env'
                     BEGIN SELECT RAISE(FAIL, 'fixture rejected Project failure observation'); END;"
                )?;
            }
            let catalog = RuntimeCatalog::without_adapters()?.with_adapter(MailpitRuntimeAdapter);
            clock::install_fake_for_test().advance_when_waiting_in_background(
                &crate::managed_resources::RESOURCE_STARTUP_TIMEOUT,
            );

            let Err(error) = reconcile_mailpit(&paths, &catalog, "fatal-track").await else {
                anyhow::bail!("expected Mailpit readiness failure");
            };
            if reject_observation {
                let DaemonError::ProjectEnvFailureRecordingFailed {
                    project_id,
                    reconciliation,
                    recording,
                } = error
                else {
                    anyhow::bail!("expected failure recording error, got {error:?}");
                };
                assert!(projects[..2].iter().any(|project| project.id == project_id));
                assert_matches!(*reconciliation, DaemonError::ReadinessTimedOut { .. });
                assert_matches!(
                    *recording,
                    DaemonError::State(StateError::Sqlite(SqliteError::SqliteFailure(_, Some(message))))
                        if message == "fixture rejected Project failure observation"
                );
            } else {
                assert_matches!(error, DaemonError::ReadinessTimedOut { .. });
                for project in &projects[..2] {
                    let observed = database.project_env_observed_state(&project.id)?.unwrap();
                    assert_eq!(observed.status, ProjectEnvObservedStatus::Failed);
                    assert_eq!(observed.message, Some(error.to_string()));
                }
            }
            for project in &projects {
                assert_eq!(read_dotenv(project)?, PREVIOUS_ENV);
            }
            assert_eq!(
                database.project_env_observed_state(&unrelated.id)?,
                unrelated_before
            );
            assert_eq!(
                RuntimeSubject::resource("mailpit", MAILPIT_TEST_TRACK)
                    .status_in(&database.runtime_observed_states()?),
                Some(RuntimeObservedStatus::Failed)
            );
            for project in &projects[..2] {
                database.replace_project_managed_resources(&project.id, &[])?;
            }
            drop(database);
            stop_undemanded_system_resource_runtimes(&paths, &catalog).await?;
            assert!(!state::fs::path_entry_exists(
                &paths.resource_runtime_metadata("mailpit", MAILPIT_TEST_TRACK)
            )?);
            runtime_guard.cleanup().await?;
        }
        Ok(())
    }

    /// Startup applies this Project before the download and the full pass follows it. The service
    /// must not hold up the job for its whole startup limit twice.
    #[tokio::test]
    async fn startup_waits_once_for_a_service_that_never_gets_ready() -> anyhow::Result<()> {
        let listeners = test_gateway_listeners()?;
        let catalog = offline_catalog()?;
        for (resource, track, ports) in [
            ("mailpit", MAILPIT_TEST_TRACK, &["smtp", "dashboard"][..]),
            // PostgreSQL's failure also names its config and its log.
            ("postgres", "18", &["postgres"]),
        ] {
            let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
            seed_active_release(&paths, resource, track, "1.0.0-pv1", |release| {
                if resource == "postgres" {
                    install_postgres_fakes(release, Persona::LongRunning)?;
                } else {
                    pv_fake::install(&release.join("bin").join(resource), Persona::LongRunning)?;
                }
                Ok(())
            })?;
            for port in ports {
                pv_fake::seed_resource_port(&mut Database::open(&paths)?, resource, track, port)?;
            }
            let config = format!("serve: false\n{resource}:\n  version: \"{track}\"\n");
            let project = link_named_project(&paths, tempdir.path(), "project", &config)?;
            // Something is missing, and it can't be downloaded.
            record_composer_demand(&paths)?;
            let job = reconciliation(&paths, &catalog, "startup", "system");
            let (_shutdown, receiver) = watch::channel(false);
            let clock = clock::install_fake_for_test();

            // Time moves once, so a second wait for the service would never end.
            let (result, advanced) = real::timeout(Duration::from_secs(20), async {
                tokio::join!(
                    job.reconcile_system(&listeners, Some(&receiver), None),
                    clock.advance_when_waiting(&crate::managed_resources::RESOURCE_STARTUP_TIMEOUT),
                )
            })
            .await
            .with_context(|| format!("startup waited for {resource} again"))?;
            advanced?;

            let Err(DaemonError::SystemReconciliationFailures { failures }) = result else {
                anyhow::bail!("expected the download and the Project to fail");
            };
            assert_matches!(
                failures.as_slice(),
                [_, DaemonError::ProjectReconciliation { .. }, ..]
            );
            assert_eq!(
                Database::open(&paths)?
                    .project_env_observed_state(&project.id)?
                    .map(|observed| observed.status),
                Some(ProjectEnvObservedStatus::Failed)
            );
            runtimes.cleanup().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn targeted_resource_job_fails_when_project_lookup_failure_cannot_be_recorded()
    -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let (tempdir, paths, mut database) = test_database()?;
        let [acme, beta, unrelated] = mailpit_projects(tempdir.path(), &mut database)?;
        ready_mailpit(&mut database)?;
        let catalog = RuntimeCatalog::without_adapters()?;
        let scope = ReconciliationScope::resource("mailpit", MAILPIT_TEST_TRACK)?;
        let run = || background_job(&paths, &gateway_listeners, scope.clone(), &catalog);
        let (_, result) = run().await?;
        result?;
        let beta_before = database.project_env_observed_state(&beta.id)?.unwrap();
        assert_eq!(beta_before.status, ProjectEnvObservedStatus::Rendered);
        let beta_env = read_dotenv(&beta)?;
        write_fixture(&acme.path.join(".env"), PREVIOUS_ENV)?;
        let connection = Connection::open(paths.db().as_std_path())?;
        connection.execute_batch(&format!(
            "CREATE TRIGGER corrupt_later_project BEFORE INSERT ON observed_states
             WHEN NEW.subject_kind = 'project_env' AND NEW.subject_id = '{}' AND NEW.status = 'rendered'
             BEGIN UPDATE projects SET path = X'00' WHERE id = '{}'; END;
             CREATE TRIGGER reject_later_project_failure BEFORE INSERT ON observed_states
             WHEN NEW.subject_kind = 'project_env' AND NEW.subject_id = '{}' AND NEW.status = 'failed'
             BEGIN SELECT RAISE(FAIL, 'fixture rejected Project lookup failure observation'); END;",
            acme.id, beta.id, beta.id,
        ))?;
        let (job, result) = run().await?;
        let Err(DaemonError::ProjectEnvFailureRecordingFailed {
            project_id,
            reconciliation,
            recording,
        }) = result
        else {
            anyhow::bail!("expected failure recording error, got {result:?}");
        };
        assert_eq!(project_id, beta.id);
        assert_matches!(
            *reconciliation,
            DaemonError::State(StateError::Sqlite(SqliteError::InvalidColumnType(1, column, _)))
                if column == "path"
        );
        assert_matches!(
            *recording,
            DaemonError::State(StateError::Sqlite(error))
                if error.to_string() == "fixture rejected Project lookup failure observation"
        );
        let covered: i64 = connection.query_row(
            "SELECT COUNT(*) FROM job_diagnostic_outcomes WHERE job_id = ?1 AND outcome = 'success'",
            [&job.id], |row| row.get(0)
        )?;
        assert_eq!(covered, 0);
        assert_eq!(
            database.project_env_observed_state(&beta.id)?,
            Some(beta_before)
        );
        assert_eq!(read_dotenv(&beta)?, beta_env);
        assert_eq!(read_dotenv(&acme)?, REFRESHED_ENV);
        assert_eq!(database.project_env_observed_state(&unrelated.id)?, None);
        Ok(())
    }

    #[tokio::test]
    async fn targeted_resource_scope_requires_applied_php() -> anyhow::Result<()> {
        let mut outcomes = Vec::new();
        let resource_only = ProjectMode::ResourceOnly;
        let served = ProjectMode::Served;
        for (mode, php_config, installed, ready) in [
            (resource_only, "php: \"8.5\"\n", false, true),
            (resource_only, "php: latest\n", false, true),
            (resource_only, "php: \"8.4\"\n", false, false),
            (
                resource_only,
                "php:\n  version: \"8.5\"\n  extensions: [redis]\n",
                false,
                false,
            ),
            (resource_only, "", false, false),
            (served, "php: \"8.5\"\n", false, false),
            (served, "php: \"8.5\"\n", true, true),
        ] {
            let (tempdir, paths) = test_home()?;
            let project_path = tempdir.path().join("project");
            let config_path = project_path.join("pv.yml");
            let track = Some(PHP_TEST_TRACK);
            let (serving, input) = if mode == resource_only {
                ("serve: false\n", resource_only_input(&project_path, track))
            } else {
                ("", project_input(&project_path, "project.test", track))
            };
            write_fixture(
                &config_path,
                &format!("{serving}{php_config}{MAILPIT_CONFIG}"),
            )?;
            let mut database = Database::open(&paths)?;
            let project = database.link_project(input)?.project;
            database.replace_project_managed_resources(
                &project.id,
                &[ResourceTrack::new("mailpit", "1.0")],
            )?;

            if mode == served {
                database.replace_project_php_runtime(
                    &project.id,
                    &php_runtime_input(PHP_TEST_TRACK, &[]),
                )?;
                if installed {
                    record_installed_php(&paths, &mut database)?;
                }
            } else {
                database.record_project_env_observed_snapshot(
                    &project.id,
                    ProjectEnvObservedStatus::Failed,
                    Some("previous PHP application failed"),
                    &[],
                )?;
            }
            ready_mailpit(&mut database)?;
            let previous_env = "USER_VALUE=kept\n";
            write_fixture(&project.path.join(".env"), previous_env)?;
            let outcome = assert_mailpit_refresh(
                &paths,
                &database,
                &project,
                ready,
                if ready { REFRESHED_ENV } else { previous_env },
                &format!("{mode:?} {php_config:?} installed={installed}"),
            )
            .await?;
            outcomes.push(outcome);
            if mode == resource_only {
                assert_eq!(
                    database.require_project(&project.id)?.php_runtime,
                    project.php_runtime
                );
            }
        }

        assert_snapshot!(outcomes.join("\n"));
        Ok(())
    }

    #[tokio::test]
    async fn targeted_resource_scope_refuses_unready_sibling_dependencies() -> anyhow::Result<()> {
        let mut outcomes = Vec::new();
        for with_mappings in [true, false] {
            let (tempdir, paths) = test_home()?;
            let config = if with_mappings {
                format!(
                    "{MAILPIT_CONFIG}mysql:\n  version: \"8.0\"\n  allocations:\n    app: {{}}\n"
                )
            } else {
                "mailpit:\n  version: \"1.0\"\nmysql:\n  version: \"8.0\"\n".to_owned()
            };
            let project = link_named_project(&paths, tempdir.path(), "project", &config)?;
            let mut database = Database::open(&paths)?;
            database.replace_project_managed_resources(
                &project.id,
                &[
                    ResourceTrack::new("mailpit", "1.0"),
                    ResourceTrack::new("mysql", "8.0"),
                ],
            )?;
            ready_mailpit(&mut database)?;
            // Inactive allocations never block a refresh, alone or alongside an active one.
            let mut allocate = |name| -> anyhow::Result<()> {
                let generated = resources::generated_allocation_name("mysql", &project.slug, name)?;
                database.replace_project_resource_allocations(
                    &project.id,
                    "mysql",
                    "8.0",
                    &[(name, &generated)],
                )?;
                Ok(())
            };
            allocate("retired")?;
            if with_mappings {
                allocate("app")?;
            } else {
                database.replace_project_resource_allocations(&project.id, "mysql", "8.0", &[])?;
                let failures = unready_established_resource_projects(
                    &paths,
                    &database,
                    std::slice::from_ref(&project),
                    &ResourceTrack::new("mailpit", "1.0"),
                )?;
                assert!(failures.is_empty(), "{failures:#?}");
            }
            database.record_managed_resource_track_env_context(
                "mysql",
                "8.0",
                &env_context(&[("smtp_host", "127.0.0.1")]),
            )?;
            for status in [
                None,
                Some(RuntimeObservedStatus::Failed),
                Some(RuntimeObservedStatus::Degraded),
                Some(RuntimeObservedStatus::Stopped),
                Some(RuntimeObservedStatus::Pending),
                Some(RuntimeObservedStatus::Running),
            ] {
                if with_mappings && status == Some(RuntimeObservedStatus::Failed) {
                    database.mark_resource_allocation_ready(
                        &database.resource_allocation(&project.id, "mysql", "app", None)?,
                        &BTreeMap::new(),
                    )?;
                }
                if let Some(status) = status {
                    database.record_runtime_observed_snapshot(
                        RuntimeSubject::resource("mysql", "8.0"),
                        status,
                        Some("fixture mysql readiness diagnostic"),
                    )?;
                }
                let resource_observations = database.runtime_observed_states()?;
                write_fixture(&project.path.join(".env"), PREVIOUS_ENV)?;
                // The first refusal should be recorded. Subsequent refusals must retain an
                // existing failure until all dependencies recover.
                if status.is_some() {
                    database.record_project_env_observed_snapshot(
                        &project.id,
                        ProjectEnvObservedStatus::Failed,
                        Some("previous dependency failure"),
                        &[],
                    )?;
                }
                let healthy = status == Some(RuntimeObservedStatus::Running);
                let status_name = status.map_or("missing", RuntimeObservedStatus::as_str);
                let case = format!("mappings={with_mappings}, status={status_name}");
                let expected_env = match (healthy, with_mappings) {
                    (true, true) => REFRESHED_ENV,
                    (true, false) => "USER_VALUE=kept\n# >>> PV MANAGED\n# <<< PV MANAGED\n",
                    (false, _) => PREVIOUS_ENV,
                };
                let outcome = assert_mailpit_refresh(
                    &paths,
                    &database,
                    &project,
                    healthy,
                    expected_env,
                    &case,
                )
                .await?;
                assert_eq!(
                    database.runtime_observed_states()?,
                    resource_observations,
                    "{case}"
                );
                outcomes.push(outcome);
            }
        }
        assert_snapshot!(outcomes.join("\n"));
        Ok(())
    }

    #[tokio::test]
    async fn system_reconciliation_verifies_php_for_project_linked_after_discovery()
    -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        for (fail_install, fail_env) in [(false, false), (true, false), (true, true)] {
            let (tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
            let php_cache = seed_cached_php_pair(&paths)?;
            pv_fake::seed_local_ca(&paths)?;
            if fail_install {
                state::fs::remove_file(&php_cache)?;
            }
            let project_path = tempdir.path().join("project");
            let config_path = project_path.join("pv.yml");
            write_fixture(
                &config_path,
                "serve: false\nphp: \"8.5\"\nenv:\n  APP_NAME: late\n",
            )?;
            let malformed_env = "USER_VALUE=kept\n# >>> PV MANAGED\nAPP_NAME=old\n";
            let env_project = if fail_env {
                let env_project_path = tempdir.path().join("invalid-env");
                let env_config_path = env_project_path.join("pv.yml");
                write_fixture(
                    &env_config_path,
                    "serve: false\nenv:\n  APP_NAME: project\n",
                )?;
                write_fixture(&env_project_path.join(".env"), malformed_env)?;
                Some(
                    Database::open(&paths)?
                        .link_project(resource_only_input(&env_project_path, None))?
                        .project,
                )
            } else {
                None
            };
            let late = project_input(&project_path, "late.test", None);
            let link_paths = paths.clone();
            let manifest = state::fs::read_to_string(&paths.downloads().join("manifest.json"))?;
            let catalog = refreshing_catalog(manifest, move || {
                Database::open(&link_paths)?.link_project(late.clone())?;
                Ok(())
            })?;
            assert!(
                Database::open(&paths)?
                    .project_by_path(&project_path)?
                    .is_none()
            );

            let job_id;
            if let Some(env_project) = env_project {
                let (job, _) = foreground_events(
                    &paths,
                    QueueRequest::Reconcile(ReconciliationScope::System),
                    &catalog,
                    None,
                )
                .await?;
                assert_eq!(job.status, JobStatus::Failed);
                job_id = job.id;
                assert_snapshot!(job.error.unwrap(), @r#"System reconciliation failed: Managed Resource default installs failed: php/frankenphp 8.5: php 8.5: Managed Resource command failed: HTTP request failed for `https://artifacts.example.test/php-8.5.0-pv1-any.tar.gz`: missing scripted archive; invalid-env: Project config error: malformed PV-managed .env block: start marker without end marker; late.test: Project application stopped after resource installation failed"#);
                assert_eq!(read_dotenv(&env_project)?, malformed_env);
                assert_eq!(
                    env_status(&Database::open(&paths)?, &env_project)?,
                    Some(ProjectEnvObservedStatus::Failed)
                );
            } else {
                job_id = "system-late-project-test".to_owned();
                let result = reconcile_system(&paths, &gateway_listeners, &catalog, &job_id).await;
                if fail_install {
                    let message = installation_failure(result, "late.test", "php", PHP_TEST_TRACK);
                    assert_snapshot!(message, @r#"System reconciliation failed: Managed Resource default installs failed: php/frankenphp 8.5: php 8.5: Managed Resource command failed: HTTP request failed for `https://artifacts.example.test/php-8.5.0-pv1-any.tar.gz`: missing scripted archive; late.test: Project application stopped after resource installation failed"#);
                } else {
                    result?;
                }
            }
            let database = Database::open(&paths)?;
            assert!(
                database
                    .managed_resource_track("caddy", CADDY_TEST_TRACK)?
                    .current_artifact_path
                    .is_some()
            );
            let project = database
                .project_by_path(&project_path)?
                .expect("late Project");
            assert_php_application(&paths, &project, &job_id, "succeeded", fail_install)?;
            if !fail_install {
                assert_snapshot!(read_dotenv(&project)?, @r"
                # >>> PV MANAGED
                APP_NAME=late
                # <<< PV MANAGED
                ");
            }
            caddy_guard.cleanup().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn system_reconciliation_pins_discovered_php_track_across_manifest_refresh()
    -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let (tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
        let config = "serve: true\nphp:\n  version: latest\n  extensions: [redis]\nenv:\n  APP_NAME: project\n";
        let linked = link_named_project(&paths, tempdir.path(), "project", config)?;
        seed_cached_php_pair(&paths)?;
        let cached_manifest_path = paths.downloads().join("manifest.json");
        let cached_manifest = state::fs::read_to_string(&cached_manifest_path)?;
        let mut refreshed_manifest = serde_json::from_str::<serde_json::Value>(&cached_manifest)?;
        for resource in refreshed_manifest["resources"].as_array_mut().unwrap() {
            if !matches!(resource["name"].as_str().unwrap(), "php" | "frankenphp") {
                continue;
            }
            let tracks = resource["tracks"].as_array_mut().unwrap();
            let mut previous_track = tracks[0].clone();
            previous_track["name"] = json!("8.4");
            tracks.push(previous_track);
            resource["default_track"] = json!("8.4");
        }
        let refreshed_manifest = serde_json::to_string_pretty(&refreshed_manifest)?;
        seed_installed_caddy(&paths)?;
        let write_counter = Connection::open(paths.db().as_std_path())?;
        write_counter.execute_batch(
            "CREATE TABLE test_project_env_writes (count INTEGER NOT NULL);
             INSERT INTO test_project_env_writes (count) VALUES (0);
             CREATE TRIGGER test_project_env_insert
             AFTER INSERT ON observed_states
             WHEN NEW.subject_kind = 'project_env'
             BEGIN
                 UPDATE test_project_env_writes SET count = count + 1;
             END;
             CREATE TRIGGER test_project_env_update
             AFTER UPDATE ON observed_states
             WHEN NEW.subject_kind = 'project_env'
             BEGIN
                 UPDATE test_project_env_writes SET count = count + 1;
             END;",
        )?;
        let catalog = refreshing_catalog(refreshed_manifest.clone(), move || {
            write_fixture(
                &linked.config_path,
                &config.replace("serve: true", "serve: false"),
            )
        })?;

        reconcile_system(
            &paths,
            &gateway_listeners,
            &catalog,
            "system-demand-discovery-test",
        )
        .await?;

        let database = Database::open(&paths)?;
        let project = database.project_by_path(&linked.path)?.unwrap();
        assert_eq!(project.php_runtime.track.as_deref(), Some(PHP_TEST_TRACK));
        assert_eq!(project.mode, ProjectMode::ResourceOnly);
        let installed_php_tracks = database
            .managed_resource_tracks()?
            .into_iter()
            .filter(|track| {
                matches!(track.resource_name.as_str(), "php" | "frankenphp")
                    && track.current_artifact_path.is_some()
            })
            .map(|track| (track.resource_name, track.track))
            .collect::<Vec<_>>();
        assert_eq!(
            installed_php_tracks,
            [
                ("frankenphp".to_owned(), PHP_TEST_TRACK.to_owned()),
                ("php".to_owned(), PHP_TEST_TRACK.to_owned()),
            ]
        );
        assert_eq!(project.php_runtime.requested_extensions, ["redis"]);
        assert_eq!(project.php_runtime.loaded_extensions, ["redis"]);
        assert!(project.php_runtime.ignored_extensions.is_empty());
        assert_eq!(
            state::fs::read_to_string(&cached_manifest_path)?,
            refreshed_manifest
        );
        assert!(read_dotenv(&project)?.contains("APP_NAME=project"));
        let observed_writes =
            write_counter.query_row("SELECT count FROM test_project_env_writes", [], |row| {
                row.get::<_, i64>(0)
            })?;
        assert_eq!(observed_writes, 1);
        caddy_guard.cleanup().await
    }

    #[tokio::test]
    async fn system_install_failure_preserves_unrelated_php_project_application()
    -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let (tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
        seed_cached_php_pair(&paths)?;
        seed_installed_caddy(&paths)?;
        let manifest = state::fs::read_to_string(&paths.downloads().join("manifest.json"))?;
        let ready = link_named_project(
            &paths,
            tempdir.path(),
            "ready",
            "serve: false\nphp:\n  version: \"8.5\"\nenv:\n  APP_NAME: applied\n",
        )?;
        let failed = link_named_project(&paths, tempdir.path(), "failed", MAILPIT_PROJECT)?;
        let mut database = Database::open(&paths)?;
        database.request_managed_resource_install("mailpit", MAILPIT_TEST_TRACK)?;
        drop(database);
        let catalog =
            RuntimeCatalog::new(OFFLINE_MANIFEST_URL, ScriptedClient::serving(manifest, []))?
                .with_adapter(MailpitRuntimeAdapter);
        let result = reconcile_system(
            &paths,
            &gateway_listeners,
            &catalog,
            "system-install-failure-test",
        )
        .await;

        let message = installation_failure(result, "failed.test", "mailpit", MAILPIT_TEST_TRACK);
        assert_snapshot!(message, @r#"System reconciliation failed: Managed Resource default installs failed: mailpit 1.0: Managed Resource command failed: artifact manifest does not include Managed Resource `mailpit`; failed.test: Project application stopped after resource installation failed"#);
        let database = Database::open(&paths)?;
        assert_eq!(
            env_status(&database, &ready)?,
            Some(ProjectEnvObservedStatus::Rendered)
        );
        assert_eq!(
            env_status(&database, &failed)?,
            Some(ProjectEnvObservedStatus::Failed)
        );
        assert!(!failed.path.join(".env").exists());
        assert_snapshot!(read_dotenv(&ready)?, @r"
        # >>> PV MANAGED
        APP_NAME=applied
        # <<< PV MANAGED
        "
        );

        caddy_guard.cleanup().await
    }

    #[tokio::test]
    async fn system_install_failure_preserves_previous_project_runtime() -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let (tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
        seed_installed_caddy(&paths)?;
        seed_installed_mailpit(&paths)?;
        pv_fake::install(
            &paths.resources().join("mailpit/1.0/current/bin/mailpit"),
            Persona::Mailpit,
        )?;
        let artifact = TestArtifact::stub("mailpit", "1.1", "1.1.0-pv1")?;
        let manifest = manifest(&[artifact.resource]);
        write_fixture(&paths.downloads().join("manifest.json"), &manifest)?;
        let catalog =
            RuntimeCatalog::new(OFFLINE_MANIFEST_URL, ScriptedClient::serving(manifest, []))?
                .with_adapter(MailpitRuntimeAdapter);
        let config =
            "serve: false\nmailpit:\n  version: \"1.0\"\n  env:\n    MAIL_PORT: \"${smtp_port}\"\n";
        let project = link_named_project(&paths, tempdir.path(), "project", config)?;
        let mut database = Database::open(&paths)?;
        let [smtp_port, _] = seed_mailpit_ports(&mut database, MAILPIT_TEST_TRACK)?;
        let smtp_address = SocketAddr::from((Ipv4Addr::LOCALHOST, smtp_port));
        reconcile_project_env(&paths, &project.id, &catalog).await?;
        let previous_env = read_dotenv(&project)?;
        let metadata = paths.resource_runtime_metadata("mailpit", MAILPIT_TEST_TRACK);
        let previous_metadata = state::fs::read_to_string(&metadata)?;
        let ready = link_named_project(
            &paths,
            tempdir.path(),
            "ready",
            "serve: false\nenv:\n  APP_NAME: independent\n",
        )?;
        write_project_config(&project, &config.replace("1.0", "1.1"))?;
        let result = reconcile_system(
            &paths,
            &gateway_listeners,
            &catalog,
            "system-replacement-failure-test",
        )
        .await;
        let message = installation_failure(result, "project.test", "mailpit", "1.1");
        assert_snapshot!(message, @r#"System reconciliation failed: Managed Resource default installs failed: mailpit 1.1: Managed Resource command failed: HTTP request failed for `https://artifacts.example.test/mailpit-1.1.0-pv1-any.tar.gz`: missing scripted archive; project.test: Project application stopped after resource installation failed"#);
        let resources = database.project_managed_resources(&project.id)?;
        assert_eq!(
            resources,
            [ResourceTrack::new("mailpit", MAILPIT_TEST_TRACK)]
        );
        assert_eq!(
            database
                .managed_resource_track("mailpit", MAILPIT_TEST_TRACK)?
                .usage_count,
            1
        );
        assert!(database.managed_resource_tracks()?.iter().all(|track| {
            track.resource_name != "mailpit"
                || track.track != "1.1"
                || track.current_artifact_path.is_none()
        }));
        assert_eq!(read_dotenv(&project)?, previous_env);
        assert!(supervisor::subject_runtime_is_live(&paths, &metadata)?);
        assert_eq!(state::fs::read_to_string(&metadata)?, previous_metadata);
        TcpStream::connect(smtp_address)?;
        assert_eq!(
            env_status(&database, &project)?,
            Some(ProjectEnvObservedStatus::Failed)
        );
        assert_snapshot!(read_dotenv(&ready)?, @r"
        # >>> PV MANAGED
        APP_NAME=independent
        # <<< PV MANAGED
        ");
        // A malformed .env keeps the last good Mailpit demand. Only the independent
        // Project and its Redis track should receive credit for the next reconciliation.
        write_fixture(&project.path.join(".env"), "# >>> PV MANAGED\n")?;
        seed_installed_stub(&paths, "redis", "8.0", "8.0.0-pv1")?;
        database.record_managed_resource_track_env_context(
            "redis",
            "8.0",
            &env_context(&[("host", "127.0.0.1")]),
        )?;
        write_project_config(
            &ready,
            "serve: false\nredis:\n  version: '8.0'\nenv:\n  APP_NAME: recovered\n",
        )?;
        let JobSuccess { summary, coverage } =
            reconcile_system(&paths, &gateway_listeners, &catalog, "partial-system").await?;
        assert_eq!(database.project_managed_resources(&project.id)?, resources);
        let mut settings = Settings::clone_current();
        settings.add_filter(&ready.id, "<successful>");
        settings.add_filter(&project.id, "<failed>");
        let rendered = read_dotenv(&ready)?;
        let statuses = (
            env_status(&database, &project)?,
            env_status(&database, &ready)?,
        );
        settings.bind(|| {
            assert_debug_snapshot!(
                "system_coverage_excludes_failed_projects_and_their_resources",
                (summary, coverage, statuses, rendered)
            )
        });

        database.replace_project_managed_resources(&project.id, &[])?;
        caddy_guard.cleanup().await?;
        assert!(!metadata.exists());
        assert!(TcpStream::connect(smtp_address).is_err());
        Ok(())
    }

    fn env_status(
        database: &Database,
        project: &ProjectRecord,
    ) -> state::Result<Option<ProjectEnvObservedStatus>> {
        Ok(database
            .project_env_observed_state(&project.id)?
            .map(|state| state.status))
    }

    fn assert_php_application(
        paths: &PvPaths,
        project: &ProjectRecord,
        job_id: &str,
        initial_outcome: &str,
        failed: bool,
    ) -> anyhow::Result<()> {
        // The second Resources pass handles late links or retries the first pass.
        // Nested install operations must not be counted as separate timed phases.
        let events = reconciliation_phase_events(paths, job_id)?;
        let outcome = if failed { "failed" } else { "succeeded" };
        assert_eq!(
            project_resource_phases(&events, &project.id),
            [
                format!("resources/desired_resources/{initial_outcome}"),
                format!("resources/desired_resources/{outcome}"),
                format!("project_apply/linked_projects/{outcome}"),
            ],
            "phases were {events:?}"
        );
        let database = Database::open(paths)?;
        let status = env_status(&database, project)?.unwrap();
        if failed {
            assert_eq!(status, ProjectEnvObservedStatus::Failed);
            assert!(!project.path.join(".env").exists());
            assert!(database.managed_resource_tracks()?.iter().all(|track| {
                !matches!(track.resource_name.as_str(), "php" | "frankenphp")
                    || track.current_artifact_path.is_none()
            }));
        } else {
            assert_eq!(status, ProjectEnvObservedStatus::Rendered);
            for name in ["php", "frankenphp"] {
                assert!(
                    database
                        .managed_resource_track(name, PHP_TEST_TRACK)?
                        .is_installed(),
                    "{name}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn system_reconciliation_recovers_initial_artifact_download_failure() -> anyhow::Result<()>
    {
        let gateway_listeners = test_gateway_listeners()?;
        for retry_fails in [false, true] {
            let (tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
            let php_cache = seed_cached_php_pair(&paths)?;
            seed_installed_caddy(&paths)?;
            let archive = state::fs::read_bytes(&php_cache)?;
            state::fs::remove_file(&php_cache)?;
            let manifest = state::fs::read_to_string(&paths.downloads().join("manifest.json"))?;
            let project = link_named_project(
                &paths,
                tempdir.path(),
                "project",
                "serve: false\nphp:\n  version: \"8.5\"\nenv:\n  APP_NAME: recovered\n",
            )?;
            let client = ScriptedClient::default()
                .with_text(&manifest)
                .with_download_status(404);
            let client = if retry_fails {
                client.with_download_status(410)
            } else {
                client
            }
            .with_bytes(&archive);
            let catalog = RuntimeCatalog::new(OFFLINE_MANIFEST_URL, client.clone())?;
            let job_id = "system-recovered-download-test";
            let result = reconcile_system(&paths, &gateway_listeners, &catalog, job_id).await;
            assert_eq!(client.byte_request_count(), 2);
            assert_eq!(client.text_request_count(), 1);
            assert_php_application(&paths, &project, job_id, "failed", retry_fails)?;
            if retry_fails {
                let message = installation_failure(result, "project.test", "php", PHP_TEST_TRACK);
                assert_snapshot!(message, @r#"System reconciliation failed: Managed Resource default installs failed: php/frankenphp 8.5: php 8.5: Managed Resource command failed: HTTP status 410 for `https://artifacts.example.test/php-8.5.0-pv1-any.tar.gz`; project.test: Project application stopped after resource installation failed"#);
            } else {
                result?;
                assert_snapshot!(read_dotenv(&project)?, @r"
                # >>> PV MANAGED
                APP_NAME=recovered
                # <<< PV MANAGED
                ");
            }
            caddy_guard.cleanup().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn system_recovery_uses_applied_project_demand() -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        for replacement in [false, true] {
            let (tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
            seed_installed_caddy(&paths)?;
            let artifact =
                TestArtifact::stub("mailpit", MAILPIT_TEST_TRACK, MAILPIT_TEST_ARTIFACT_VERSION)?;
            let manifest = manifest(&[artifact.resource]);
            write_fixture(&paths.downloads().join("manifest.json"), &manifest)?;
            let project = link_named_project(&paths, tempdir.path(), "project", MAILPIT_PROJECT)?;
            let config_path = project.config_path.clone();
            let config = if replacement {
                "serve: false\nmailpit:\n  version: \"1.1\"\n"
            } else {
                "serve: false\nenv:\n  APP_NAME: current\n"
            };
            let catalog =
                refreshing_catalog(manifest, move || write_fixture(&config_path, config))?
                    .with_adapter(MailpitRuntimeAdapter);
            let result = reconcile_system(
                &paths,
                &gateway_listeners,
                &catalog,
                "system-current-demand-test",
            )
            .await
            .map(|_| ());
            let database = Database::open(&paths)?;
            assert!(database.project_managed_resources(&project.id)?.is_empty());
            assert!(database.managed_resource_tracks()?.iter().all(|track| {
                track.resource_name != "mailpit" || track.current_artifact_path.is_none()
            }));
            if replacement {
                let message = installation_failure(result, "project.test", "mailpit", "1.1");
                assert_snapshot!(message, @r#"System reconciliation failed: Managed Resource default installs failed: mailpit 1.1: installation is still pending; project.test: Project application stopped after resource installation failed"#);
                assert_eq!(
                    env_status(&database, &project)?,
                    Some(ProjectEnvObservedStatus::Failed)
                );
                assert!(!project.path.join(".env").exists());
            } else {
                result?;
                assert_eq!(
                    env_status(&database, &project)?,
                    Some(ProjectEnvObservedStatus::Rendered)
                );
                let env = read_dotenv(&project)?;
                assert_snapshot!(env, @r"
            # >>> PV MANAGED
            APP_NAME=current
            # <<< PV MANAGED
            ");
            }
            caddy_guard.cleanup().await?;
        }
        Ok(())
    }

    #[test]
    fn system_installation_verification_rejects_missing_active_pointer() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        seed_installed_caddy(&paths)?;
        state::fs::remove_file(&paths.resources().join("caddy/2/current"))?;
        let catalog = RuntimeCatalog::without_adapters()?;

        assert_matches!(
            reconciliation(&paths, &catalog, "test_job", "system").verify_resources(None),
            Err(DaemonError::ManagedResourceCommand(ManagedResourceCommandError::Resources(
                ResourcesError::InvalidArtifactLayout { resource, .. }
            ))) if resource == "caddy"
        );
        assert!(!paths.resources().join("caddy/2/current").exists());
        Ok(())
    }

    #[tokio::test]
    async fn system_cleanup_failure_still_reconciles_gateway_and_preserves_errors()
    -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        for fail_gateway in [false, true] {
            let (tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
            seed_cached_php_pair(&paths)?;
            seed_installed_caddy(&paths)?;
            seed_installed_mailpit(&paths)?;
            if fail_gateway {
                let caddy_path = paths.resources().join("caddy/2/current/bin/caddy");
                write_fixture(&caddy_path, "#!/bin/sh\nexit 1\n")?;
                set_mode(&caddy_path, 0o755)?;
            }
            let manifest = state::fs::read_to_string(&paths.downloads().join("manifest.json"))?;
            let linked = link_named_project(
                &paths,
                tempdir.path(),
                "project",
                "php:\n  version: \"8.5\"\nmailpit:\n  version: \"1.0\"\n",
            )?;
            // A monitor record the undemanded runtime's stop cannot read.
            let broken_monitor =
                paths.monitor_dir(&format!("resources/mailpit/{MAILPIT_TEST_TRACK}"));
            write_fixture(&broken_monitor.join("monitor.json"), "not JSON")?;
            let catalog = refreshing_catalog(manifest, move || {
                write_fixture(
                    &linked.config_path,
                    "serve: false\nenv:\n  APP_NAME: applied\n",
                )
            })?
            .with_adapter(MailpitRuntimeAdapter);
            let job_id = "system-cleanup-failure-test";
            let result = reconcile_system(&paths, &gateway_listeners, &catalog, job_id).await;

            let error = result.err().context("expected cleanup failure")?;
            if fail_gateway {
                let DaemonError::SystemReconciliationFailures { failures } = error else {
                    anyhow::bail!("expected both cleanup and Gateway errors: {error}");
                };
                assert_matches!(
                    failures.as_slice(),
                    [
                        DaemonError::CorruptMonitorRecord { .. },
                        DaemonError::UnexpectedProtocolResponse { .. }
                    ]
                );
            } else {
                assert_matches!(error, DaemonError::CorruptMonitorRecord { .. });
            }
            let database = Database::open(&paths)?;
            let project = database.require_project(&linked.id)?;
            assert_eq!(project.mode, ProjectMode::ResourceOnly);
            assert!(database.project_managed_resources(&project.id)?.is_empty());
            let phases = reconciliation_phase_events(&paths, job_id)?;
            let expected_outcome = if fail_gateway { "failed" } else { "succeeded" };
            assert!(
                phases.iter().any(
                    |phase| phase["phase"] == "gateway" && phase["outcome"] == expected_outcome
                )
            );
            state::fs::delete_dir_all(&broken_monitor)?;
            caddy_guard.cleanup().await?;
        }

        Ok(())
    }

    #[test]
    fn discovery_is_read_only_and_combines_shared_and_last_valid_demand() -> anyhow::Result<()> {
        let (tempdir, paths, mut database) = test_database()?;
        for name in ["first", "second"] {
            link_named_project(&paths, tempdir.path(), name, MAILPIT_PROJECT)?;
        }
        let invalid = link_named_project(&paths, tempdir.path(), "invalid", "php: [\n")?;
        database.replace_project_managed_resources(
            &invalid.id,
            &[ResourceTrack::new("redis", "8.0")],
        )?;
        database.replace_project_php_runtime(&invalid.id, &php_runtime_input("8.5", &["redis"]))?;

        let projects = database.projects()?;
        let tracks = database.managed_resource_tracks()?;
        let previous = database.project_managed_resources(&invalid.id)?;
        let demand = SystemDemand::discover(&paths)?;
        let shared = BTreeSet::from([ResourceTrack::new("mailpit", MAILPIT_TEST_TRACK)]);
        let persisted = BTreeSet::from([
            ResourceTrack::new("frankenphp", "8.5"),
            ResourceTrack::new("php", "8.5"),
            ResourceTrack::new("redis", "8.0"),
        ]);
        assert_eq!(demand.fallback_count, 1);
        assert_eq!(demand.projects.len(), 3);
        assert_eq!(demand.tracks, &shared | &persisted);
        assert_eq!(database.projects()?, projects);
        assert_eq!(database.managed_resource_tracks()?, tracks);
        for project in projects {
            let (tracks, selections) = discover_project_demand(&paths, &database, &project)?;
            assert_eq!(demand.projects[&project.id], selections);
            let resources = database.project_managed_resources(&project.id)?;
            assert!(database.project_env_observed_state(&project.id)?.is_none());
            assert_eq!(selections.is_none(), project.id == invalid.id);
            if project.id == invalid.id {
                assert_eq!(tracks, persisted);
                assert_eq!(resources, previous);
            } else {
                assert_eq!(tracks, shared);
                assert!(resources.is_empty());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_project_pass_lets_other_work_run_between_projects() -> anyhow::Result<()> {
        let (tempdir, paths, mut database) = test_database()?;
        for name in ["first", "second"] {
            link_named_project(&paths, tempdir.path(), name, "serve: false\n")?;
        }
        let projects = database.projects()?;
        let observer = Database::open(&paths)?;
        let catalog = RuntimeCatalog::without_adapters()?;
        let demand = SystemDemand::discover(&paths)?;
        let job = reconciliation(&paths, &catalog, "test_job", "system");
        let skip = BTreeSet::new();
        let pass = job.apply_projects(&mut database, ProjectPass::Apply(&projects, &demand), &skip);
        tokio::pin!(pass);

        // Each entry is one turn for other work, with the number of Projects applied by then.
        let mut turns = Vec::new();
        let report = poll_fn(|context| {
            let result = pass.as_mut().poll(context);
            if result.is_pending() {
                let mut applied = 0;
                for project in &projects {
                    applied +=
                        usize::from(observer.project_env_observed_state(&project.id)?.is_some());
                }
                turns.push(applied);
            }
            result
        })
        .await?;

        assert_eq!(report.successes.len(), 2);
        assert!(
            turns.contains(&1),
            "Projects applied at each pause: {turns:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn project_application_respects_selector_edits_after_discovery() -> anyhow::Result<()> {
        let mut applied = Vec::new();
        let latest = "{version: latest}";
        for (name, config, initial, edited) in [
            ("served", "root: .", "{}", latest),
            (
                "latest",
                "serve: false\nphp: latest",
                "{version: '8.0'}",
                "{}",
            ),
            ("explicit", "root: .", latest, "{version: '8.4'}"),
        ] {
            let (tempdir, paths) = test_home()?;
            seed_cached_php_pair(&paths)?;
            for (track, artifact_version) in [("8.5", "8.5.0-pv1"), ("8.4", "8.4.0-pv1")] {
                for resource in ["php", "frankenphp"] {
                    seed_installed_stub(&paths, resource, track, artifact_version)?;
                }
            }
            let source = |mysql: &str| format!("{config}\nmysql: {mysql}\n");
            let linked = link_named_project(&paths, tempdir.path(), "project", &source(initial))?;
            let mut database = Database::open(&paths)?;
            database.record_global_php_default_track("8.5")?;
            database.replace_project_managed_resources(
                &linked.id,
                &[ResourceTrack::new("mysql", "8.0")],
            )?;
            let demand = SystemDemand::discover(&paths)?;
            assert_eq!(
                demand.tracks,
                BTreeSet::from([
                    ResourceTrack::new("php", "8.5"),
                    ResourceTrack::new("frankenphp", "8.5"),
                    ResourceTrack::new("mysql", "8.0"),
                ])
            );

            // Change both the config and the persisted fallback between phases.
            write_project_config(&linked, &source(edited))?;
            database.replace_project_managed_resources(
                &linked.id,
                &[ResourceTrack::new("mysql", "9.7")],
            )?;
            for track in ["8.0", "8.4", "9.7"] {
                database.record_managed_resource_track_env_context(
                    "mysql",
                    track,
                    &env_context(&[("host", "127.0.0.1")]),
                )?;
            }
            database.record_global_php_default_track("8.4")?;
            if name == "latest" {
                let manifest_path = paths.downloads().join("manifest.json");
                let manifest = state::fs::read_to_string(&manifest_path)?;
                write_fixture(&manifest_path, &manifest.replace("\"8.5\"", "\"8.4\""))?;
            }
            let catalog = RuntimeCatalog::without_adapters()?.with_adapter(MailpitRuntimeAdapter);
            let projects = database.projects()?;
            let report = reconciliation(&paths, &catalog, "test_job", "system")
                .apply_projects(
                    &mut database,
                    ProjectPass::Apply(&projects, &demand),
                    &BTreeSet::new(),
                )
                .await?;

            assert!(report.failures.is_empty(), "{report:?}");
            assert_eq!((report.total, report.successes.len()), (1, 1));
            assert_eq!(database.global_php_default_track()?.as_deref(), Some("8.4"));
            let project = database.require_project(&linked.id)?;
            applied.push((
                name,
                project.php_runtime.track,
                database.project_managed_resources(&linked.id)?,
            ));
        }
        assert_debug_snapshot!("project_tracks_after_discovery", applied);
        Ok(())
    }

    #[tokio::test]
    async fn project_reconciliation_refreshes_php_extensions_after_missing_php_install()
    -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        let linked = link_named_project(
            &paths,
            tempdir.path(),
            "project",
            "php:\n  version: \"8.5\"\n  extensions: [redis]\n",
        )?;
        seed_cached_php_pair(&paths)?;
        let mut database = Database::open(&paths)?;
        database.finalize_project_reconciliation(ProjectReconciliationStateInput {
            env_message: Some("fixture state".to_owned()),
            ..rendered_project(&linked, ProjectMode::ResourceOnly)
        })?;
        drop(database);
        let catalog = RuntimeCatalog::without_adapters()?;

        reconcile_project_env(&paths, &linked.id, &catalog).await?;

        let database = Database::open(&paths)?;
        let project = database.require_project(&linked.id)?;

        assert_eq!(project.php_runtime.track.as_deref(), Some(PHP_TEST_TRACK));
        assert_eq!(project.php_runtime.requested_extensions, ["redis"]);
        assert_eq!(project.php_runtime.loaded_extensions, ["redis"]);
        assert!(project.php_runtime.ignored_extensions.is_empty());

        Ok(())
    }

    /// A Managed Resource scope reconciles linked Projects too, so it stages them around its
    /// own Resources phase rather than applying them in one pass.
    #[tokio::test]
    async fn resource_scoped_reconciliation_stages_project_apply_around_resources()
    -> anyhow::Result<()> {
        let (tempdir, paths, mut database) = test_database()?;
        // Desired but missing, and unrelated to the scope, so it must not be installed here.
        database.request_managed_resource_install("redis", "8.8")?;
        let linked = link_named_project(&paths, tempdir.path(), "project", "serve: false\n")?;
        database.replace_project_managed_resources(
            &linked.id,
            &[ResourceTrack::new("mailpit", MAILPIT_TEST_TRACK)],
        )?;
        ready_mailpit(&mut database)?;
        database.finalize_project_reconciliation(ProjectReconciliationStateInput {
            env_message: Some("fixture state".to_owned()),
            ..rendered_project(&linked, ProjectMode::ResourceOnly)
        })?;
        drop(database);

        let (events, succeeded) = run_scenario_reconciliation_job(
            &paths,
            format!("resource:mailpit:{MAILPIT_TEST_TRACK}").parse::<ReconciliationScope>()?,
        )
        .await?;

        assert!(
            succeeded,
            "expected the resource scoped job to succeed; phases were {events:?}"
        );
        assert_eq!(
            project_resource_phases(&events, &linked.id),
            [
                "project_apply/linked_projects/succeeded",
                format!("resources/mailpit:{MAILPIT_TEST_TRACK}/skipped").as_str(),
                "project_apply/linked_projects/succeeded",
            ],
            "a Managed Resource scope must stage Project Apply around its own Resources phase"
        );
        assert_phase_time_within_execution(&events)
    }

    /// Whole-system reconciliation records per-Project failures instead of stopping, so
    /// Resources and the final Project Apply still run.
    #[tokio::test]
    async fn system_reconciliation_continues_after_a_project_failure() -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        let linked = link_named_project(&paths, tempdir.path(), "project", "bogus_key: true\n")?;
        // The catalog is offline, so Resources needs a cached manifest to fall back to;
        // without one it fails before the final Project Apply could run at all.
        seed_cached_php_pair(&paths)?;

        let (events, succeeded) =
            run_scenario_reconciliation_job(&paths, ReconciliationScope::System).await?;

        assert_eq!(
            project_resource_phases(&events, &linked.id),
            [
                "resources/desired_resources/succeeded",
                "project_apply/linked_projects/failed",
            ],
            "Resources must run before the failed Project Apply"
        );
        // Demand Discovery does not fail on the invalid config; it falls back to the Project's
        // last applied demand and reports that fallback.
        let discovery = events
            .iter()
            .find(|event| event["phase"] == "demand_discovery")
            .ok_or_else(|| anyhow::anyhow!("expected a demand discovery phase, got {events:?}"))?;

        assert_eq!(discovery["outcome"], "fallback", "in {discovery:?}");
        assert_eq!(discovery["project_count"], 1, "in {discovery:?}");
        assert_eq!(discovery["fallback_count"], 1, "in {discovery:?}");
        // The Project failure never stops the job; the seeded Caddy is a stub that cannot
        // serve, so the job fails later at the Gateway instead.
        assert_eq!(
            failed_phases(&events),
            [
                "project_apply/linked_projects",
                "gateway/gateway",
                "finalization/job",
            ],
            "only the Gateway may end the job; phases were {events:?}"
        );
        assert!(!succeeded, "the stub Gateway must fail the job");
        for event in events
            .iter()
            .filter(|event| event["phase"] == "project_apply")
        {
            assert_eq!(event["project_count"], 1, "in {event:?}");
            assert_eq!(event["succeeded_count"], 0, "in {event:?}");
            assert_eq!(event["failed_count"], 1, "in {event:?}");
        }
        let finalization = events
            .iter()
            .find(|event| event["phase"] == "finalization")
            .context("missing finalization phase")?;
        assert_eq!(finalization["outcome"], "failed");
        assert_phase_time_within_execution(&events)
    }

    /// A staged apply refuses an artifact that is missing at the time it runs, rather than
    /// doing artifact work the Resources phase never covered.
    #[tokio::test]
    async fn staged_project_apply_refuses_to_install_a_missing_artifact() -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        let linked = link_named_project(&paths, tempdir.path(), "project", MAILPIT_CONFIG)?;
        // An unusable manifest, so any attempt to discover or download the artifact fails with
        // a manifest error instead of the refusal this guard expects.
        let resource_client = ScriptedClient::serving("not valid manifest JSON".to_owned(), []);
        let catalog = RuntimeCatalog::new(OFFLINE_MANIFEST_URL, resource_client)?
            .with_adapter(MailpitRuntimeAdapter);

        let staged = apply_project_env(
            &paths,
            &mut Database::open(&paths)?,
            &linked.id,
            &catalog,
            &SystemDemand::default(),
            ProjectApplyStage::CompleteStagedApply(None),
        )
        .await;

        let Err(DaemonError::ProjectResourceInstallation { source }) = staged else {
            anyhow::bail!("staged apply must refuse a missing artifact, got {staged:?}");
        };
        assert_matches!(
            source.as_ref(),
            DaemonError::ManagedResourceArtifactMissing {
                resource,
                track,
            } if resource == "mailpit" && track == MAILPIT_TEST_TRACK,
            "staged apply must retain the missing-artifact cause"
        );
        assert!(
            !paths
                .resources()
                .join("mailpit")
                .join(MAILPIT_TEST_TRACK)
                .exists(),
            "staged apply must not install the missing artifact"
        );

        Ok(())
    }

    #[tokio::test]
    async fn no_op_update_preserves_prior_reconciliation_failure_coverage() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        seed_cached_php_pair(&paths)?;
        seed_installed_caddy(&paths)?;

        let (prior_system_failure_id, prior_gateway_failure_id) = {
            let mut database = Database::open(&paths)?;
            let system_failure = database.start_job("reconcile", "system")?;
            database.fail_job(&system_failure.id, "prior system reconciliation failure")?;
            let gateway_failure = database.start_job("reconcile", "gateway")?;
            database.finish_job(
                &gateway_failure.id,
                Err("prior gateway reconciliation failure"),
                &[JobDiagnosticSubject::GatewayRuntime],
            )?;
            database.request_managed_resource_install("php", PHP_TEST_TRACK)?;

            (system_failure.id, gateway_failure.id)
        };
        let manifest = state::fs::read_to_string(&paths.downloads().join("manifest.json"))?;
        let client = ScriptedClient::serving(manifest, []);
        let catalog = RuntimeCatalog::new(OFFLINE_MANIFEST_URL, client.clone())?;

        // A desired track without an installed release is not an update target.
        let (job, _) = foreground_events(
            &paths,
            QueueRequest::Update(UpdateScope::Php),
            &catalog,
            None,
        )
        .await?;
        assert_eq!(job.status, JobStatus::Succeeded);
        assert_eq!(
            job.summary.as_deref(),
            Some("Updated 0 PHP runtime artifact(s)")
        );
        assert_eq!(client.text_request_count(), 0);

        let (job, _) = foreground_events(
            &paths,
            QueueRequest::Update(UpdateScope::System),
            &catalog,
            None,
        )
        .await?;
        assert_eq!(job.status, JobStatus::Succeeded);
        assert_eq!(job.summary.as_deref(), Some("current"));

        let database = Database::open(&paths)?;
        let unresolved = database.unresolved_job_failures()?;
        assert_eq!(unresolved.len(), 2);
        assert!(unresolved.iter().any(|failure| {
            failure.job.id == prior_system_failure_id
                && failure.subject == JobDiagnosticSubject::SystemReconciliation
        }));
        assert!(unresolved.iter().any(|failure| {
            failure.job.id == prior_gateway_failure_id
                && failure.subject == JobDiagnosticSubject::GatewayRuntime
        }));
        let php_track = database.managed_resource_track("php", PHP_TEST_TRACK)?;
        assert_eq!(
            php_track.desired_state,
            ManagedResourceDesiredState::Installed
        );
        assert!(php_track.current_artifact_path.is_none());
        assert!(!state::fs::path_entry_exists(
            &paths.gateway_runtime_metadata()
        )?);

        Ok(())
    }

    #[tokio::test]
    async fn update_keeps_ready_caddy_and_retries_retired_ca_cleanup_without_new_artifacts()
    -> anyhow::Result<()> {
        let (tempdir, paths, mut guard) = RuntimeGuard::home()?;
        seed_installed_caddy(&paths)?;
        let release = tempdir.path().join("caddy");
        pv_fake::install(&release.join("bin/caddy"), Persona::Caddy)?;
        let caddy =
            TestArtifact::from_directory("caddy", CADDY_TEST_TRACK, "2.11.5-pv1", &release)?;
        let client =
            ScriptedClient::serving(manifest(&[caddy.resource]), [(caddy.url, caddy.archive)]);
        let catalog = RuntimeCatalog::new(OFFLINE_MANIFEST_URL, client)?;

        let old = platform::LocalCa::read(&paths)?.metadata.fingerprint;
        let issuer = paths
            .certificates()
            .join(format!("caddy-{old}/pki/authorities/local"));
        let key = issuer.join("intermediate.key");
        write_fixture(&key, "retired issuer")?;
        let ca = pv_fake::seed_local_ca(&paths)?;
        let pending = paths.pending_ca_reconciliation();
        write_fixture(&pending, &ca.metadata.fingerprint)?;
        let listeners = test_gateway_listeners()?;
        set_mode(&issuer, 0o500)?;
        let result = reconciliation(&paths, &catalog, "upgrade", "system")
            .apply_update(UpdateScope::System, &listeners, &mut None)
            .await;
        set_mode(&issuer, 0o700)?;
        assert_matches!(
            result.err(),
            Some(DaemonError::GatewayCertificateCleanup { .. })
        );
        let track = Database::open(&paths)?.managed_resource_track("caddy", CADDY_TEST_TRACK)?;
        assert_eq!(track.installed_version.as_deref(), Some("2.11.5-pv1"));
        assert!(key.exists());
        assert!(pending.exists());
        let gateway = runtime_pid(&paths.gateway_runtime_metadata())?;

        reconciliation(&paths, &catalog, "retry", "system")
            .apply_update(UpdateScope::System, &listeners, &mut None)
            .await?;
        assert_eq!(gateway, runtime_pid(&paths.gateway_runtime_metadata())?);
        assert!(!key.exists());
        assert!(!pending.exists());
        guard.cleanup().await
    }

    #[tokio::test]
    async fn update_job_reports_blocked_php_and_updates_composer() -> anyhow::Result<()> {
        #[derive(Debug, Eq, PartialEq)]
        enum Case {
            Revoked,
            Unmatched,
            EmptyManifest,
            MissingPointer,
            UpgradeRequired,
            OnlyCaddyBlocked,
        }

        for case in [
            Case::Revoked,
            Case::Unmatched,
            Case::EmptyManifest,
            Case::MissingPointer,
            Case::UpgradeRequired,
            Case::OnlyCaddyBlocked,
        ] {
            let (_tempdir, paths, mut runtime_guard) = RuntimeGuard::home()?;
            seed_installed_caddy(&paths)?;
            for (name, track, version) in [
                ("php", PHP_TEST_TRACK, PHP_TEST_ARTIFACT_VERSION),
                ("frankenphp", PHP_TEST_TRACK, PHP_TEST_ARTIFACT_VERSION),
                (
                    "composer",
                    COMPOSER_TEST_TRACK,
                    COMPOSER_TEST_ARTIFACT_VERSION,
                ),
            ] {
                seed_installed_stub(&paths, name, track, version)?;
            }

            let composer = composer_update()?;
            let next = "8.5.1-pv1";
            let mut caddy = FixtureArtifact::new("caddy", CADDY_TEST_ARTIFACT_VERSION, "any");
            let mut php = FixtureArtifact::new("php", next, "any");
            let worker = |version: &str| FixtureArtifact::new("frankenphp", version, "any");
            let mut frankenphp = worker(PHP_TEST_ARTIFACT_VERSION);
            match case {
                Case::MissingPointer => {
                    state::fs::remove_file(
                        &paths
                            .resources()
                            .join("frankenphp")
                            .join(PHP_TEST_TRACK)
                            .join("current"),
                    )?;
                    frankenphp = worker(next);
                }
                Case::Revoked => frankenphp = frankenphp.revoked("bad build"),
                Case::UpgradeRequired => {
                    for artifact in [&mut caddy, &mut php] {
                        artifact.entry["minimum_pv_version"] = json!("999.0.0");
                    }
                }
                Case::OnlyCaddyBlocked => caddy.entry["minimum_pv_version"] = json!("999.0.0"),
                Case::Unmatched | Case::EmptyManifest => {}
            }
            let mut downloads = vec![(composer.url, composer.archive)];
            let resources = if case == Case::EmptyManifest {
                vec![]
            } else if case == Case::OnlyCaddyBlocked {
                let php = TestArtifact::stub("php", PHP_TEST_TRACK, next)?;
                let worker = TestArtifact::stub("frankenphp", PHP_TEST_TRACK, next)?;
                downloads.extend([(php.url, php.archive), (worker.url, worker.archive)]);
                vec![
                    composer.resource,
                    single_track("caddy", CADDY_TEST_TRACK, &[&caddy]),
                    php.resource,
                    worker.resource,
                ]
            } else {
                vec![
                    composer.resource,
                    single_track("caddy", CADDY_TEST_TRACK, &[&caddy]),
                    single_track("php", PHP_TEST_TRACK, &[&php]),
                    single_track("frankenphp", PHP_TEST_TRACK, &[&frankenphp]),
                ]
            };
            let client = ScriptedClient::serving(manifest(&resources), downloads);
            let catalog = RuntimeCatalog::new(OFFLINE_MANIFEST_URL, client.clone())?;
            let check = crate::managed_resources::update_check(paths.clone(), &catalog)?;
            let mut database = Database::open(&paths)?;
            let prior = database.start_job("update", "php")?;
            database.fail_job(&prior.id, "PHP pair unavailable")?;
            let (job, events) = foreground_events(
                &paths,
                QueueRequest::Update(UpdateScope::System),
                &catalog,
                None,
            )
            .await?;
            runtime_guard.cleanup().await?;
            if case == Case::MissingPointer {
                assert_eq!(client.byte_request_count(), 0);
                assert!(
                    events
                        .iter()
                        .all(|event| event["type"] != "download_progress")
                );
            }
            assert_eq!(
                database
                    .unresolved_job_failures()?
                    .iter()
                    .any(|failure| failure.job.id == prior.id),
                case != Case::OnlyCaddyBlocked,
                "{case:?} {job:?}"
            );
            let mut report = vec![format!(
                "{:?} summary={:?} error={:?}",
                job.status, job.summary, job.error
            )];
            for row in &check.managed_resources {
                let installed = database.managed_resource_track(&row.resource, &row.track)?;
                report.push(format!(
                    "{} {} {:?} current={:?} latest={:?} installed={:?} minimum={:?} reason={:?}",
                    row.resource,
                    row.track,
                    row.status,
                    row.current_artifact_version,
                    row.latest_artifact_version,
                    installed.installed_version,
                    row.blocked_by
                        .as_ref()
                        .map(|blocker| &blocker.minimum_pv_version),
                    row.reason,
                ));
            }
            let mut settings = Settings::clone_current();
            settings.add_filter(resources::TargetPlatform::current()?.as_str(), "<platform>");
            settings.bind(|| assert_snapshot!(format!("update_job_{case:?}"), report.join("\n")));
        }

        Ok(())
    }

    #[tokio::test]
    async fn partial_update_reconciliation_failure_reports_completed_artifacts()
    -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;

        let composer = composer_update()?;
        let caddy = FixtureArtifact::new("caddy", "2.11.5-pv1", "any");
        let manifest = manifest(&[
            composer.resource,
            single_track("caddy", CADDY_TEST_TRACK, &[&caddy]),
        ]);
        seed_installed_stub(
            &paths,
            "composer",
            COMPOSER_TEST_TRACK,
            COMPOSER_TEST_ARTIFACT_VERSION,
        )?;
        seed_installed_stub(
            &paths,
            "caddy",
            CADDY_TEST_TRACK,
            CADDY_TEST_ARTIFACT_VERSION,
        )?;

        let catalog = RuntimeCatalog::new(
            OFFLINE_MANIFEST_URL,
            ScriptedClient::serving(manifest, [(composer.url, composer.archive)]),
        )?;
        Database::open(&paths)?.request_managed_resource_install("composer", "3")?;
        let (job, _) = foreground_events(
            &paths,
            QueueRequest::Update(UpdateScope::System),
            &catalog,
            None,
        )
        .await?;
        assert_eq!(job.status, JobStatus::Failed);
        let job_id = job.id;
        let streamed_error = job.error.unwrap();
        let database = Database::open(&paths)?;
        let failure = database
            .unresolved_job_failures()?
            .into_iter()
            .find(|failure| failure.job.id == job_id)
            .ok_or_else(|| anyhow::anyhow!("missing unresolved update failure {job_id}"))?;
        let composer_track = database.managed_resource_track("composer", COMPOSER_TEST_TRACK)?;
        let composer_current = state::fs::read_link(
            &paths
                .resources()
                .join("composer")
                .join(COMPOSER_TEST_TRACK)
                .join("current"),
        )?;

        let mut settings = Settings::clone_current();
        settings.add_filter(r"pid \d+", "pid <pid>");
        settings.bind(|| {
            assert_debug_snapshot!(
                "partial_update_reconciliation_and_reporting",
                (
                    streamed_error,
                    job.status,
                    failure.subject,
                    composer_track.installed_version,
                    composer_current,
                )
            );
        });

        Ok(())
    }

    #[tokio::test]
    async fn caddy_update_rolls_back_artifact_and_recovers_gateway_after_failure()
    -> anyhow::Result<()> {
        let (_tempdir, paths, mut caddy_guard) = RuntimeGuard::home()?;
        seed_installed_caddy(&paths)?;
        let caddy = TestArtifact::stub("caddy", CADDY_TEST_TRACK, "2.11.5-pv1")?;
        let client =
            ScriptedClient::serving(manifest(&[caddy.resource]), [(caddy.url, caddy.archive)]);
        let catalog = RuntimeCatalog::new(OFFLINE_MANIFEST_URL, client)?;
        let (job, _) = foreground_events(
            &paths,
            QueueRequest::Update(UpdateScope::System),
            &catalog,
            None,
        )
        .await?;
        assert_eq!(job.status, JobStatus::Failed);
        assert_snapshot!(job.error.unwrap(), @"daemon protocol error: runtime `gateway` exited before readiness was verified");
        let root = paths.resources().join("caddy").join(CADDY_TEST_TRACK);
        let old_release = root.join("releases").join(CADDY_TEST_ARTIFACT_VERSION);
        let new_release = root.join("releases/2.11.5-pv1");
        let current_path = root.join("current");
        assert_eq!(
            state::fs::read_link(&current_path)?,
            Utf8PathBuf::from(format!("releases/{CADDY_TEST_ARTIFACT_VERSION}")),
        );
        assert!(state::fs::path_entry_exists(&old_release)?);
        assert!(state::fs::path_entry_exists(&new_release)?);

        let database = Database::open(&paths)?;
        let caddy_track = database.managed_resource_track("caddy", CADDY_TEST_TRACK)?;
        assert_eq!(
            caddy_track.installed_version.as_deref(),
            Some(CADDY_TEST_ARTIFACT_VERSION)
        );
        assert_eq!(caddy_track.current_artifact_path, Some(old_release));
        assert!(state::fs::path_entry_exists(
            &paths.gateway_runtime_metadata()
        )?);

        let job_id = job.id;
        let failure = database
            .unresolved_job_failures()?
            .into_iter()
            .find(|failure| failure.job.id == job_id)
            .ok_or_else(|| anyhow::anyhow!("missing update failure {job_id}"))?;
        assert_eq!(failure.subject, JobDiagnosticSubject::UpdateAssessment);

        caddy_guard.cleanup().await
    }

    #[tokio::test]
    async fn foreground_system_reconciliation_streams_manifest_and_setup_download_before_completion()
    -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        record_composer_demand(&paths)?;
        // Missing composer.phar deliberately fails the install after the download.
        let release = tempdir.path().join("composer");
        write_stub(&release.join("bin/composer"))?;
        let composer = TestArtifact::from_directory(
            "composer",
            COMPOSER_TEST_TRACK,
            COMPOSER_TEST_ARTIFACT_VERSION,
            &release,
        )?;
        let (job, events) = held_download_events(
            &paths,
            QueueRequest::Reconcile(ReconciliationScope::System),
            None,
            composer,
        )
        .await?;

        assert_live_phases(
            &events,
            "demand_discovery resources manifest download install resources download install project_apply workers gateway finalization",
        );

        assert_failed_system_install(&paths, &job)
    }

    #[tokio::test]
    async fn failed_system_reconciliation_streams_and_persists_failure_phases() -> anyhow::Result<()>
    {
        let (tempdir, paths) = test_home()?;
        record_composer_demand(&paths)?;
        let catalog = RuntimeCatalog::new(
            OFFLINE_MANIFEST_URL,
            ScriptedClient::serving("not valid manifest JSON".to_owned(), []),
        )?;
        let (job, events) = foreground_events(
            &paths,
            QueueRequest::Reconcile(ReconciliationScope::System),
            &catalog,
            None,
        )
        .await?;
        assert_live_phases(
            &events,
            "demand_discovery resources manifest resources manifest project_apply workers gateway finalization",
        );
        assert_failed_system_install(&paths, &job)?;
        let persisted_error = job.error.unwrap();
        let normalized_error = persisted_error.replace(tempdir.path().as_str(), "<tempdir>");
        assert_snapshot!(normalized_error, @r#"Managed Resource default installs failed: caddy 2: Managed Resource command failed: artifact manifest is unavailable from `https://127.0.0.1:9/manifest.json` and cache `<tempdir>/home/.pv/downloads/manifest.json`: invalid artifact manifest: expected ident at line 1 column 2; cache fallback failed: filesystem error at "<tempdir>/home/.pv/downloads/manifest.json": No such file or directory (os error 2); composer 2: Managed Resource command failed: artifact manifest is unavailable from `https://127.0.0.1:9/manifest.json` and cache `<tempdir>/home/.pv/downloads/manifest.json`: invalid artifact manifest: expected ident at line 1 column 2; cache fallback failed: filesystem error at "<tempdir>/home/.pv/downloads/manifest.json": No such file or directory (os error 2)"#);
        Ok(())
    }

    fn assert_failed_system_install(paths: &PvPaths, job: &JobRecord) -> anyhow::Result<()> {
        assert_eq!(job.status, JobStatus::Failed);
        let phases = reconciliation_phase_events(paths, &job.id)?;
        // The first attempt and its retry own the operation timers. Live manifest,
        // download and install events must never become nested phase records.
        assert_eq!(
            failed_phases(&phases),
            [
                "resources/desired_resources",
                "resources/desired_resources",
                "finalization/job",
            ]
        );
        for event in &phases {
            assert!(
                !matches!(
                    event["phase"].as_str(),
                    Some("manifest" | "download" | "install")
                ),
                "{event}"
            );
            if event["phase"] == "resources" {
                assert!(event["elapsed_ms"].is_u64());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn foreground_project_reconciliation_streams_download_progress() -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        let project = link_named_project(&paths, tempdir.path(), "project", MAILPIT_CONFIG)?;
        let mailpit =
            TestArtifact::stub("mailpit", MAILPIT_TEST_TRACK, MAILPIT_TEST_ARTIFACT_VERSION)?;
        let scope = ReconciliationScope::project(project.id)?;
        let (_job, events) =
            held_download_events(&paths, QueueRequest::Reconcile(scope), None, mailpit).await?;

        assert_live_phases(
            &events,
            "project_apply resources manifest download install project_apply workers gateway finalization",
        );

        Ok(())
    }

    #[tokio::test]
    async fn foreground_update_streams_progress_for_follow_up_reconciliation_downloads()
    -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        let mailpit = TestArtifact::stub("mailpit", "1.0", "1.0.1-pv1")?;
        let composer = composer_update()?;
        seed_installed_mailpit(&paths)?;
        record_composer_demand(&paths)?;
        let (job, events) = held_download_events(
            &paths,
            QueueRequest::Update(UpdateScope::System),
            Some(mailpit),
            composer,
        )
        .await?;
        assert_eq!(job.status, JobStatus::Failed);
        assert_live_phases(
            &events,
            "manifest download install demand_discovery resources download install resources project_apply workers gateway finalization",
        );
        Ok(())
    }

    async fn next_event<Stream: AsyncRead + Unpin>(
        reader: &mut DaemonTransport<Stream>,
    ) -> anyhow::Result<serde_json::Value> {
        // Admission and writes can take hundreds of milliseconds on a busy runner.
        let line = real::timeout(Duration::from_secs(10), reader.next())
            .await?
            .context("job stream ended early")??;
        Ok(serde_json::from_str(&line)?)
    }

    fn download_progress_event(downloaded_bytes: u64, total_bytes: u64) -> ForegroundJobEvent {
        ForegroundJobEvent::DownloadProgress(JobDownloadProgress {
            resource: "redis".to_string(),
            track: "8.8".to_string(),
            artifact_version: "8.8.1-pv1".to_string(),
            downloaded_bytes,
            total_bytes,
        })
    }

    type JobStream = DaemonTransport<DuplexStream>;

    struct StreamingJob {
        phases: watch::Sender<Vec<ReconciliationPhase>>,
        finish: oneshot::Sender<()>,
        task: JoinHandle<anyhow::Result<Option<JobStream>>>,
    }

    impl StreamingJob {
        fn start(capacity: usize) -> (JobStream, Sender<ForegroundJobEvent>, Self) {
            let (client, server) = duplex(capacity);
            let (events, event_receiver) = channel(FOREGROUND_JOB_PROGRESS_BUFFER);
            let (phases, phase_receiver) = watch::channel(Vec::new());
            let (finish, finish_receiver) = oneshot::channel();
            let task = tokio::spawn(async move {
                let mut writer = protocol::transport(server);
                let (result, subscriber) = stream_progress(
                    Some(&mut writer),
                    "job_1",
                    "job still running",
                    finish_receiver,
                    event_receiver,
                    phase_receiver,
                )
                .await;
                result?;
                Ok(subscriber.is_some().then_some(writer))
            });
            (
                protocol::transport(client),
                events,
                Self {
                    phases,
                    finish,
                    task,
                },
            )
        }

        fn phase(&self, phase: ReconciliationPhase) {
            self.phases.send_modify(|phases| phases.push(phase));
        }

        async fn complete(mut self) -> anyhow::Result<Option<JobStream>> {
            self.finish.send(()).expect("completion task dropped");
            let outcome = real::timeout(Duration::from_millis(300), &mut self.task).await;
            if outcome.is_err() {
                self.task.abort();
            }
            outcome??
        }
    }

    #[tokio::test]
    async fn streamed_job_writes_ordered_phases_downloads_and_heartbeats() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (mut reader, events, job) = StreamingJob::start(1024);

        for (phase, message) in [
            (ReconciliationPhase::DemandDiscovery, "demand_discovery"),
            (ReconciliationPhase::Resources, "resources"),
        ] {
            job.phase(phase);
            assert_eq!(
                next_event(&mut reader).await?,
                json!({"type":"progress","job_id":"job_1","message":message})
            );
        }
        events.send(download_progress_event(42, 100)).await?;
        assert_eq!(
            next_event(&mut reader).await?,
            json!({
                "type":"download_progress","job_id":"job_1","resource":"redis","track":"8.8",
                "artifact_version":"8.8.1-pv1","downloaded_bytes":42,"total_bytes":100,
            })
        );
        drop(events);
        clock
            .advance_when_waiting(&FOREGROUND_JOB_HEARTBEAT_INTERVAL)
            .await?;
        assert_eq!(
            next_event(&mut reader).await?,
            json!({"type":"log","job_id":"job_1","message":"job still running"})
        );
        assert!(job.complete().await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn streamed_job_flushes_batched_phases_before_completion() -> anyhow::Result<()> {
        let (mut reader, _events, job) = StreamingJob::start(1024);
        // Queue the batch and signal completion before yielding to the writer.
        job.phases.send_modify(|phases| {
            phases.extend([
                ReconciliationPhase::DemandDiscovery,
                ReconciliationPhase::Resources,
                ReconciliationPhase::Finalization,
            ])
        });
        assert!(job.complete().await?.is_some());

        for message in ["demand_discovery", "resources", "finalization"] {
            assert_eq!(
                next_event(&mut reader).await?,
                json!({"type":"progress","job_id":"job_1","message":message})
            );
        }
        assert!(reader.next().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn download_progress_flood_does_not_hide_phase() -> anyhow::Result<()> {
        let (mut reader, events, job) = StreamingJob::start(8192);
        let total_bytes = u64::try_from(FOREGROUND_JOB_PROGRESS_BUFFER)?;
        for downloaded in 0..total_bytes {
            events.try_send(download_progress_event(downloaded, total_bytes))?;
        }
        job.phase(ReconciliationPhase::Install);
        for _ in 0..=FOREGROUND_JOB_PROGRESS_BUFFER {
            let event = next_event(&mut reader).await?;
            if event["type"] == "progress" {
                assert_eq!(
                    event,
                    json!({"type":"progress","job_id":"job_1","message":"install"})
                );
                assert!(job.complete().await?.is_some());
                return Ok(());
            }
        }
        anyhow::bail!("install phase lost while download progress was queued")
    }

    // One byte proves the write has begun and leaves the rest blocked.
    async fn wait_for_blocked_write(client: &mut DuplexStream) -> anyhow::Result<()> {
        real::timeout(Duration::from_secs(1), client.read_u8()).await??;
        Ok(())
    }

    #[tokio::test]
    async fn streamed_job_completion_wins_when_heartbeat_write_blocks() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (mut reader, _events, job) = StreamingJob::start(1);
        clock
            .advance_when_waiting(&FOREGROUND_JOB_HEARTBEAT_INTERVAL)
            .await?;
        wait_for_blocked_write(reader.get_mut()).await?;
        assert!(job.complete().await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn streamed_job_completion_wins_when_download_progress_write_blocks() -> anyhow::Result<()>
    {
        let (mut reader, events, job) = StreamingJob::start(1);
        events.send(download_progress_event(42, 100)).await?;
        wait_for_blocked_write(reader.get_mut()).await?;
        job.phase(ReconciliationPhase::Install);
        assert!(job.complete().await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn slow_phase_subscriber_does_not_cancel_completion() -> anyhow::Result<()> {
        let (mut reader, _events, job) = StreamingJob::start(1);
        job.phase(ReconciliationPhase::Resources);
        wait_for_blocked_write(reader.get_mut()).await?;
        assert!(job.complete().await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn stalled_phase_progress_does_not_close_job_stream() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (mut reader, _events, job) = StreamingJob::start(1);
        job.phase(ReconciliationPhase::Install);
        clock
            .advance_when_waiting(&FOREGROUND_JOB_STREAM_WRITE_TIMEOUT)
            .await?;
        let mut writer = job
            .complete()
            .await?
            .expect("phase timeout closed the transport");

        // A real framed write keeps its unsent bytes. Once the subscriber reads
        // again it must see the intact phase followed by the terminal event.
        let send =
            async move { write_job_result(&mut writer, "job_1", Ok("job done".to_string())).await };
        let receive = async {
            assert_eq!(
                next_event(&mut reader).await?,
                json!({"type":"progress","job_id":"job_1","message":"install"})
            );
            assert_eq!(
                next_event(&mut reader).await?,
                json!({"type":"job_completed","job_id":"job_1","summary":"job done"})
            );
            assert!(reader.next().await.is_none());
            anyhow::Ok(())
        };
        let (sent, received) = tokio::join!(send, receive);
        sent?;
        received
    }

    #[tokio::test]
    async fn streamed_job_ignores_download_progress_write_errors() -> anyhow::Result<()> {
        let (reader, events, job) = StreamingJob::start(1);
        drop(reader);
        events.send(download_progress_event(42, 100)).await?;
        // Only the failed write can close the receiver before completion.
        real::timeout(Duration::from_secs(1), events.closed()).await?;
        assert!(job.complete().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_foreground_requests_only_share_reconciliation_job_ids() -> anyhow::Result<()>
    {
        let (_tempdir, paths) = test_home()?;
        let queue = ReconciliationQueue::new(paths.clone(), None);
        let _update = queued(queue.enqueue(QueueRequest::Update(UpdateScope::System))?)?;
        let reconcile = queue_system(&queue)?;
        let listeners = test_gateway_listeners()?;
        let catalog = RuntimeCatalog::production()?;
        for (kind, expected) in [
            (
                "update",
                json!({
                    "type":"response","protocol_version":protocol::PROTOCOL_VERSION,
                    "status":"error", "message":"update already queued or running",
                }),
            ),
            (
                "reconcile",
                json!({
                    "type":"response","protocol_version":protocol::PROTOCOL_VERSION,
                    "status":"accepted","message":"reconciliation already queued or running",
                    "job_id":reconcile.job_id(),
                }),
            ),
        ] {
            let (client, server) = UnixStream::pair()?;
            let duplicate = run_job(
                &listeners,
                queue.clone(),
                protocol::transport(server),
                kind,
                "system",
                &catalog,
            );
            real::timeout(Duration::from_secs(10), duplicate).await??;
            let mut reader = protocol::transport(client);
            assert_eq!(next_event(&mut reader).await?, expected);
            assert!(reader.next().await.is_none());
        }
        assert_eq!(Database::open(&paths)?.recent_jobs()?.len(), 2);
        Ok(())
    }

    #[test]
    fn background_error_deduplication_resets_after_successful_coverage() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        let error = crate::DaemonError::Io(io::Error::other("background task failed"));
        let mut database = Database::open(&paths)?;
        let input = project_input(&paths.home().join("acme"), "acme.test", None);
        let project = database.link_project(input)?.project;
        let scope = format!("project:{}", project.id);

        record_background_reconciliation_error(&paths, &scope, &error)?;
        record_background_reconciliation_error(&paths, &scope, &error)?;
        assert_eq!(database.recent_jobs()?.len(), 1);
        let success = database.start_job("reconcile", &scope)?;
        database.finish_job(
            &success.id,
            Ok("Project reconciled"),
            &[JobDiagnosticSubject::Project(project.id)],
        )?;
        drop(database);

        record_background_reconciliation_error(&paths, &scope, &error)?;

        let database = Database::open(&paths)?;
        let failed = database
            .recent_jobs()?
            .into_iter()
            .filter(|job| job.status == JobStatus::Failed)
            .collect::<Vec<_>>();
        assert_eq!(failed.len(), 2);
        assert_eq!(database.unresolved_job_failures()?.len(), 1);

        Ok(())
    }

    #[test]
    fn background_failure_is_persisted_even_if_logging_fails() -> anyhow::Result<()> {
        for block_log in [false, true] {
            let (_tempdir, paths) = test_home()?;
            if block_log {
                state::fs::ensure_user_dir(&paths.daemon_log())?;
            }
            let error = DaemonError::Io(io::Error::other("background task failed"));
            let scope = "project:project_1";
            record_background_reconciliation_error(&paths, scope, &error)?;

            let jobs = Database::open(&paths)?.recent_jobs()?;
            assert_eq!(jobs.len(), 1);
            let job = &jobs[0];
            assert_eq!(job.scope, scope);
            assert_eq!(job.status, JobStatus::Failed);
            assert_eq!(
                job.error.as_deref(),
                Some("I/O error: background task failed")
            );
            if !block_log {
                let events = daemon_log_events(&paths)?;
                for name in ["job_started", "job_failed"] {
                    let event = events.iter().find(|event| event["event"] == name).unwrap();
                    assert_eq!(event["kind"], "reconcile");
                    assert_eq!(event["scope"], scope);
                    assert_eq!(event["job_id"], job.id);
                    if name == "job_failed" {
                        assert_eq!(event["error"], "I/O error: background task failed");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn abandonment_failure_writes_structured_daemon_log() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        let queue = ReconciliationQueue::new(paths.clone(), None);
        let waiting = queue_system(&queue)?;
        let job_id = waiting.job_id().to_owned();
        Connection::open(paths.db().as_std_path())?
            .execute("DELETE FROM jobs WHERE id = ?1", [&job_id])?;
        drop(waiting);
        let events = daemon_log_events(&paths)?;
        assert!(events.iter().any(|event| {
            event["event"] == "job_abandonment_failed"
                && event["job_id"] == job_id
                && event["kind"] == "reconcile"
        }));

        Ok(())
    }

    #[tokio::test]
    async fn background_reconciliation_rejects_jobs_lock_without_job() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        let jobs_lock = JobsLock::acquire(&paths)?;
        let result = enqueue_background_reconciliation_job(
            &ReconciliationQueue::new(paths.clone(), None),
            ReconciliationScope::System,
        );

        assert!(matches!(
            result,
            Err(crate::DaemonError::State(StateError::CoordinationLockHeld { path }))
                if path == paths.jobs_lock()
        ));
        drop(jobs_lock);

        let database = Database::open(&paths)?;
        assert!(database.recent_jobs()?.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn startup_shutdown_preserves_enqueue_failure() -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let (_tempdir, paths) = test_home()?;
        write_fixture(paths.db(), "not a database")?;
        let (_sender, shutdown_receiver) = watch::channel(true);

        let result = ScheduledReconciliation::Startup
            .run(
                &gateway_listeners,
                &ReconciliationQueue::new(paths.clone(), None),
                &RuntimeCatalog::production()?,
                shutdown_receiver,
            )
            .await;

        assert!(matches!(
            result,
            Err(super::JobError::Admission(error))
                if matches!(*error, DaemonError::State(StateError::Sqlite(_)))
        ));

        Ok(())
    }

    #[tokio::test]
    async fn background_reconciliation_discards_removed_project_scopes() -> anyhow::Result<()> {
        let gateway_listeners = test_gateway_listeners()?;
        let (tempdir, paths) = test_home()?;
        let queue = ReconciliationQueue::new(paths.clone(), None);
        assert!(
            enqueue_background_reconciliation_job(
                &queue,
                ReconciliationScope::project("removed-before-admission")?,
            )?
            .is_none()
        );
        assert!(Database::open(&paths)?.recent_jobs()?.is_empty());

        let running = queue_system(&queue)?.wait_for_turn().await;
        let (project_id, waiting) = queue_background_project(&queue, tempdir.path())?;
        let job_id = waiting.job_id().to_string();
        Database::open(&paths)?.unlink_project(&project_id)?;
        let foreground_result = enqueue_foreground_reconciliation_job(
            &queue,
            &ReconciliationScope::project(project_id.clone())?,
        );
        assert!(matches!(
            foreground_result,
            Err(DaemonError::State(StateError::ProjectNotFound { target }))
                if target == project_id
        ));
        running.finish();

        complete_queued_background_reconciliation_job(
            &gateway_listeners,
            waiting,
            &RuntimeCatalog::production()?,
        )
        .await
        .map_err(JobError::into_error)?;
        let job = Database::open(&paths)?.job(&job_id)?.unwrap();
        assert_eq!(job.scope, format!("project:{project_id}"));
        assert_eq!(job.status, JobStatus::Succeeded);
        assert_eq!(
            job.summary.as_deref(),
            Some("Project was removed before background reconciliation; skipped")
        );
        let coverage_count = Connection::open(paths.db().as_std_path())?.query_row(
            "SELECT COUNT(*) FROM job_diagnostic_outcomes WHERE job_id = ?1",
            [&job.id],
            |row| row.get::<_, i64>(0),
        )?;
        assert_eq!(coverage_count, 0);

        Ok(())
    }

    #[tokio::test]
    async fn startup_shutdown_wins_ready_queue_handoff() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        let queue = ReconciliationQueue::new(paths.clone(), None);
        let blocker = queued(queue.enqueue(QueueRequest::Reconcile(
            ReconciliationScope::project("blocker")?,
        ))?)?;
        let running = blocker.wait_for_turn().await;
        let startup = queued(queue.enqueue(QueueRequest::StartupSystem)?)?;
        let startup_job_id = startup.job_id().to_string();
        let (_sender, mut shutdown_receiver) = watch::channel(true);
        running.finish();
        assert!(
            wait_for_background_turn(startup, &mut shutdown_receiver)
                .await
                .is_none()
        );

        assert_abandoned(&paths, &startup_job_id)
    }

    #[tokio::test]
    async fn queued_background_reconciliation_reserves_only_jobs_lock_and_coalesces()
    -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        let queue = ReconciliationQueue::new(paths.clone(), None);
        let running = queue_system(&queue)?.wait_for_turn().await;
        let (project_id, waiting) = queue_background_project(&queue, tempdir.path())?;
        let update_lock = UpdateLock::acquire(&paths)?;
        assert_matches!(
            JobsLock::acquire(&paths),
            Err(StateError::CoordinationLockHeld { path }) if path == paths.jobs_lock()
        );
        drop(update_lock);

        let scope = ReconciliationScope::project(project_id)?;
        let repeated = enqueue_background_reconciliation_job(&queue, scope.clone())?;
        assert!(matches!(repeated, Some(EnqueueResult::Coalesced(id)) if id == waiting.job_id()));
        let (_sender, shutdown) = watch::channel(false);
        ScheduledReconciliation::Debounced(scope)
            .run(
                &test_gateway_listeners()?,
                &queue,
                &RuntimeCatalog::production()?,
                shutdown,
            )
            .await
            .map_err(JobError::into_error)?;
        assert_eq!(Database::open(&paths)?.recent_jobs()?.len(), 2);
        drop(waiting);
        running.finish();
        drop(JobsLock::acquire(&paths)?);
        Ok(())
    }

    #[tokio::test]
    async fn queued_foreground_job_waits_for_its_turn_even_if_heartbeats_fail() -> anyhow::Result<()>
    {
        let clock = clock::install_fake_for_test();
        for disconnect in [false, true] {
            let (_tempdir, paths) = test_home()?;
            let queue = ReconciliationQueue::new(paths.clone(), None);
            let running = queued(queue.enqueue(QueueRequest::Update(UpdateScope::System))?)?
                .wait_for_turn()
                .await;
            let waiting = queue_system(&queue)?;
            let id = waiting.job_id().to_string();
            let (client, server) = duplex(if disconnect { 1 } else { 1024 });
            let mut reader = protocol::transport(client);
            let task = tokio::spawn(async move {
                let mut transport = protocol::transport(server);
                wait_for_foreground_turn(waiting, &mut transport, true).await
            });

            if disconnect {
                clock
                    .advance_when_waiting(&FOREGROUND_JOB_HEARTBEAT_INTERVAL)
                    .await?;
                wait_for_blocked_write(reader.get_mut()).await?;
                drop(reader);
            } else {
                for _ in 0..2 {
                    clock
                        .advance_when_waiting(&FOREGROUND_JOB_HEARTBEAT_INTERVAL)
                        .await?;
                    assert_eq!(
                        next_event(&mut reader).await?,
                        json!({
                            "type":"log", "job_id": id, "message": "Waiting for the reconciliation slot",
                        })
                    );
                }
            }
            assert!(!task.is_finished());
            running.finish();
            let (next, stream_is_open) = task.await?;
            assert_eq!(stream_is_open, !disconnect);
            assert_eq!(next.job_id(), id);
            next.finish();
        }
        Ok(())
    }

    #[tokio::test]
    async fn queued_foreground_jobs_stream_only_after_their_turn() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let listeners = test_gateway_listeners()?;
        let catalog = RuntimeCatalog::new(
            OFFLINE_MANIFEST_URL,
            ScriptedClient::serving(manifest(&[]), []),
        )?;
        for (kind, scope, phases) in [
            (
                "reconcile",
                "resource:caddy:2",
                "workers gateway finalization",
            ),
            ("update", "system", "manifest finalization"),
        ] {
            let (_tempdir, paths) = test_home()?;
            let queue = ReconciliationQueue::new(paths.clone(), None);
            let running = queue_system(&queue)?.wait_for_turn().await;
            let (client, server) = UnixStream::pair()?;
            let job = run_job(
                &listeners,
                queue,
                protocol::transport(server),
                kind,
                scope,
                &catalog,
            );
            let read = async {
                let mut reader = protocol::transport(client);
                let id = accepted_job_id(&mut reader).await?;
                clock
                    .advance_when_waiting(&FOREGROUND_JOB_HEARTBEAT_INTERVAL)
                    .await?;
                assert_eq!(
                    next_event(&mut reader).await?,
                    json!({"type": "log", "job_id": id, "message": "Waiting for the reconciliation slot"})
                );
                running.finish();
                let events = collect_foreground_events(reader, None).await?;
                assert_eq!(events[0]["type"], "job_started");
                assert_eq!(events[1]["type"], "log");
                assert_eq!(events.last().unwrap()["type"], "job_completed");
                assert_live_phases(&events, phases);
                anyhow::Ok(id)
            };
            let (result, id) =
                real::timeout(Duration::from_secs(10), async { tokio::join!(job, read) }).await?;
            result?;
            let queue_phase = &reconciliation_phase_events(&paths, &id?)?[0];
            assert_eq!(queue_phase["phase"], "queue");
            assert_eq!(
                queue_phase["elapsed_ms"],
                FOREGROUND_JOB_HEARTBEAT_INTERVAL.duration().as_millis() as u64
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn accepted_write_failure_only_wins_if_reconciliation_succeeds() -> anyhow::Result<()> {
        let listeners = test_gateway_listeners()?;
        let (tempdir, paths) = test_home()?;
        let catalog = RuntimeCatalog::production()?;
        let disconnected = async |scope: ReconciliationScope| {
            let (client, server) = UnixStream::pair()?;
            drop(client);
            run_job(
                &listeners,
                ReconciliationQueue::new(paths.clone(), None),
                protocol::transport(server),
                "reconcile",
                &scope.to_string(),
                &catalog,
            )
            .await
        };
        let result = disconnected(ReconciliationScope::resource("caddy", "2")?).await;
        assert_matches!(result, Err(DaemonError::Protocol(_)));
        let project = link_named_project(&paths, tempdir.path(), "project", "php: [\n")?;
        let result = disconnected(ReconciliationScope::project(project.id)?).await;
        assert_matches!(result, Err(DaemonError::Config(ConfigError::Parse { .. })));
        Ok(())
    }

    fn assert_abandoned(paths: &PvPaths, id: &str) -> anyhow::Result<()> {
        let job = Database::open(paths)?.job(id)?.unwrap();
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(
            job.error.as_deref(),
            Some("reconciliation was abandoned before completion")
        );
        Ok(())
    }

    fn reconciliation<'a>(
        paths: &'a PvPaths,
        catalog: &'a RuntimeCatalog,
        job: &str,
        scope: &str,
    ) -> Reconciliation<'a> {
        let log = ReconciliationPhaseLog::new(paths, job, "reconcile", scope);
        Reconciliation {
            paths,
            catalog,
            hooks: None,
            progress: DaemonDownloadProgress::new(log, None),
        }
    }

    pub(crate) fn download_progress(paths: &PvPaths) -> DaemonDownloadProgress {
        let log = ReconciliationPhaseLog::new(paths, "test_job", "reconcile", "system");
        DaemonDownloadProgress::new(log, None)
    }

    pub(crate) async fn reconcile_project_env(
        paths: &PvPaths,
        project_id: &str,
        catalog: &RuntimeCatalog,
    ) -> crate::Result<ProjectEnvReconciliationSummary> {
        reconciliation(paths, catalog, "test_job", &format!("project:{project_id}"))
            .apply_project_env(project_id)
            .await
    }

    async fn reconcile_linked_project(
        paths: &PvPaths,
        listeners: &GatewayListenerHolder,
        id: &str,
        job: &str,
    ) -> crate::Result<JobSuccess> {
        reconciliation(
            paths,
            &RuntimeCatalog::production()?,
            job,
            &format!("project:{id}"),
        )
        .reconcile_project(listeners, id, false, &mut None)
        .await
    }

    const MAILPIT_PROJECT: &str = "serve: false\nmailpit:\n  version: \"1.0\"\n";
    const MAILPIT_CONFIG: &str =
        "mailpit:\n  version: \"1.0\"\n  env:\n    MAIL_HOST: \"${smtp_host}\"\n";
    const PREVIOUS_ENV: &str =
        "USER_VALUE=kept\n# >>> PV MANAGED\nMAIL_HOST=previous\n# <<< PV MANAGED\n";
    const REFRESHED_ENV: &str =
        "USER_VALUE=kept\n# >>> PV MANAGED\nMAIL_HOST=127.0.0.1\n# <<< PV MANAGED\n";

    // All three configs mention Mailpit, but only the first two have applied demand.
    fn mailpit_projects(
        root: &Utf8Path,
        database: &mut Database,
    ) -> anyhow::Result<[ProjectRecord; 3]> {
        let mut link = |name: &str| -> anyhow::Result<ProjectRecord> {
            let path = root.join(name);
            write_fixture(&path.join("pv.yml"), MAILPIT_CONFIG)?;
            Ok(database
                .link_project(project_input(&path, &format!("{name}.test"), None))?
                .project)
        };
        let projects = [link("acme")?, link("beta")?, link("unrelated")?];
        for project in &projects[..2] {
            database.replace_project_managed_resources(
                &project.id,
                &[ResourceTrack::new("mailpit", MAILPIT_TEST_TRACK)],
            )?;
        }
        Ok(projects)
    }

    async fn assert_mailpit_refresh(
        paths: &PvPaths,
        database: &Database,
        project: &ProjectRecord,
        ready: bool,
        expected_env: &str,
        case: &str,
    ) -> anyhow::Result<String> {
        let catalog = RuntimeCatalog::without_adapters()?;
        let completion = reconcile_mailpit(paths, &catalog, "dependency-readiness").await?;
        let mut coverage = vec![JobDiagnosticSubject::Resource(ResourceTrack::new(
            "mailpit",
            MAILPIT_TEST_TRACK,
        ))];
        let status = if ready {
            coverage.push(JobDiagnosticSubject::Project(project.id.clone()));
            ProjectEnvObservedStatus::Rendered
        } else {
            ProjectEnvObservedStatus::Failed
        };
        let observed = database.project_env_observed_state(&project.id)?.unwrap();
        assert_eq!(
            completion.coverage, coverage,
            "{case}: {}",
            completion.summary
        );
        assert_eq!(observed.status, status, "{case}");
        assert_eq!(read_dotenv(project)?, expected_env, "{case}");
        let outcome = format!(
            "{case}\n  {}\n  {:?}: {:?}",
            completion.summary, observed.status, observed.message
        )
        .replace(&project.id, "<project>");
        Ok(outcome)
    }

    fn ready_mailpit(database: &mut Database) -> anyhow::Result<()> {
        database.record_managed_resource_track_env_context(
            "mailpit",
            MAILPIT_TEST_TRACK,
            &env_context(&[("smtp_host", "127.0.0.1")]),
        )?;
        database.record_runtime_observed_snapshot(
            RuntimeSubject::resource("mailpit", MAILPIT_TEST_TRACK),
            RuntimeObservedStatus::Running,
            Some("fixture mailpit readiness diagnostic"),
        )?;
        Ok(())
    }

    fn record_installed_php(paths: &PvPaths, database: &mut Database) -> anyhow::Result<()> {
        database.record_managed_resource_track_installed(
            "php",
            PHP_TEST_TRACK,
            PHP_TEST_ARTIFACT_VERSION,
            &paths
                .resources()
                .join("php/8.5/releases")
                .join(PHP_TEST_ARTIFACT_VERSION),
        )?;
        Ok(())
    }

    async fn reconcile_mailpit(
        paths: &PvPaths,
        catalog: &RuntimeCatalog,
        job: &str,
    ) -> crate::Result<JobSuccess> {
        let scope = ReconciliationScope::resource("mailpit", MAILPIT_TEST_TRACK)?;
        reconciliation(paths, catalog, job, &scope.to_string())
            .reconcile_resource(&ResourceTrack::new("mailpit", MAILPIT_TEST_TRACK))
            .await
    }

    async fn reconcile_system(
        paths: &PvPaths,
        listeners: &GatewayListenerHolder,
        catalog: &RuntimeCatalog,
        job: &str,
    ) -> crate::Result<JobSuccess> {
        reconciliation(paths, catalog, job, "system")
            .reconcile_system(listeners, None, None)
            .await
    }

    fn queue_system(queue: &Arc<ReconciliationQueue>) -> anyhow::Result<QueuedReconciliation> {
        queued(queue.enqueue(QueueRequest::Reconcile(ReconciliationScope::System))?)
    }

    fn link_background_test_project(
        paths: &PvPaths,
        project_path: &Utf8Path,
        primary_hostname: &str,
    ) -> anyhow::Result<String> {
        let config_path = project_path.join("pv.yml");
        write_fixture(&config_path, "php: \"8.4\"\n")?;
        let project = Database::open(paths)?
            .link_project(project_input(project_path, primary_hostname, Some("8.4")))?
            .project;

        Ok(project.id)
    }

    fn queue_background_project(
        queue: &Arc<ReconciliationQueue>,
        root: &Utf8Path,
    ) -> anyhow::Result<(String, QueuedReconciliation)> {
        let id = link_background_test_project(
            &queue.paths,
            &root.join("queued-project"),
            "queued-project.test",
        )?;
        let scope = ReconciliationScope::project(id.clone())?;
        let admission = enqueue_background_reconciliation_job(queue, scope)?
            .context("linked Project was skipped")?;
        Ok((id, queued(admission)?))
    }

    /// Run one job on a fresh queue and verify the exact record accepted at admission.
    pub(crate) async fn background_job(
        paths: &PvPaths,
        listeners: &GatewayListenerHolder,
        scope: ReconciliationScope,
        catalog: &RuntimeCatalog,
    ) -> anyhow::Result<(JobRecord, crate::Result<()>)> {
        let database = Database::open(paths)?;
        let before = database.recent_jobs()?.len();
        let request = enqueue_background_reconciliation_job(
            &ReconciliationQueue::new(paths.clone(), None),
            scope.clone(),
        )?
        .context("scope was discarded")?;
        let queued = queued(request)?;
        let id = queued.job_id().to_owned();
        let result = complete_queued_background_reconciliation_job(listeners, queued, catalog)
            .await
            .map_err(JobError::into_error);
        let job = database.job(&id)?.context("missing background job")?;
        assert_eq!(database.recent_jobs()?.len(), before + 1);
        assert_eq!(job.kind, "reconcile");
        assert_eq!(job.scope, scope.to_string());
        assert_eq!(
            job.status,
            if result.is_ok() {
                JobStatus::Succeeded
            } else {
                JobStatus::Failed
            }
        );
        assert_eq!(job.error, result.as_ref().err().map(ToString::to_string));
        Ok((job, result))
    }

    fn installation_failure<T>(
        result: crate::Result<T>,
        project: &str,
        resource: &str,
        track: &str,
    ) -> String {
        let Err(error) = result else {
            panic!("expected an installation failure")
        };
        let DaemonError::SystemReconciliationFailures { failures } = &error else {
            panic!("expected system failure: {error}");
        };
        let [
            DaemonError::ManagedResourceDefaultInstallFailures { failures },
            DaemonError::ProjectReconciliation {
                project_label,
                source,
            },
        ] = failures.as_slice()
        else {
            panic!("expected resource and project failures: {failures:?}");
        };
        assert_eq!(failures.len(), 1);
        assert_eq!(project_label, project);
        let DaemonError::ProjectResourceInstallation { source } = source.as_ref() else {
            panic!("expected project installation failure: {source}");
        };
        assert_matches!(
            source.as_ref(),
            DaemonError::ManagedResourceArtifactMissing { resource: name, track: missing }
                if name == resource && missing == track
        );
        error.to_string()
    }

    async fn foreground_events(
        paths: &PvPaths,
        job: QueueRequest,
        catalog: &RuntimeCatalog,
        download: Option<HeldDownloadProgress>,
    ) -> anyhow::Result<(JobRecord, Vec<serde_json::Value>)> {
        let kind = job.kind();
        let scope = job.scope_text();
        let listeners = test_gateway_listeners()?;
        let (client, daemon) = UnixStream::pair()?;
        let stream = run_job(
            &listeners,
            ReconciliationQueue::new(paths.clone(), None),
            protocol::transport(daemon),
            kind,
            &scope,
            catalog,
        );
        let read = async {
            let mut reader = protocol::transport(client);
            let job_id = accepted_job_id(&mut reader).await?;
            let mut download = download;
            if let Some(held) = &mut download {
                held.expected["job_id"] = json!(job_id);
            }
            anyhow::Ok((job_id, collect_foreground_events(reader, download).await?))
        };
        // Only catches a hang. A whole job takes over ten seconds on a busy drive.
        let (written, read) = real::timeout(Duration::from_secs(60), async {
            tokio::join!(stream, read)
        })
        .await?;
        let (job_id, events) = read?;
        written?;

        let job = Database::open(paths)?
            .job(&job_id)?
            .expect("expected persisted job");
        assert_eq!(
            events[0],
            json!({"type": "job_started", "job_id": job_id, "kind": kind, "scope": scope})
        );
        assert_eq!(events[1]["type"], "log");
        for event in &events {
            assert_eq!(event["job_id"], job_id, "{event}");
        }
        let completion = events.last().unwrap();
        match job.status {
            JobStatus::Succeeded => {
                assert_eq!(completion["type"], "job_completed");
                assert_eq!(completion["summary"], *job.summary.as_ref().unwrap());
            }
            JobStatus::Failed => {
                assert_eq!(completion["type"], "job_failed");
                assert_eq!(completion["error"], *job.error.as_ref().unwrap());
            }
            _ => panic!("job was not finished: {job:?}"),
        }
        Ok((job, events))
    }

    struct HeldDownloadProgress {
        release: mpsc::Sender<()>,
        manifest_pending: bool,
        first_download: bool,
        expected: serde_json::Value,
    }

    async fn accepted_job_id(reader: &mut DaemonTransport<UnixStream>) -> anyhow::Result<String> {
        let accepted = next_event(reader).await?;
        let id = accepted["job_id"]
            .as_str()
            .with_context(|| format!("job was not accepted: {accepted}"))?;
        assert_eq!(
            accepted,
            json!({"type":"response","protocol_version":protocol::PROTOCOL_VERSION,"status":"accepted","message":"job accepted","job_id":id})
        );
        Ok(id.to_string())
    }

    async fn collect_foreground_events(
        mut reader: DaemonTransport<UnixStream>,
        mut download: Option<HeldDownloadProgress>,
    ) -> anyhow::Result<Vec<serde_json::Value>> {
        let mut events = Vec::new();
        while let Some(line) = reader.next().await {
            let event = serde_json::from_str::<serde_json::Value>(&line?)?;
            if let Some(held) = &mut download {
                if held.manifest_pending
                    && event["type"] == "progress"
                    && event["message"] == "manifest"
                {
                    assert_eq!(
                        event,
                        json!({"type": "progress", "job_id": held.expected["job_id"], "message": "manifest"})
                    );
                    held.release.send(())?;
                    held.manifest_pending = false;
                } else if event["type"] == "download_progress"
                    && (held.first_download || event["resource"] == held.expected["resource"])
                {
                    assert!(
                        !held.manifest_pending,
                        "download started before the manifest phase"
                    );
                    assert_eq!(event, held.expected);
                    held.release.send(())?;
                    download = None;
                }
            }
            events.push(event);
        }
        assert!(
            download.is_none(),
            "job stream ended before initial download progress: {events:#?}"
        );
        Ok(events)
    }

    fn assert_live_phases(events: &[serde_json::Value], expected: &str) {
        let phases = events
            .iter()
            .filter(|event| event["type"] == "progress")
            .map(|event| event["message"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            phases,
            expected.split_whitespace().collect::<Vec<_>>(),
            "{events:#?}"
        );
    }

    async fn run_scenario_reconciliation_job(
        paths: &PvPaths,
        scope: ReconciliationScope,
    ) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
        let (job, _) = foreground_events(
            paths,
            QueueRequest::Reconcile(scope),
            &RuntimeCatalog::without_adapters()?,
            None,
        )
        .await?;
        Ok((
            reconciliation_phase_events(paths, &job.id)?,
            job.status == JobStatus::Succeeded,
        ))
    }

    /// The `phase/subject` of every phase the job recorded as failed, which pins the job's
    /// outcome so a correct phase order cannot hide a wrong result.
    fn failed_phases(events: &[serde_json::Value]) -> Vec<String> {
        events
            .iter()
            .filter(|event| event["outcome"] == "failed")
            .map(|event| {
                format!(
                    "{}/{}",
                    event["phase"].as_str().unwrap_or_default(),
                    event["subject"].as_str().unwrap_or_default()
                )
            })
            .collect()
    }

    /// Ordered `phase/subject/outcome` records before Gateway work, with the project id
    /// normalized; includes any Manifest, Download, or Install records emitted by Project
    /// Apply.
    fn project_resource_phases(events: &[serde_json::Value], project_id: &str) -> Vec<String> {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event["phase"].as_str(),
                    Some("project_apply" | "resources" | "manifest" | "download" | "install")
                )
            })
            .map(|event| {
                let phase = event["phase"].as_str().unwrap_or_default();
                let outcome = event["outcome"].as_str().unwrap_or_default();
                let subject = event["subject"].as_str().unwrap_or_default();
                let subject = if subject == project_id {
                    "project"
                } else {
                    subject
                };

                format!("{phase}/{subject}/{outcome}")
            })
            .collect()
    }

    fn seed_cached_php_pair(paths: &PvPaths) -> anyhow::Result<Utf8PathBuf> {
        let source = tempdir()?;
        let caddy = source.path().join("caddy");
        pv_fake::install(&caddy.join("bin/caddy"), Persona::Caddy)?;
        let caddy = TestArtifact::from_directory(
            "caddy",
            CADDY_TEST_TRACK,
            CADDY_TEST_ARTIFACT_VERSION,
            &caddy,
        )?;
        caddy.cache(paths)?;
        let php = php_archive(source.path(), "php")?;
        let php_cache = php.cache(paths)?;
        let frankenphp = php_archive(source.path(), "frankenphp")?;
        frankenphp.cache(paths)?;
        write_fixture(
            &paths.downloads().join("manifest.json"),
            &manifest(&[caddy.resource, php.resource, frankenphp.resource]),
        )?;
        Ok(php_cache)
    }

    fn php_archive(tempdir: &Utf8Path, name: &str) -> anyhow::Result<TestArtifact> {
        let root = tempdir.join(name);
        write_stub(&root.join("bin").join(name))?;
        write_php_extensions(&root, "lib/php/extensions", &["redis"])?;
        TestArtifact::from_directory(name, PHP_TEST_TRACK, PHP_TEST_ARTIFACT_VERSION, &root)
    }

    fn seed_installed_caddy(paths: &PvPaths) -> anyhow::Result<()> {
        seed_active_release(
            paths,
            "caddy",
            CADDY_TEST_TRACK,
            CADDY_TEST_ARTIFACT_VERSION,
            |release| {
                pv_fake::install(&release.join("bin/caddy"), Persona::Caddy)?;
                Ok(())
            },
        )?;
        pv_fake::seed_local_ca(paths)?;
        Ok(())
    }

    fn composer_update() -> anyhow::Result<TestArtifact> {
        TestArtifact::stub("composer", COMPOSER_TEST_TRACK, "2.8.1-pv1")
    }

    fn record_composer_demand(paths: &PvPaths) -> anyhow::Result<()> {
        Database::open(paths)?.request_managed_resource_install("composer", COMPOSER_TEST_TRACK)?;
        Ok(())
    }

    fn seed_installed_mailpit(paths: &PvPaths) -> anyhow::Result<()> {
        seed_installed_stub(
            paths,
            "mailpit",
            MAILPIT_TEST_TRACK,
            MAILPIT_TEST_ARTIFACT_VERSION,
        )
    }

    fn seed_installed_stub(
        paths: &PvPaths,
        resource: &str,
        track: &str,
        version: &str,
    ) -> anyhow::Result<()> {
        seed_active_release(paths, resource, track, version, |release| {
            let executable = if resource == "composer" {
                release.join("composer.phar")
            } else {
                release.join("bin").join(resource)
            };
            write_stub(&executable)
        })
    }

    fn seed_active_release(
        paths: &PvPaths,
        resource_name: &str,
        track: &str,
        artifact_version: &str,
        install: impl FnOnce(&Utf8Path) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        seed_release(paths, resource_name, track, artifact_version, |release| {
            install(release)?;
            let current = paths
                .resources()
                .join(resource_name)
                .join(track)
                .join("current");
            state::fs::symlink_file(&Utf8Path::new("releases").join(artifact_version), &current)?;
            Ok(())
        })
    }

    /// Block the manifest and then the selected download until the foreground
    /// stream exposes the corresponding progress event.
    async fn held_download_events(
        paths: &PvPaths,
        job: QueueRequest,
        earlier: Option<TestArtifact>,
        held: TestArtifact,
    ) -> anyhow::Result<(JobRecord, Vec<serde_json::Value>)> {
        let (sender, receiver) = mpsc::channel();
        let progress = HeldDownloadProgress {
            release: sender,
            manifest_pending: true,
            first_download: earlier.is_none(),
            expected: json!({
                "type": "download_progress",
                "resource": held.resource["name"],
                "track": held.resource["default_track"],
                "artifact_version": held.resource["tracks"][0]["artifacts"][0]["artifact_version"],
                "downloaded_bytes": 0,
                "total_bytes": held.archive.len(),
            }),
        };
        // The update fetches Mailpit first. Pause only the subsequent Composer download.
        let held_url = earlier.is_some().then(|| held.url.clone());
        let mut resources = Vec::new();
        let mut archives = Vec::new();
        for artifact in earlier.into_iter().chain([held]) {
            resources.push(artifact.resource);
            archives.push((artifact.url, artifact.archive));
        }
        let client = ScriptedClient::serving(manifest(&resources), archives);
        let release = Mutex::new(receiver);
        let transfer = ObservedClient {
            client: client.clone(),
            before: move |request: Request<'_>| {
                let timeout = match request {
                    Request::Text => 1,
                    Request::Download(url)
                        if held_url.as_deref().is_none_or(|held| held == url) =>
                    {
                        10
                    }
                    Request::Download(_) => return,
                };
                release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(timeout))
                    .expect("live progress did not release the held request");
            },
        };
        let mut catalog = RuntimeCatalog::new(OFFLINE_MANIFEST_URL, transfer)?;
        if resources
            .iter()
            .any(|resource| resource["name"] == "mailpit")
        {
            catalog = catalog.with_adapter(MailpitRuntimeAdapter);
        }
        let events = foreground_events(paths, job, &catalog, Some(progress)).await?;
        assert_eq!(client.text_request_count(), 1);
        assert_eq!(client.byte_request_count(), resources.len());
        Ok(events)
    }

    // Simulate the project changing between demand discovery and application.
    fn refreshing_catalog(
        manifest: String,
        on_refresh: impl Fn() -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> crate::Result<RuntimeCatalog> {
        RuntimeCatalog::new(
            OFFLINE_MANIFEST_URL,
            ObservedClient {
                client: ScriptedClient::serving(manifest, []),
                before: move |request: Request<'_>| {
                    if let Request::Text = request {
                        on_refresh().expect("change Project during manifest refresh");
                    }
                },
            },
        )
    }
}
