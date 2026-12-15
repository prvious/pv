use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use platform::clock;
use state::{Database, JobsLock, PvPaths};
use thiserror::Error;
use tokio::sync::Notify;

use crate::DaemonError;
use crate::hooks::DaemonHooks;
use crate::structured_log;
use crate::watcher::ProjectConfigWatcher;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ReconciliationScope {
    System,
    Project {
        id: ReconciliationScopeComponent,
    },
    Resource {
        name: ReconciliationScopeComponent,
        track: ReconciliationScopeComponent,
    },
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ReconciliationScopeComponent(String);

#[derive(Clone)]
pub struct ReconciliationQueue {
    inner: Arc<QueueInner>,
}

pub enum EnqueueResult {
    Queued(QueuedReconciliation),
    Coalesced(ReconciliationJob),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconciliationJob {
    request: QueueRequest,
    job_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum QueueRequest {
    Reconcile(ReconciliationScope),
    StartupSystem,
    UpdateSystem,
    RestartResource(ReconciliationScope),
}

impl QueueRequest {
    pub(crate) fn foreground(kind: &str, scope: &str) -> Result<Self, String> {
        match (kind, scope) {
            ("reconcile", _) => scope
                .parse()
                .map(Self::Reconcile)
                .map_err(|error| error.to_string()),
            ("update", "system") => Ok(Self::UpdateSystem),
            ("update", _) => Err(format!(
                "invalid update scope `{scope:.256}`; expected `system`"
            )),
            ("restart", _) => {
                if let Ok(resource) = scope.parse()
                    && matches!(&resource, ReconciliationScope::Resource { name, .. } if matches!(name.as_str(), "postgres" | "mysql" | "redis" | "mailpit" | "rustfs" | "php"))
                {
                    return Ok(Self::RestartResource(resource));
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
            Self::StartupSystem | Self::UpdateSystem => &ReconciliationScope::System,
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Reconcile(_) | Self::StartupSystem => "reconcile",
            Self::UpdateSystem => "update",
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

pub struct QueuedReconciliation {
    job: ReconciliationJob,
    inner: Arc<QueueInner>,
    abandon_on_drop: Option<Box<PvPaths>>,
    enqueued_at: Instant,
}

pub struct RunningReconciliation {
    reservation: QueuedReconciliation,
    started_at: Instant,
}

#[derive(Clone)]
pub struct ReconciliationDebouncer {
    delay: Duration,
    pending: Arc<Mutex<BTreeSet<ReconciliationScope>>>,
    handler: Arc<dyn Fn(ReconciliationScope) + Send + Sync>,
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

struct QueueInner {
    state: Mutex<QueueState>,
    notify: Notify,
    project_config_watcher: Option<ProjectConfigWatcher>,
    hooks: Option<DaemonHooks>,
}

#[derive(Debug, Default)]
struct QueueState {
    active: Option<ReconciliationJob>,
    queued: VecDeque<ReconciliationJob>,
    jobs_lock: Option<JobsLock>,
}

impl ReconciliationQueue {
    pub fn new() -> Self {
        Self::with_project_config_watcher(None, None)
    }

    /// A queue that has `watcher` re-read the linked Projects whenever it admits a job and
    /// whenever a job ends, since commands commit their changes before they request a job and
    /// system reconciliation links and unlinks discovered worktrees.
    pub(crate) fn watching_project_configs(
        watcher: ProjectConfigWatcher,
        hooks: DaemonHooks,
    ) -> Self {
        Self::with_project_config_watcher(Some(watcher), Some(hooks))
    }

    fn with_project_config_watcher(
        project_config_watcher: Option<ProjectConfigWatcher>,
        hooks: Option<DaemonHooks>,
    ) -> Self {
        Self {
            inner: Arc::new(QueueInner {
                state: Mutex::new(QueueState::default()),
                notify: Notify::new(),
                project_config_watcher,
                hooks,
            }),
        }
    }

    pub(crate) fn enqueue(
        &self,
        paths: &PvPaths,
        request: QueueRequest,
    ) -> Result<EnqueueResult, DaemonError> {
        self.enqueue_with(paths, request, |kind, scope| {
            let job = Database::open(paths)?.start_job(kind, scope)?;
            structured_log::job_started(paths, &job.id, kind, scope);
            Ok(job.id)
        })
    }

    pub(crate) fn enqueue_with(
        &self,
        paths: &PvPaths,
        request: QueueRequest,
        create_job_id: impl FnOnce(&str, &str) -> Result<String, DaemonError>,
    ) -> Result<EnqueueResult, DaemonError> {
        let mut state = lock_queue_state(&self.inner);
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
            EnqueueResult::Coalesced(job.clone())
        } else {
            if state.jobs_lock.is_none() {
                state.jobs_lock = Some(JobsLock::acquire(paths)?);
            }
            let job_id = create_job_id(request.kind(), &request.scope().to_string())
                .inspect_err(|_| release_jobs_lock_if_idle(&mut state))?;
            let job = ReconciliationJob { request, job_id };
            state.queued.push_back(job.clone());
            self.inner.notify.notify_waiters();
            EnqueueResult::Queued(QueuedReconciliation {
                job,
                inner: Arc::clone(&self.inner),
                abandon_on_drop: Some(Box::new(paths.clone())),
                enqueued_at: clock::now(),
            })
        };
        drop(state);
        reload_project_configs(&self.inner);
        Ok(result)
    }
}

impl Default for ReconciliationQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl QueuedReconciliation {
    pub async fn wait_for_turn(self) -> RunningReconciliation {
        let started_at = loop {
            let notified = self.inner.notify.notified();
            {
                let mut state = lock_queue_state(&self.inner);
                if state.active.is_none() && state.queued.front() == Some(&self.job) {
                    state.active = state.queued.pop_front();
                    break clock::now();
                }
            }
            notified.await;
        };
        RunningReconciliation {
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
        let mut state = lock_queue_state(&self.inner);
        let running = state.active.as_ref() == Some(&self.job);
        if running {
            state.active = None;
        } else {
            state.queued.retain(|queued| queued != &self.job);
        }
        release_jobs_lock_if_idle(&mut state);
        self.inner.notify.notify_waiters();
        drop(state);

        if let Some(paths) = &self.abandon_on_drop {
            self.job.abandon(paths);
        }
        if running {
            reload_project_configs(&self.inner);
        }
    }
}

impl RunningReconciliation {
    pub(crate) fn request(&self) -> &QueueRequest {
        &self.reservation.job.request
    }

    pub(crate) fn hooks(&self) -> Option<DaemonHooks> {
        self.reservation.inner.hooks.clone()
    }

    pub fn scope(&self) -> &ReconciliationScope {
        self.reservation.job.scope()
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
        self.reservation.abandon_on_drop = None;
    }
}

impl ReconciliationDebouncer {
    pub fn new(
        delay: Duration,
        handler: impl Fn(ReconciliationScope) + Send + Sync + 'static,
    ) -> Self {
        Self {
            delay,
            pending: Arc::default(),
            handler: Arc::new(handler),
        }
    }

    fn pending(&self) -> MutexGuard<'_, BTreeSet<ReconciliationScope>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn request(&self, scope: ReconciliationScope) {
        let mut pending = self.pending();
        // Only the first request in a burst schedules a flush.
        if pending.insert(scope) && pending.len() == 1 {
            let debouncer = self.clone();
            tokio::spawn(async move {
                clock::poll(debouncer.delay).await;
                let scopes = std::mem::take(&mut *debouncer.pending());
                for scope in scopes {
                    (debouncer.handler)(scope);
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
            QueueRequest::UpdateSystem => "Managed Resource update was abandoned before completion",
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

    pub fn scope(&self) -> &ReconciliationScope {
        self.request.scope()
    }

    pub fn job_id(&self) -> &str {
        &self.job_id
    }
}

impl ReconciliationScope {
    pub fn project(id: impl Into<String>) -> Result<Self, ReconciliationScopeParseError> {
        let id = id.into();
        let scope = format!("project:{id}");
        let id = ReconciliationScopeComponent::new(id, "id", &scope, 2)?;

        Ok(Self::Project { id })
    }

    pub fn resource(
        name: impl Into<String>,
        track: impl Into<String>,
    ) -> Result<Self, ReconciliationScopeParseError> {
        let name = name.into();
        let track = track.into();
        let scope = format!("resource:{name}:{track}");
        let name = ReconciliationScopeComponent::new(name, "name", &scope, 3)?;
        let track = ReconciliationScopeComponent::new(track, "track", &scope, 3)?;

        Ok(Self::Resource { name, track })
    }

    pub(crate) fn effective(&self) -> &Self {
        match self {
            Self::Resource { name, .. } if matches!(name.as_str(), "php" | "frankenphp") => {
                &Self::System
            }
            scope => scope,
        }
    }
}

impl ReconciliationScopeComponent {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn new(
        value: String,
        component: &'static str,
        scope: &str,
        expected_components: usize,
    ) -> Result<Self, ReconciliationScopeParseError> {
        if value.is_empty() {
            return Err(ReconciliationScopeParseError::EmptyComponent {
                scope: scope.to_string(),
                component,
            });
        }

        let actual_components = scope.split(':').count();
        if actual_components != expected_components {
            return Err(ReconciliationScopeParseError::InvalidComponentCount {
                scope: scope.to_string(),
                expected: expected_components,
                actual: actual_components,
            });
        }

        Ok(Self(value))
    }
}

impl fmt::Display for ReconciliationScopeComponent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl fmt::Display for ReconciliationScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System => formatter.write_str("system"),
            Self::Project { id } => write!(formatter, "project:{id}"),
            Self::Resource { name, track } => write!(formatter, "resource:{name}:{track}"),
        }
    }
}

impl FromStr for ReconciliationScope {
    type Err = ReconciliationScopeParseError;

    fn from_str(scope: &str) -> Result<Self, Self::Err> {
        let parts = scope.split(':').collect::<Vec<_>>();

        match parts.as_slice() {
            ["system"] => Ok(Self::System),
            ["project", id] => Self::project(*id),
            ["project", ..] => Err(ReconciliationScopeParseError::InvalidComponentCount {
                scope: scope.to_string(),
                expected: 2,
                actual: parts.len(),
            }),
            ["resource", name, track] => Self::resource(*name, *track),
            ["resource", ..] => Err(ReconciliationScopeParseError::InvalidComponentCount {
                scope: scope.to_string(),
                expected: 3,
                actual: parts.len(),
            }),
            _ => Err(ReconciliationScopeParseError::UnknownScope {
                scope: scope.to_string(),
            }),
        }
    }
}

fn reload_project_configs(inner: &QueueInner) {
    if let Some(watcher) = &inner.project_config_watcher {
        watcher.reload();
    }
}

fn release_jobs_lock_if_idle(state: &mut QueueState) {
    if state.active.is_none() && state.queued.is_empty() {
        state.jobs_lock = None;
    }
}

fn lock_queue_state(inner: &QueueInner) -> MutexGuard<'_, QueueState> {
    inner.state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use platform::clock::{self, Limit, real};
    use state::{Database, JobStatus, JobsLock, testing::test_home};

    use super::{
        EnqueueResult, QueueRequest, QueuedReconciliation, ReconciliationDebouncer,
        ReconciliationQueue, ReconciliationScope, ReconciliationScopeParseError,
    };

    #[tokio::test]
    async fn queue_runs_one_scope_at_a_time_and_coalesces_duplicates() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (_home, paths) = test_home()?;
        let queue = ReconciliationQueue::new();
        let system = || queue.enqueue(&paths, QueueRequest::Reconcile(ReconciliationScope::System));
        let active = queued(system()?)?.wait_for_turn().await;
        let trailing = queued(system()?)?;
        assert_ne!(active.job_id(), trailing.job_id());
        assert!(
            matches!(system()?, EnqueueResult::Coalesced(job) if job.job_id() == trailing.job_id())
        );

        let scope = ReconciliationScope::project("project_1")?;
        let project = queued(queue.enqueue(&paths, QueueRequest::Reconcile(scope.clone()))?)?;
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
        let project = queued(queue.enqueue(&paths, QueueRequest::Reconcile(scope.clone()))?)?;
        let running_id = running.job_id().to_owned();
        drop(running);
        assert_eq!(
            database.job(&running_id)?.unwrap().status,
            JobStatus::Failed
        );
        let running = real::timeout(Duration::from_secs(1), project.wait_for_turn()).await?;
        assert_eq!(running.scope(), &scope);
        running.finish();
        drop(JobsLock::acquire(&paths)?);
        Ok(())
    }

    #[tokio::test]
    async fn queue_coalesces_resource_scopes_with_the_same_effective_work() -> anyhow::Result<()> {
        let (_home, paths) = test_home()?;
        let queue = ReconciliationQueue::new();
        let first_scope = ReconciliationScope::resource("php", "8.4")?;
        let first = queued(queue.enqueue(&paths, QueueRequest::Reconcile(first_scope.clone()))?)?;
        let duplicate = queue.enqueue(
            &paths,
            QueueRequest::Reconcile(ReconciliationScope::resource("frankenphp", "8.4")?),
        )?;
        assert!(matches!(duplicate, EnqueueResult::Coalesced(job)
            if job.job_id() == first.job_id() && job.scope() == &first_scope));
        first.wait_for_turn().await.finish();
        Ok(())
    }

    #[tokio::test]
    async fn startup_update_and_reconciliation_are_distinct_system_jobs() -> anyhow::Result<()> {
        let (_home, paths) = test_home()?;
        let queue = ReconciliationQueue::new();
        let startup = queued(queue.enqueue(&paths, QueueRequest::StartupSystem)?)?;
        let update = queued(queue.enqueue(&paths, QueueRequest::UpdateSystem)?)?;
        assert!(
            matches!(queue.enqueue(&paths, QueueRequest::UpdateSystem)?, EnqueueResult::Coalesced(job) if job.job_id() == update.job_id())
        );
        let reconcile =
            queued(queue.enqueue(&paths, QueueRequest::Reconcile(ReconciliationScope::System))?)?;
        for waiting in [startup, update, reconcile] {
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
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let debouncer = ReconciliationDebouncer::new(Duration::from_millis(10), move |scope| {
            let _sent = sender.send(scope);
        });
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
    fn scope_parser_rejects_extra_or_missing_components_with_typed_errors() {
        assert!(matches!(
            "resource:mysql:8.4".parse::<ReconciliationScope>(),
            Ok(ReconciliationScope::Resource { name, track })
                if name.as_str() == "mysql" && track.as_str() == "8.4"
        ));
        assert!(matches!(
            "resource:mysql:8.4:extra".parse::<ReconciliationScope>(),
            Err(ReconciliationScopeParseError::InvalidComponentCount {
                scope,
                expected: 3,
                actual: 4,
            }) if scope == "resource:mysql:8.4:extra"
        ));
        assert!(matches!(
            "project:".parse::<ReconciliationScope>(),
            Err(ReconciliationScopeParseError::EmptyComponent {
                scope,
                component: "id",
            }) if scope == "project:"
        ));
        assert!(matches!(
            "unknown:scope".parse::<ReconciliationScope>(),
            Err(ReconciliationScopeParseError::UnknownScope { scope })
                if scope == "unknown:scope"
        ));
    }

    #[test]
    fn scope_constructors_reject_ambiguous_components() {
        assert!(matches!(
            ReconciliationScope::project(""),
            Err(ReconciliationScopeParseError::EmptyComponent {
                component: "id",
                ..
            })
        ));
        assert!(matches!(
            ReconciliationScope::project("project:one"),
            Err(ReconciliationScopeParseError::InvalidComponentCount { .. })
        ));
        assert!(matches!(
            ReconciliationScope::resource("mysql", "8.4:debug"),
            Err(ReconciliationScopeParseError::InvalidComponentCount { .. })
        ));
    }

    fn queued(result: EnqueueResult) -> anyhow::Result<QueuedReconciliation> {
        match result {
            EnqueueResult::Queued(queued) => Ok(queued),
            EnqueueResult::Coalesced(job) => Err(anyhow::anyhow!(
                "scope unexpectedly coalesced into {}",
                job.job_id()
            )),
        }
    }
}
