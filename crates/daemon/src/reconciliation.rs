use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use platform::clock;
use state::{Database, JobRecord, JobsLock, PvPaths, ResourceTrack};
use thiserror::Error;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, OwnedRwLockWriteGuard, RwLock, RwLockReadGuard};

use crate::hooks::DaemonHooks;
use crate::structured_log;
use crate::watcher::ProjectConfigWatcher;
use crate::{DaemonError, Result as DaemonResult};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ReconciliationScope {
    System,
    Project(ScopeValue<String>),
    Resource(ScopeValue<ResourceTrack>),
}

/// Only the scope constructors can admit a value into the queue.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ScopeValue<T>(T);

impl<T> ScopeValue<T> {
    pub(crate) fn get(&self) -> &T {
        &self.0
    }
}

pub(crate) enum EnqueueResult {
    Queued(QueuedReconciliation),
    Coalesced(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ReconciliationJob {
    request: QueueRequest,
    job_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum QueueRequest {
    Reconcile(ReconciliationScope),
    StartupSystem,
    Update(UpdateScope),
    RestartResource(ReconciliationScope),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UpdateScope {
    System,
    Php,
}

impl QueueRequest {
    pub(crate) fn foreground(kind: &str, scope: &str) -> Result<Self, String> {
        match (kind, scope) {
            ("reconcile", _) => scope
                .parse()
                .map(Self::Reconcile)
                .map_err(|error| error.to_string()),
            ("update", "system") => Ok(Self::Update(UpdateScope::System)),
            ("update", "php") => Ok(Self::Update(UpdateScope::Php)),
            ("update", _) => Err(format!(
                "invalid update scope `{scope:.256}`; expected `system` or `php`"
            )),
            ("restart", _) => {
                if let Ok(scope) = scope.parse()
                    && let ReconciliationScope::Resource(resource) = &scope
                    && matches!(
                        resource.0.resource_name.as_str(),
                        "postgres" | "mysql" | "redis" | "mailpit" | "rustfs" | "php"
                    )
                {
                    return Ok(Self::RestartResource(scope));
                }
                Err(format!(
                    "unsupported daemon job `{kind}` with scope `{scope:.256}`"
                ))
            }
            _ => Err(format!(
                "unsupported daemon job `{kind:.256}`; if PV was updated, run `pv daemon:restart`"
            )),
        }
    }

    pub(crate) fn scope(&self) -> &ReconciliationScope {
        match self {
            Self::Reconcile(scope) | Self::RestartResource(scope) => scope,
            Self::StartupSystem | Self::Update(_) => &ReconciliationScope::System,
        }
    }

    // Both updates reconcile the system, but record which artifacts the caller asked to update.
    pub(crate) fn scope_text(&self) -> String {
        match self {
            Self::Update(UpdateScope::Php) => "php".to_owned(),
            _ => self.scope().to_string(),
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Reconcile(_) | Self::StartupSystem => "reconcile",
            Self::Update(_) => "update",
            Self::RestartResource(_) => "restart",
        }
    }

    fn same_work(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Reconcile(left), Self::Reconcile(right)) => {
                left.effective() == right.effective()
            }
            _ => self == other,
        }
    }
}

pub(crate) struct QueuedReconciliation {
    job: ReconciliationJob,
    queue: Arc<ReconciliationQueue>,
    abandon_on_drop: bool,
    enqueued_at: Instant,
}

pub(crate) struct RunningReconciliation {
    _routes: OwnedRwLockWriteGuard<()>,
    reservation: QueuedReconciliation,
    started_at: Instant,
}

const PROJECT_CONFIG_DEBOUNCE: Duration = Duration::from_millis(50);

pub(crate) struct ReconciliationDebouncer {
    pending: Mutex<BTreeSet<ReconciliationScope>>,
    sender: UnboundedSender<ReconciliationScope>,
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ReconciliationScopeParseError {
    #[error("unknown reconciliation scope `{scope:.256}`")]
    UnknownScope { scope: String },

    #[error("reconciliation scope `{scope:.256}` has {actual} components; expected {expected}")]
    InvalidComponentCount {
        scope: String,
        expected: usize,
        actual: usize,
    },

    #[error("reconciliation scope `{scope:.256}` has an empty {component} component")]
    EmptyComponent {
        scope: String,
        component: &'static str,
    },
}

/// One queue per PV home. A reservation always records and releases its job in that home.
pub(crate) struct ReconciliationQueue {
    pub(crate) paths: PvPaths,
    state: Mutex<QueueState>,
    routes: Arc<RwLock<()>>,
    notify: Notify,
    project_config_watcher: Option<Arc<ProjectConfigWatcher>>,
    hooks: Option<Arc<DaemonHooks>>,
}

#[derive(Debug, Default)]
struct QueueState {
    active: Option<ReconciliationJob>,
    queued: VecDeque<ReconciliationJob>,
    jobs_lock: Option<JobsLock>,
}

impl ReconciliationQueue {
    pub(crate) fn new(
        paths: PvPaths,
        services: Option<(Arc<ProjectConfigWatcher>, Arc<DaemonHooks>)>,
    ) -> Arc<Self> {
        let (project_config_watcher, hooks) = services.unzip();
        Arc::new(Self {
            paths,
            state: Mutex::new(QueueState::default()),
            routes: Arc::default(),
            notify: Notify::new(),
            project_config_watcher,
            hooks,
        })
    }

    /// Hold the applied routing stable until a worker acknowledges admission.
    /// Reconciliation can still enqueue and will run as soon as the POST ends.
    pub(crate) fn read_routes(&self) -> DaemonResult<RwLockReadGuard<'_, ()>> {
        self.routes.try_read().map_err(|_| {
            DaemonError::Profile(
                "PV is reconciling the environment. Retry profiling when the current job finishes"
                    .into(),
            )
        })
    }

    fn state(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // A command commits before admission. Discovery can also change the linked projects mid-job.
    fn reload_project_configs(&self) {
        if let Some(watcher) = &self.project_config_watcher {
            watcher.reload();
        }
    }

    pub(crate) fn enqueue(self: &Arc<Self>, request: QueueRequest) -> DaemonResult<EnqueueResult> {
        self.enqueue_with(request, |kind, scope| {
            Ok(Database::open(&self.paths)?.start_job(kind, scope)?)
        })
    }

    pub(crate) fn enqueue_with(
        self: &Arc<Self>,
        request: QueueRequest,
        create_job: impl FnOnce(&str, &str) -> DaemonResult<JobRecord>,
    ) -> DaemonResult<EnqueueResult> {
        let mut state = self.state();
        // A running reconciliation may have read stale inputs, so keep one trailing job.
        // Coalesce active restarts too, so a duplicate cannot restart the same service twice.
        let active = state
            .active
            .iter()
            .filter(|_| matches!(request, QueueRequest::RestartResource(_)));
        let existing = active
            .chain(&state.queued)
            .find(|job| job.request.same_work(&request));
        let result = if let Some(job) = existing {
            EnqueueResult::Coalesced(job.job_id.clone())
        } else {
            if state.jobs_lock.is_none() {
                state.jobs_lock = Some(JobsLock::acquire(&self.paths)?);
            }
            let record = create_job(request.kind(), &request.scope_text())
                .inspect_err(|_| release_jobs_lock_if_idle(&mut state))?;
            structured_log::job_started(&self.paths, &record.id, &record.kind, &record.scope);
            let job = ReconciliationJob {
                request,
                job_id: record.id,
            };
            state.queued.push_back(job.clone());
            self.notify.notify_waiters();
            EnqueueResult::Queued(QueuedReconciliation {
                job,
                queue: Arc::clone(self),
                abandon_on_drop: true,
                enqueued_at: clock::now(),
            })
        };
        drop(state);
        self.reload_project_configs();
        Ok(result)
    }
}

impl QueuedReconciliation {
    pub async fn wait_for_turn(self) -> RunningReconciliation {
        let started_at = loop {
            let notified = self.queue.notify.notified();
            {
                let mut state = self.queue.state();
                if state.active.is_none() && state.queued.front() == Some(&self.job) {
                    state.active = state.queued.pop_front();
                    break clock::now();
                }
            }
            notified.await;
        };
        let routes = self.queue.routes.clone().write_owned().await;
        RunningReconciliation {
            _routes: routes,
            reservation: self,
            started_at,
        }
    }

    pub fn job_id(&self) -> &str {
        &self.job.job_id
    }
}

// The same reservation owns the jobs lock throughout the wait and the run.
impl Drop for QueuedReconciliation {
    fn drop(&mut self) {
        let mut state = self.queue.state();
        let running = state.active.as_ref() == Some(&self.job);
        if running {
            state.active = None;
        } else {
            state.queued.retain(|queued| queued != &self.job);
        }
        release_jobs_lock_if_idle(&mut state);
        self.queue.notify.notify_waiters();
        drop(state);

        if self.abandon_on_drop {
            self.job.abandon(&self.queue.paths);
        }
        if running {
            self.queue.reload_project_configs();
        }
    }
}

impl RunningReconciliation {
    pub(crate) fn paths(&self) -> &PvPaths {
        &self.reservation.queue.paths
    }

    pub(crate) fn request(&self) -> &QueueRequest {
        &self.reservation.job.request
    }

    pub(crate) fn hooks(&self) -> Option<&DaemonHooks> {
        self.reservation.queue.hooks.as_deref()
    }

    pub fn scope(&self) -> &ReconciliationScope {
        self.request().scope()
    }

    pub fn job_id(&self) -> &str {
        self.reservation.job_id()
    }

    pub(crate) fn queue_wait(&self) -> Duration {
        self.started_at
            .saturating_duration_since(self.reservation.enqueued_at)
    }

    pub(crate) fn execution_elapsed(&self) -> Duration {
        clock::elapsed(self.started_at)
    }

    pub fn finish(mut self) {
        self.reservation.abandon_on_drop = false;
    }
}

impl ReconciliationDebouncer {
    pub(crate) fn channel() -> (Arc<Self>, UnboundedReceiver<ReconciliationScope>) {
        let (sender, receiver) = unbounded_channel();
        let debouncer = Self {
            pending: Mutex::default(),
            sender,
        };
        (Arc::new(debouncer), receiver)
    }

    fn pending(&self) -> MutexGuard<'_, BTreeSet<ReconciliationScope>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn request(self: &Arc<Self>, scope: ReconciliationScope) {
        let mut pending = self.pending();
        // Only the first request in a burst schedules a flush.
        if pending.insert(scope) && pending.len() == 1 {
            let debouncer = self.clone();
            tokio::spawn(async move {
                clock::poll(PROJECT_CONFIG_DEBOUNCE).await;
                let scopes = std::mem::take(&mut *debouncer.pending());
                for scope in scopes {
                    let _sent = debouncer.sender.send(scope);
                }
            });
        }
    }
}

impl ReconciliationJob {
    fn abandon(&self, paths: &PvPaths) {
        let message = match self.request {
            QueueRequest::Reconcile(_) | QueueRequest::StartupSystem => {
                "reconciliation was abandoned before completion"
            }
            QueueRequest::Update(_) => "Managed Resource update was abandoned before completion",
            QueueRequest::RestartResource(_) => "Managed Resource restart was abandoned",
        };
        if let Err(error) =
            Database::open(paths).and_then(|mut database| database.fail_job(&self.job_id, message))
        {
            structured_log::job_abandonment_failed(
                paths,
                &self.job_id,
                self.request.kind(),
                &DaemonError::from(error).to_string(),
            );
        }
    }
}

impl ReconciliationScope {
    pub fn project(id: impl Into<String>) -> Result<Self, ReconciliationScopeParseError> {
        let id = id.into();
        ReconciliationScopeParseError::check(&id, "id", 2, || format!("project:{id}"))?;
        Ok(Self::Project(ScopeValue(id)))
    }

    pub fn resource(
        name: impl Into<String>,
        track: impl Into<String>,
    ) -> Result<Self, ReconciliationScopeParseError> {
        let resource = ResourceTrack::new(name, track);
        let (name, track) = resource.key();
        let scope = || format!("resource:{name}:{track}");
        ReconciliationScopeParseError::check(name, "name", 3, scope)?;
        ReconciliationScopeParseError::check(track, "track", 3, scope)?;
        Ok(Self::Resource(ScopeValue(resource)))
    }

    pub(crate) fn effective(&self) -> &Self {
        match self {
            Self::Resource(ScopeValue(resource))
                if matches!(resource.resource_name.as_str(), "php" | "frankenphp") =>
            {
                &Self::System
            }
            scope => scope,
        }
    }
}

impl ReconciliationScopeParseError {
    fn check(
        value: &str,
        component: &'static str,
        expected: usize,
        scope: impl FnOnce() -> String,
    ) -> Result<(), Self> {
        if value.is_empty() {
            return Err(Self::EmptyComponent {
                scope: scope(),
                component,
            });
        }
        if value.contains(':') {
            return Err(Self::wrong_count(scope(), expected));
        }
        Ok(())
    }

    fn wrong_count(scope: String, expected: usize) -> Self {
        Self::InvalidComponentCount {
            actual: scope.split(':').count(),
            scope,
            expected,
        }
    }
}

impl fmt::Display for ReconciliationScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System => formatter.write_str("system"),
            Self::Project(ScopeValue(id)) => write!(formatter, "project:{id}"),
            Self::Resource(ScopeValue(resource)) => {
                let (name, track) = resource.key();
                write!(formatter, "resource:{name}:{track}")
            }
        }
    }
}

impl FromStr for ReconciliationScope {
    type Err = ReconciliationScopeParseError;

    fn from_str(scope: &str) -> Result<Self, Self::Err> {
        let mut parts = scope.split(':');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("system"), None, _) => Ok(Self::System),
            (Some("project"), Some(id), None) => Self::project(id),
            (Some("project"), ..) => Err(Self::Err::wrong_count(scope.into(), 2)),
            (Some("resource"), Some(name), Some(track)) if parts.next().is_none() => {
                Self::resource(name, track)
            }
            (Some("resource"), ..) => Err(Self::Err::wrong_count(scope.into(), 3)),
            _ => Err(Self::Err::UnknownScope {
                scope: scope.into(),
            }),
        }
    }
}

fn release_jobs_lock_if_idle(state: &mut QueueState) {
    if state.active.is_none() && state.queued.is_empty() {
        state.jobs_lock = None;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use insta::assert_debug_snapshot;
    use platform::clock::{self, Limit, real};
    use state::{Database, JobStatus, JobsLock, testing::test_home};

    use super::{
        EnqueueResult, QueueRequest, QueuedReconciliation, ReconciliationDebouncer,
        ReconciliationQueue, ReconciliationScope, UpdateScope,
    };

    #[tokio::test]
    async fn queue_runs_one_scope_at_a_time_and_coalesces_duplicates() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (_home, paths) = test_home()?;
        let queue = ReconciliationQueue::new(paths.clone(), None);
        let system = || queue.enqueue(QueueRequest::Reconcile(ReconciliationScope::System));
        let active = queued(system()?)?.wait_for_turn().await;
        assert!(queue.read_routes().is_err());
        let trailing = queued(system()?)?;
        assert_ne!(active.job_id(), trailing.job_id());
        assert!(matches!(system()?, EnqueueResult::Coalesced(id) if id == trailing.job_id()));

        let scope = ReconciliationScope::project("project_1")?;
        let project = queued(queue.enqueue(QueueRequest::Reconcile(scope.clone()))?)?;
        let project_id = project.job_id().to_owned();
        let limit = Limit::new("waiting behind an active job", Duration::from_millis(11));
        let (wait, advanced) = tokio::join!(
            clock::timeout(&limit, project.wait_for_turn()),
            clock.advance_when_waiting(&limit),
        );
        advanced?;
        assert!(wait.is_err());
        assert_eq!(active.queue_wait(), Duration::ZERO);
        assert_eq!(active.execution_elapsed(), limit.duration());
        let database = Database::open(&paths)?;
        assert_eq!(database.recent_jobs()?.len(), 3);
        let cancelled = database.job(&project_id)?.unwrap();
        assert_eq!(cancelled.status, JobStatus::Failed);
        assert_eq!(
            cancelled.error.as_deref(),
            Some("reconciliation was abandoned before completion")
        );

        active.finish();
        let running = real::timeout(Duration::from_secs(1), trailing.wait_for_turn()).await?;
        assert_eq!(running.scope(), &ReconciliationScope::System);
        assert_eq!(running.queue_wait(), limit.duration());
        assert_eq!(running.execution_elapsed(), Duration::ZERO);
        let project = queued(queue.enqueue(QueueRequest::Reconcile(scope.clone()))?)?;
        let running_id = running.job_id().to_owned();
        drop(running);
        assert_eq!(
            database.job(&running_id)?.unwrap().status,
            JobStatus::Failed
        );
        let running = real::timeout(Duration::from_secs(1), project.wait_for_turn()).await?;
        assert_eq!(running.scope(), &scope);
        running.finish();
        drop(queue.read_routes()?);
        drop(JobsLock::acquire(&paths)?);
        Ok(())
    }

    #[tokio::test]
    async fn queue_coalesces_resource_scopes_with_the_same_effective_work() -> anyhow::Result<()> {
        let (_home, paths) = test_home()?;
        let queue = ReconciliationQueue::new(paths.clone(), None);
        let enqueue = |scope| queue.enqueue(QueueRequest::Reconcile(scope));
        let php = ReconciliationScope::resource("php", "8.4")?;
        let first = queued(enqueue(php.clone())?)?;
        for scope in [
            ReconciliationScope::resource("frankenphp", "8.4")?,
            ReconciliationScope::System,
        ] {
            assert!(
                matches!(enqueue(scope)?, EnqueueResult::Coalesced(id) if id == first.job_id())
            );
        }
        let caddy = ReconciliationScope::resource("caddy", "2")?;
        let mailpit = ReconciliationScope::resource("mailpit", "1.0")?;
        let system = ReconciliationScope::System;
        for (waiting, requested, effective) in [
            (first, &php, &system),
            (queued(enqueue(caddy.clone())?)?, &caddy, &caddy),
            (queued(enqueue(mailpit.clone())?)?, &mailpit, &mailpit),
        ] {
            let running = waiting.wait_for_turn().await;
            assert_eq!(running.scope(), requested);
            assert_eq!(running.scope().effective(), effective);
            running.finish();
        }
        Ok(())
    }

    #[tokio::test]
    async fn startup_update_and_reconciliation_are_distinct_system_jobs() -> anyhow::Result<()> {
        let (_home, paths) = test_home()?;
        let queue = ReconciliationQueue::new(paths.clone(), None);
        let startup = queued(queue.enqueue(QueueRequest::StartupSystem)?)?;
        let system = QueueRequest::Update(UpdateScope::System);
        let update = queued(queue.enqueue(system.clone())?)?;
        assert!(
            matches!(queue.enqueue(system)?, EnqueueResult::Coalesced(id) if id == update.job_id())
        );
        let php = queued(queue.enqueue(QueueRequest::Update(UpdateScope::Php))?)?;
        let reconcile =
            queued(queue.enqueue(QueueRequest::Reconcile(ReconciliationScope::System))?)?;
        for waiting in [startup, update, php, reconcile] {
            let id = waiting.job_id().to_owned();
            let running = real::timeout(Duration::from_secs(1), waiting.wait_for_turn()).await?;
            assert_eq!(running.job_id(), id);
            assert_eq!(running.scope(), &ReconciliationScope::System);
            running.finish();
        }
        Ok(())
    }

    #[tokio::test]
    async fn debounce_coalesces_bursts_before_queueing_reconciliation() -> anyhow::Result<()> {
        let (debouncer, mut receiver) = ReconciliationDebouncer::channel();
        let project_scope = ReconciliationScope::project("project_1")?;

        for _ in 0..2 {
            debouncer.request(ReconciliationScope::System);
            debouncer.request(ReconciliationScope::System);
            debouncer.request(project_scope.clone());
            let mut scopes = real::timeout(Duration::from_secs(1), async {
                [
                    receiver.recv().await.unwrap(),
                    receiver.recv().await.unwrap(),
                ]
            })
            .await?;
            scopes.sort();
            assert_eq!(scopes, [ReconciliationScope::System, project_scope.clone()]);
            assert!(receiver.is_empty());
        }
        Ok(())
    }

    #[test]
    fn scope_parser_and_constructors_reject_ambiguous_components() {
        let parse = str::parse::<ReconciliationScope>;
        assert_debug_snapshot!([
            parse("resource:mysql:8.4"),
            parse("project:"),
            parse("project:one:extra"),
            parse("resource:mysql"),
            parse("resource:mysql:"),
            parse("resource::8.4"),
            parse("resource:mysql:8.4:extra"),
            parse("unknown:scope"),
        ]);
        assert_eq!(ReconciliationScope::project(""), parse("project:"));
        assert_eq!(
            ReconciliationScope::project("one:extra"),
            parse("project:one:extra")
        );
        assert_eq!(
            ReconciliationScope::resource("mysql", "8.4:extra"),
            parse("resource:mysql:8.4:extra")
        );
    }

    pub(crate) fn queued(result: EnqueueResult) -> anyhow::Result<QueuedReconciliation> {
        match result {
            EnqueueResult::Queued(queued) => Ok(queued),
            EnqueueResult::Coalesced(id) => {
                Err(anyhow::anyhow!("scope unexpectedly coalesced into {id}"))
            }
        }
    }
}
