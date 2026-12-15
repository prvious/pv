use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::Utf8Path;
use config::ProjectConfigFile;
use futures_util::{StreamExt, stream};
use platform::clock::{self, Limit};
use state::{
    Database, ManagedResourceDesiredState, PortOwner, ProjectMode, ProjectRecord, PvPaths,
    RuntimeObservedStatus, RuntimeSubject,
};

use crate::DaemonError;
use crate::gateway::{gateway_readiness_check, worker_readiness_check};
use crate::hooks::DaemonHooks;
use crate::managed_resources::{ManagedResourceReadiness, RuntimeCatalog};
use crate::project_env::{project_tls_artifact_exists, project_tls_files_are_current};
use crate::reconciliation::ReconciliationScope;
use crate::supervisor;

pub(crate) const RUNTIME_HEALTH_INTERVAL: Duration = Duration::from_secs(30);
/// The daemon's wait until its next health scan: the 30 s interval, or a sooner recovery retry
/// under the same name.
pub const RUNTIME_HEALTH_SCAN: Limit = Limit::new("runtime health scan", RUNTIME_HEALTH_INTERVAL);
const HEALTHY_RESET_INTERVAL: Duration = Duration::from_secs(60);
const RUNTIME_HEALTH_PROBE_TIMEOUT: Limit =
    Limit::new("runtime health probe", Duration::from_secs(1));
const RUNTIME_HEALTH_SCAN_ERROR_RETRY_DELAY: Duration = Duration::from_secs(1);
const RUNTIME_HEALTH_PROBE_CONCURRENCY: usize = 4;
const RUNTIME_RECOVERY_EXHAUSTED: &str =
    "Runtime recovery exhausted after 3 attempts; waiting for a later health scan";
const RUNTIME_RECOVERY_RESTORED: &str = "Runtime recovered after 60 continuous healthy seconds";
const RUNTIME_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
];

#[derive(Default)]
pub(crate) struct RuntimeHealthScan {
    observations: Vec<RuntimeHealthObservation>,
    pub(crate) maintenance_scopes: Vec<ReconciliationScope>,
    pub(crate) errors: Vec<RuntimeHealthScanError>,
}

struct RuntimeHealthObservation {
    subject: RuntimeSubject,
    scopes: BTreeSet<ReconciliationScope>,
    healthy: bool,
}

pub(crate) struct RuntimeHealthScanError {
    pub(crate) subject: String,
    pub(crate) scope: String,
    pub(crate) error: String,
}

struct DesiredRuntimeProbe {
    subject: RuntimeSubject,
    scopes: BTreeSet<ReconciliationScope>,
    readiness: Result<Option<Box<ManagedResourceReadiness>>, String>,
}

/// Schedules three quick recovery attempts before returning to the periodic scan cadence.
#[derive(Default)]
pub(crate) struct RuntimeRecoveryBackoff {
    entries: BTreeMap<RuntimeSubject, RuntimeRecoveryEntry>,
}

struct RuntimeRecoveryEntry {
    attempts: usize,
    next_attempt: Instant,
    healthy_since: Option<Instant>,
}

impl RuntimeRecoveryBackoff {
    pub(crate) fn scopes_due(
        &mut self,
        now: Instant,
        scan: &RuntimeHealthScan,
    ) -> BTreeSet<ReconciliationScope> {
        let desired_subjects = scan
            .observations
            .iter()
            .map(|observation| observation.subject.clone())
            .collect::<BTreeSet<_>>();
        self.entries
            .retain(|subject, _entry| desired_subjects.contains(subject));

        let mut scopes = BTreeSet::new();
        for observation in &scan.observations {
            if observation.healthy {
                if let Some(entry) = self.entries.get_mut(&observation.subject) {
                    entry.healthy_since.get_or_insert(now);
                }
                continue;
            }

            let entry = self
                .entries
                .entry(observation.subject.clone())
                .or_insert_with(|| RuntimeRecoveryEntry::after_failure(now, 0));
            if entry.healthy_since.take().is_some() {
                entry.next_attempt = now + runtime_retry_delay(entry.attempts);
            }
            if now < entry.next_attempt {
                continue;
            }

            if let Some(scope) = observation.scopes.iter().next() {
                scopes.insert(scope.clone());
            }
        }

        scopes
    }

    /// Forgets backoff entries whose runtimes stayed healthy for the full reset interval,
    /// replacing a recorded recovery-exhaustion failure with a newer healthy observation.
    ///
    /// Entries stay in place when observed state cannot be refreshed, so a later scan
    /// retries the reset instead of leaving the stale failure current.
    pub(crate) fn record_healthy_resets(
        &mut self,
        paths: &PvPaths,
        scan: &RuntimeHealthScan,
        now: Instant,
    ) -> Result<(), DaemonError> {
        let mut reset_subjects = Vec::new();
        for observation in &scan.observations {
            if !observation.healthy {
                continue;
            }
            let Some(entry) = self.entries.get_mut(&observation.subject) else {
                continue;
            };
            let healthy_since = *entry.healthy_since.get_or_insert(now);
            if now.duration_since(healthy_since) >= HEALTHY_RESET_INTERVAL {
                reset_subjects.push(observation.subject.clone());
            }
        }
        if reset_subjects.is_empty() {
            return Ok(());
        }

        let mut database = Database::open(paths)?;
        let observed_states = database.runtime_observed_states()?;
        for subject in &reset_subjects {
            let exhausted = observed_states.iter().any(|observed| {
                observed.subject == *subject
                    && observed.status == RuntimeObservedStatus::Failed
                    && observed.message.as_deref() == Some(RUNTIME_RECOVERY_EXHAUSTED)
            });
            if exhausted {
                database.record_runtime_observed_snapshot(
                    subject.clone(),
                    RuntimeObservedStatus::Running,
                    Some(RUNTIME_RECOVERY_RESTORED),
                )?;
            }
        }
        for subject in reset_subjects {
            self.entries.remove(&subject);
        }

        Ok(())
    }

    pub(crate) fn record_accepted_recovery(
        &mut self,
        now: Instant,
        scan: &RuntimeHealthScan,
        scope: &ReconciliationScope,
    ) {
        for observation in &scan.observations {
            if observation.healthy || !observation.scopes.contains(scope) {
                continue;
            }
            if let Some(entry) = self.entries.get_mut(&observation.subject)
                && entry.next_attempt <= now
            {
                entry.attempts = entry
                    .attempts
                    .saturating_add(1)
                    .min(RUNTIME_RETRY_DELAYS.len());
                entry.next_attempt = now + runtime_retry_delay(entry.attempts);
            }
        }
    }

    pub(crate) fn record_exhausted_failures(
        &self,
        paths: &PvPaths,
        scan: &RuntimeHealthScan,
    ) -> Result<(), DaemonError> {
        let subjects = scan
            .observations
            .iter()
            .filter(|observation| !observation.healthy)
            .filter_map(|observation| {
                self.entries
                    .get(&observation.subject)
                    .filter(|entry| entry.attempts >= RUNTIME_RETRY_DELAYS.len())
                    .map(|_entry| observation.subject.clone())
            })
            .collect::<Vec<_>>();
        if subjects.is_empty() {
            return Ok(());
        }

        let mut database = Database::open(paths)?;
        let observed_states = database.runtime_observed_states()?;
        for subject in subjects {
            if observed_states.iter().any(|observed| {
                observed.subject == subject
                    && observed.status == RuntimeObservedStatus::Failed
                    && observed
                        .message
                        .as_ref()
                        .is_some_and(|message| !message.is_empty())
            }) {
                continue;
            }
            database.record_runtime_observed_snapshot(
                subject,
                RuntimeObservedStatus::Failed,
                Some(RUNTIME_RECOVERY_EXHAUSTED),
            )?;
        }

        Ok(())
    }

    pub(crate) fn next_scan_at(&self, now: Instant) -> Instant {
        let periodic = now + RUNTIME_HEALTH_INTERVAL;
        let overdue_retry = now + RUNTIME_HEALTH_SCAN_ERROR_RETRY_DELAY;
        self.entries.values().fold(periodic, |next, entry| {
            let entry_next = entry.healthy_since.map_or(entry.next_attempt, |healthy| {
                healthy + HEALTHY_RESET_INTERVAL
            });
            next.min(if entry_next <= now {
                overdue_retry
            } else {
                entry_next
            })
        })
    }
}

impl RuntimeRecoveryEntry {
    fn after_failure(now: Instant, attempts: usize) -> Self {
        Self {
            attempts,
            next_attempt: now + runtime_retry_delay(attempts),
            healthy_since: None,
        }
    }
}

fn runtime_retry_delay(attempts: usize) -> Duration {
    RUNTIME_RETRY_DELAYS
        .get(attempts)
        .copied()
        .unwrap_or(RUNTIME_HEALTH_INTERVAL)
}

/// Probes every desired runtime once. The Gateway answers on `gateway_ports`, its HTTP and HTTPS
/// listeners.
pub(crate) async fn scan_runtime_health(
    paths: PvPaths,
    runtime_catalog: Arc<RuntimeCatalog>,
    hooks: Option<DaemonHooks>,
    gateway_ports: (u16, u16),
) -> Result<RuntimeHealthScan, DaemonError> {
    let (probes, mut scan) = tokio::task::spawn_blocking(move || {
        collect_runtime_health_probes(&paths, &runtime_catalog, hooks.as_ref(), gateway_ports)
    })
    .await??;
    scan.observations.reserve(probes.len());
    let mut inspected = stream::iter(probes)
        .map(inspect_runtime_probe)
        .buffer_unordered(RUNTIME_HEALTH_PROBE_CONCURRENCY);
    while let Some((observation, error)) = inspected.next().await {
        scan.errors.extend(error);
        scan.observations.push(observation);
    }
    scan.observations
        .sort_by(|left, right| left.subject.cmp(&right.subject));
    Ok(scan)
}

fn collect_runtime_health_probes(
    paths: &PvPaths,
    runtime_catalog: &RuntimeCatalog,
    hooks: Option<&DaemonHooks>,
    (gateway_http_port, gateway_https_port): (u16, u16),
) -> Result<(Vec<DesiredRuntimeProbe>, RuntimeHealthScan), DaemonError> {
    let Some(database) = Database::open_read_only(paths)? else {
        return Ok(Default::default());
    };
    let assignments = database.assigned_ports()?;
    let tracks = database.managed_resource_tracks()?;
    let mut probes = Vec::new();

    if let Some(caddy) = tracks
        .iter()
        .find(|track| track.resource_name == "caddy" && track.track == "2" && track.is_installed())
    {
        let readiness = gateway_readiness_check(
            gateway_http_port,
            gateway_https_port,
            &paths.ca_certificate(),
        );
        let scope = ReconciliationScope::resource("caddy", "2")?;
        probes.push(DesiredRuntimeProbe {
            subject: RuntimeSubject::Gateway,
            scopes: BTreeSet::from([scope]),
            readiness: recorded_readiness(
                paths,
                &paths.gateway_runtime_metadata(),
                caddy.current_artifact_path.as_deref(),
                true,
                Ok(Some(readiness.into())),
            ),
        });
    }

    let mut projects_by_runtime = BTreeMap::<String, (&str, BTreeSet<_>)>::new();
    let held_project_ids = database.held_project_ids()?;
    let projects = database.projects()?;
    for project in &projects {
        if project.mode == ProjectMode::Served
            && project.proxy_port.is_none()
            && !held_project_ids.contains(&project.id)
            && let Some(track) = &project.php_runtime.track
        {
            let runtime_key =
                state::php_runtime_key(track, &project.php_runtime.loaded_extensions)?;
            projects_by_runtime
                .entry(runtime_key)
                .or_insert_with(|| (track, BTreeSet::new()))
                .1
                .insert(ReconciliationScope::project(&project.id)?);
        }
    }
    for (runtime_key, (php_track, scopes)) in projects_by_runtime {
        // A desired worker without a completed FrankenPHP artifact cannot be repaired by
        // targeted Project reconciliation, so health recovery must not keep retrying it.
        // Existing installation failure diagnostics stay authoritative until an explicit
        // installing path records the artifact.
        let Some(artifact_root) = tracks
            .iter()
            .find(|track| {
                track.resource_name == "frankenphp"
                    && track.track == php_track
                    && track.desired_state == ManagedResourceDesiredState::Installed
            })
            .and_then(|track| track.current_artifact_path.as_deref())
        else {
            continue;
        };
        let port = assignments
            .iter()
            .find_map(|assignment| match &assignment.owner {
                PortOwner::PhpWorker { php_runtime_key } if php_runtime_key == &runtime_key => {
                    Some(assignment.port)
                }
                _ => None,
            });
        probes.push(DesiredRuntimeProbe {
            subject: RuntimeSubject::php_worker(&runtime_key),
            scopes,
            readiness: recorded_readiness(
                paths,
                &paths.worker_runtime_metadata(&runtime_key),
                Some(artifact_root),
                true,
                Ok(port.map(|port| worker_readiness_check(port).into())),
            ),
        });
    }

    for track in tracks {
        if track.desired_state != ManagedResourceDesiredState::Installed
            || track.usage_count <= 0
            || !runtime_catalog.has_adapter(&track.resource_name)
        {
            continue;
        }
        let readiness = recorded_readiness(
            paths,
            &paths.resource_runtime_metadata(&track.resource_name, &track.track),
            track.current_artifact_path.as_deref(),
            false,
            runtime_catalog.persisted_health_probe(paths, &track, &assignments),
        );
        let scope = ReconciliationScope::resource(&track.resource_name, &track.track)?;
        probes.push(DesiredRuntimeProbe {
            subject: RuntimeSubject::resource(track.resource_name, track.track),
            scopes: BTreeSet::from([scope]),
            readiness,
        });
    }
    probes.sort_by(|left, right| left.subject.cmp(&right.subject));

    let mut scan =
        collect_project_tls_health(paths, &projects).unwrap_or_else(|error| RuntimeHealthScan {
            errors: vec![RuntimeHealthScanError {
                subject: "project_tls".to_owned(),
                scope: "projects".to_owned(),
                error: error.to_string(),
            }],
            ..Default::default()
        });
    // System reconciliation writes discovery observations and applies changes. A change that failed
    // in the last discovery run waits for something it depends on to change, or for another run.
    match crate::worktrees::plan_worktree_changes(&database, hooks) {
        Ok(plan) => {
            if !plan.discovery_updates.is_empty()
                || plan.changes.iter().any(|change| {
                    !hooks.is_some_and(|hooks| {
                        hooks.worktree_change_failed(&crate::worktrees::change_attempt(change))
                    })
                })
            {
                scan.maintenance_scopes.push(ReconciliationScope::System);
            }
            scan.errors
                .extend(plan.source_errors.into_iter().map(|(project_id, error)| {
                    RuntimeHealthScanError {
                        subject: "worktrees".to_owned(),
                        scope: format!("project:{project_id}"),
                        error: error.to_string(),
                    }
                }));
        }
        Err(error) => scan.errors.push(RuntimeHealthScanError {
            subject: "worktrees".to_owned(),
            scope: "system".to_owned(),
            error: error.to_string(),
        }),
    }

    Ok((probes, scan))
}

pub(crate) fn collect_project_tls_health(
    paths: &PvPaths,
    projects: &[ProjectRecord],
) -> Result<RuntimeHealthScan, DaemonError> {
    let ca_certificate_pem = state::fs::read_to_string(&paths.ca_certificate())?;
    // Do not enqueue renewal work that cannot read the signing key.
    state::fs::read_to_string(&paths.ca_private_key())?;
    let mut scan = RuntimeHealthScan::default();
    for project in projects {
        if project.mode == ProjectMode::ResourceOnly {
            continue;
        }
        let scope = ReconciliationScope::project(&project.id)?;
        let uses_tls = match ProjectConfigFile::read_from_root(&project.path) {
            Ok(file) => Ok(file.config.uses_tls_placeholders()),
            Err(_) => project_tls_artifact_exists(paths, project),
        };
        match uses_tls.and_then(|used| {
            Ok(used && !project_tls_files_are_current(paths, project, &ca_certificate_pem)?)
        }) {
            Ok(true) => scan.maintenance_scopes.push(scope),
            Ok(false) => {}
            Err(error) => scan.errors.push(RuntimeHealthScanError {
                subject: format!("project_tls:{}", project.id),
                scope: scope.to_string(),
                error: error.to_string(),
            }),
        }
    }
    scan.maintenance_scopes.sort();
    scan.maintenance_scopes.dedup();
    Ok(scan)
}

/// Keep ownership errors ahead of readiness errors. A stale runtime still
/// needs reconciliation, but probing it cannot establish readiness.
fn recorded_readiness(
    paths: &PvPaths,
    metadata_path: &Utf8Path,
    artifact_root: Option<&Utf8Path>,
    requires_applied_config: bool,
    readiness: Result<Option<ManagedResourceReadiness>, DaemonError>,
) -> Result<Option<Box<ManagedResourceReadiness>>, String> {
    let current = if let Some(root) = artifact_root
        && let Some(runtime) =
            supervisor::adopt_recorded(paths, metadata_path).map_err(|error| error.to_string())?
    {
        runtime.uses_current_artifact(root)
            && (!requires_applied_config || runtime.has_applied_desired_config())
    } else {
        false
    };
    readiness
        .map(|check| check.filter(|_| current).map(Box::new))
        .map_err(|error| error.to_string())
}

async fn inspect_runtime_probe(
    probe: DesiredRuntimeProbe,
) -> (RuntimeHealthObservation, Option<RuntimeHealthScanError>) {
    let (healthy, probe_error) = match probe.readiness {
        Err(error) => (false, Some(error)),
        Ok(None) => (false, None),
        Ok(Some(readiness)) => {
            match clock::timeout(&RUNTIME_HEALTH_PROBE_TIMEOUT, readiness.probe_once()).await {
                Ok(Ok(())) => (true, None),
                Ok(Err(error)) => (false, Some(error.to_string())),
                Err(error) => (false, Some(error.to_string())),
            }
        }
    };
    let error = probe_error.map(|error| RuntimeHealthScanError {
        subject: format!("{:?}", probe.subject),
        scope: probe
            .scopes
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(","),
        error,
    });

    (
        RuntimeHealthObservation {
            subject: probe.subject,
            scopes: probe.scopes,
            healthy,
        },
        error,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io;
    use std::net::TcpListener as StdTcpListener;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::anyhow;
    use camino::{Utf8Path, Utf8PathBuf};
    use platform::clock::{self, real};
    use pv_fake::Persona;
    use state::testing::{project_input, test_home};
    use state::{Database, ManagedResourceDesiredState, PortRequest, ResourceTrack};
    use state::{
        PvPaths,
        RuntimeObservedStatus::{Failed, Running},
        RuntimeSubject,
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::{
        DesiredRuntimeProbe, HEALTHY_RESET_INTERVAL, RUNTIME_HEALTH_INTERVAL,
        RUNTIME_HEALTH_PROBE_TIMEOUT, RUNTIME_RETRY_DELAYS, RuntimeHealthObservation,
        RuntimeHealthScan, RuntimeRecoveryBackoff, RuntimeRecoveryEntry, inspect_runtime_probe,
    };
    use super::{RUNTIME_RECOVERY_EXHAUSTED, RUNTIME_RECOVERY_RESTORED, scan_runtime_health};
    use crate::ReconciliationScope;
    use crate::gateway_config::worker_health_response;
    use crate::managed_resources::{ManagedResourceReadiness, RuntimeCatalog};
    use crate::test_host::test_gateway_listeners;
    use crate::{ProcessSpec, supervisor};

    fn scan(healthy: bool) -> anyhow::Result<RuntimeHealthScan> {
        Ok(RuntimeHealthScan {
            observations: vec![RuntimeHealthObservation {
                subject: RuntimeSubject::resource("redis", "8.2"),
                scopes: BTreeSet::from([ReconciliationScope::resource("redis", "8.2")?]),
                healthy,
            }],
            ..Default::default()
        })
    }

    fn accept_due(
        backoff: &mut RuntimeRecoveryBackoff,
        now: Instant,
        scan: &RuntimeHealthScan,
    ) -> BTreeSet<ReconciliationScope> {
        let scopes = backoff.scopes_due(now, scan);
        for scope in &scopes {
            backoff.record_accepted_recovery(now, scan, scope);
        }

        scopes
    }

    #[test]
    fn backoff_retries_at_one_five_and_fifteen_seconds_then_waits_for_later_tick()
    -> anyhow::Result<()> {
        let mut backoff = RuntimeRecoveryBackoff::default();
        let mut now = clock::now();
        assert_eq!(backoff.next_scan_at(now), now + RUNTIME_HEALTH_INTERVAL);
        let failed = scan(false)?;
        assert!(backoff.scopes_due(now, &failed).is_empty());
        assert_eq!(backoff.next_scan_at(now), now + Duration::from_secs(1));

        for delay in [1, 5, 15] {
            now += Duration::from_secs(delay) - Duration::from_millis(1);
            assert!(backoff.scopes_due(now, &failed).is_empty());
            now += Duration::from_millis(1);
            assert_eq!(accept_due(&mut backoff, now, &failed).len(), 1);
        }
        assert_eq!(backoff.next_scan_at(now), now + RUNTIME_HEALTH_INTERVAL);

        now += RUNTIME_HEALTH_INTERVAL;
        assert_eq!(accept_due(&mut backoff, now, &failed).len(), 1);
        assert_eq!(backoff.next_scan_at(now), now + RUNTIME_HEALTH_INTERVAL);

        Ok(())
    }

    #[test]
    fn backoff_resets_only_after_sixty_continuously_healthy_seconds() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        let failed = scan(false)?;
        let healthy = scan(true)?;
        for (attempts, healthy_for, next_delay) in [(1, 59, 5), (1, 60, 1), (3, 30, 30), (3, 60, 1)]
        {
            let mut backoff = RuntimeRecoveryBackoff::default();
            let mut now = clock::now();
            backoff.scopes_due(now, &failed);
            for delay in RUNTIME_RETRY_DELAYS.into_iter().take(attempts) {
                now += delay;
                assert_eq!(accept_due(&mut backoff, now, &failed).len(), 1);
            }
            backoff.scopes_due(now, &healthy);
            now += Duration::from_secs(healthy_for);
            backoff.record_healthy_resets(&paths, &healthy, now)?;
            assert!(backoff.scopes_due(now, &failed).is_empty());
            assert_eq!(
                backoff.next_scan_at(now),
                now + Duration::from_secs(next_delay)
            );
        }
        Ok(())
    }

    #[test]
    fn another_runtime_retry_does_not_rearm_exhausted_backoff() -> anyhow::Result<()> {
        let redis_subject = RuntimeSubject::resource("redis", "8.2");
        let mut scan = scan(false)?;
        scan.observations.push(RuntimeHealthObservation {
            subject: RuntimeSubject::Gateway,
            scopes: BTreeSet::from([ReconciliationScope::resource("caddy", "2")?]),
            healthy: false,
        });
        let mut backoff = RuntimeRecoveryBackoff::default();
        let detected_at = clock::now();
        backoff.entries.insert(
            redis_subject.clone(),
            RuntimeRecoveryEntry::after_failure(detected_at, RUNTIME_RETRY_DELAYS.len()),
        );
        backoff.entries.insert(
            RuntimeSubject::Gateway,
            RuntimeRecoveryEntry::after_failure(detected_at, 0),
        );

        let now = detected_at + Duration::from_secs(1);
        let scopes = accept_due(&mut backoff, now, &scan);

        assert_eq!(
            scopes,
            BTreeSet::from([ReconciliationScope::resource("caddy", "2")?])
        );
        let exhausted = &backoff.entries[&redis_subject];
        assert_eq!(exhausted.attempts, RUNTIME_RETRY_DELAYS.len());
        assert_eq!(
            exhausted.next_attempt,
            detected_at + RUNTIME_HEALTH_INTERVAL
        );

        Ok(())
    }

    #[test]
    fn recovery_records_and_retracts_only_its_own_failure() -> anyhow::Result<()> {
        let diagnostic =
            "Cannot prove Postgres stopped. Restart your computer, then run `pv setup`.";
        let failed = scan(false)?;
        let healthy = scan(true)?;
        let subject = &failed.observations[0].subject;
        for (status, message, expected) in [
            (Running, "runtime was ready", RUNTIME_RECOVERY_EXHAUSTED),
            (Failed, "", RUNTIME_RECOVERY_EXHAUSTED),
            (Failed, diagnostic, diagnostic),
        ] {
            let (_tempdir, paths) = test_home()?;
            let mut database = Database::open(&paths)?;
            database.record_runtime_observed_snapshot(subject.clone(), status, Some(message))?;
            let mut backoff = RuntimeRecoveryBackoff::default();
            let mut now = clock::now();
            for delay in RUNTIME_RETRY_DELAYS {
                backoff.scopes_due(now, &failed);
                now += delay;
                accept_due(&mut backoff, now, &failed);
            }
            for _ in 0..2 {
                backoff.record_exhausted_failures(&paths, &failed)?;
                let observed = database.runtime_observed_states()?;
                assert_eq!(observed.len(), 1);
                assert_eq!(&observed[0].subject, subject);
                assert_eq!(observed[0].status, Failed);
                assert_eq!(observed[0].message.as_deref(), Some(expected));
            }
            backoff.record_healthy_resets(&paths, &healthy, now)?;
            now += HEALTHY_RESET_INTERVAL;
            backoff.record_healthy_resets(&paths, &healthy, now)?;
            let observed = database.runtime_observed_states()?;
            let (status, message) = if expected == diagnostic {
                (Failed, diagnostic)
            } else {
                (Running, RUNTIME_RECOVERY_RESTORED)
            };
            assert_eq!(observed[0].status, status);
            assert_eq!(observed[0].message.as_deref(), Some(message));
            assert_eq!(backoff.next_scan_at(now), now + RUNTIME_HEALTH_INTERVAL);
        }
        Ok(())
    }

    #[test]
    fn scan_errors_preserve_retry_deadlines_without_consuming_attempts() -> anyhow::Result<()> {
        let mut backoff = RuntimeRecoveryBackoff::default();
        let detected_at = clock::now();
        backoff.scopes_due(detected_at, &scan(false)?);

        let before_deadline = detected_at + Duration::from_millis(500);
        assert_eq!(
            backoff.next_scan_at(before_deadline),
            detected_at + Duration::from_secs(1)
        );

        let after_deadline = detected_at + Duration::from_secs(2);
        let retry_at = after_deadline + Duration::from_secs(1);
        assert_eq!(backoff.next_scan_at(after_deadline), retry_at);
        backoff.entries.insert(
            RuntimeSubject::Gateway,
            RuntimeRecoveryEntry::after_failure(after_deadline - Duration::from_millis(500), 0),
        );
        assert_eq!(
            backoff.next_scan_at(after_deadline),
            after_deadline + Duration::from_millis(500)
        );
        assert_eq!(accept_due(&mut backoff, retry_at, &scan(false)?).len(), 1);
        assert_eq!(
            backoff.next_scan_at(retry_at),
            retry_at + Duration::from_secs(5)
        );

        Ok(())
    }

    #[test]
    fn retry_attempt_advances_only_after_accepted_dispatch() -> anyhow::Result<()> {
        let mut backoff = RuntimeRecoveryBackoff::default();
        let scan = scan(false)?;
        let detected_at = clock::now();
        assert!(backoff.scopes_due(detected_at, &scan).is_empty());

        let due_at = detected_at + Duration::from_secs(1);
        let due_scopes = backoff.scopes_due(due_at, &scan);
        assert_eq!(due_scopes.len(), 1);
        assert_eq!(backoff.scopes_due(due_at, &scan), due_scopes);
        assert_eq!(
            backoff.next_scan_at(due_at),
            due_at + Duration::from_secs(1)
        );

        let accepted_at = due_at + Duration::from_secs(1);
        assert_eq!(accept_due(&mut backoff, accepted_at, &scan), due_scopes);
        assert!(backoff.scopes_due(accepted_at, &scan).is_empty());
        assert_eq!(
            backoff.next_scan_at(accepted_at),
            accepted_at + Duration::from_secs(5)
        );

        Ok(())
    }

    #[tokio::test]
    async fn runtime_probe_preserves_readiness_errors_and_timeouts() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let failed_readiness = ManagedResourceReadiness::async_check("failure", || {
            Box::pin(async {
                Err(crate::DaemonError::Io(io::Error::other(
                    "readiness probe failed",
                )))
            })
        });
        let (observation, failure) = inspect_runtime_probe(DesiredRuntimeProbe {
            subject: RuntimeSubject::resource("redis", "8.2"),
            scopes: BTreeSet::from([ReconciliationScope::resource("redis", "8.2")?]),
            readiness: Ok(Some(Box::new(failed_readiness))),
        })
        .await;
        assert!(!observation.healthy);
        let failure = failure.unwrap();
        assert_eq!(failure.scope, "resource:redis:8.2");
        assert_eq!(failure.error, "I/O error: readiness probe failed");

        let stalled_readiness =
            ManagedResourceReadiness::async_check("stalled", || Box::pin(std::future::pending()));
        let stalled_probe = DesiredRuntimeProbe {
            subject: RuntimeSubject::resource("postgres", "18"),
            scopes: BTreeSet::from([ReconciliationScope::resource("postgres", "18")?]),
            readiness: Ok(Some(Box::new(stalled_readiness))),
        };
        let ((observation, timeout), advanced) = tokio::join!(
            inspect_runtime_probe(stalled_probe),
            clock.advance_when_waiting(&RUNTIME_HEALTH_PROBE_TIMEOUT),
        );
        advanced?;
        assert!(!observation.healthy);
        let timeout = timeout.unwrap();
        assert_eq!(timeout.scope, "resource:postgres:18");
        assert_eq!(timeout.error, "deadline has elapsed");
        Ok(())
    }

    async fn scan_read_only(paths: &PvPaths) -> anyhow::Result<RuntimeHealthScan> {
        let gateway_listeners = test_gateway_listeners()?;
        let database = Database::open(paths)?;
        let projects = database.projects()?;
        let tracks = database.managed_resource_tracks()?;
        let ports = database.assigned_ports()?;
        let states = database.runtime_observed_states()?;
        let jobs = database.recent_jobs()?;

        let scan = scan_runtime_health(
            paths.clone(),
            Arc::new(RuntimeCatalog::production()?),
            None,
            gateway_listeners.source().ports(),
        )
        .await?;
        assert_eq!(database.projects()?, projects);
        assert_eq!(database.managed_resource_tracks()?, tracks);
        assert_eq!(database.assigned_ports()?, ports);
        assert_eq!(database.runtime_observed_states()?, states);
        assert_eq!(database.recent_jobs()?, jobs);
        Ok(scan)
    }

    #[tokio::test]
    async fn scanner_requires_complete_artifacts_and_only_probes_caddy_two() -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        state::fs::write_sensitive_file(&paths.ca_certificate(), "unused certificate")?;
        state::fs::write_sensitive_file(&paths.ca_private_key(), "unused private key")?;
        let mut database = Database::open(&paths)?;
        link_runtime_project(&mut database, tempdir.path(), "health", "8.4")?;
        for (resource, track) in [("caddy", "1"), ("caddy", "2"), ("frankenphp", "8.4")] {
            database.record_managed_resource_track_desired(
                resource,
                track,
                ManagedResourceDesiredState::Installed,
            )?;
        }
        // Having the wrong track installed can't make an incomplete gateway ready.
        database.record_managed_resource_track_installed(
            "caddy",
            "1",
            "1.0.0-pv1",
            &paths.resources().join("caddy/1"),
        )?;
        assert!(scan_read_only(&paths).await?.observations.is_empty());
        database.record_managed_resource_track_installed(
            "caddy",
            "2",
            "2.0.0-pv1",
            &paths.resources().join("caddy/2"),
        )?;
        let scan = scan_read_only(&paths).await?;
        assert_eq!(scan.observations.len(), 1);
        assert_eq!(scan.observations[0].subject, RuntimeSubject::Gateway);
        assert_eq!(
            scan.observations[0].scopes,
            BTreeSet::from([ReconciliationScope::resource("caddy", "2")?])
        );

        Ok(())
    }

    #[tokio::test]
    async fn scanner_reports_workers_without_assigning_missing_ports() -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        let mut database = Database::open(&paths)?;
        let id = link_runtime_project(&mut database, tempdir.path(), "health", "8.4")?;
        database.record_managed_resource_track_installed(
            "frankenphp",
            "8.4",
            "8.4.0-pv1",
            &tempdir.path().join("frankenphp-8.4"),
        )?;
        assert!(database.assigned_ports()?.is_empty());
        let scan = scan_read_only(&paths).await?;
        assert_eq!(scan.observations.len(), 1);
        let worker = &scan.observations[0];
        assert_eq!(worker.subject, RuntimeSubject::php_worker("8.4"));
        assert_eq!(
            worker.scopes,
            BTreeSet::from([ReconciliationScope::project(id)?])
        );
        assert!(!worker.healthy);
        // A missing CA must not prevent worker inspection.
        assert_eq!(scan.errors.len(), 1);
        assert_eq!(scan.errors[0].subject, "project_tls");
        Ok(())
    }

    #[tokio::test]
    async fn killed_shared_worker_selects_one_project_scope() -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        state::fs::write_sensitive_file(&paths.ca_certificate(), "unused certificate")?;
        state::fs::write_sensitive_file(&paths.ca_private_key(), "unused private key")?;
        let mut database = Database::open(&paths)?;
        let killed_project_id =
            link_runtime_project(&mut database, tempdir.path(), "killed", "8.3")?;
        let shared_project_path = tempdir.path().join("shared-invalid");
        let shared_project_id =
            link_runtime_project(&mut database, tempdir.path(), "shared-invalid", "8.3")?;
        state::fs::write_sensitive_file(&shared_project_path.join("pv.yml"), "php: [\n")?;
        let healthy_project_id =
            link_runtime_project(&mut database, tempdir.path(), "healthy", "8.4")?;
        let killed_runtime = prepare_worker_artifact(&mut database, tempdir.path(), "8.3")?;
        let healthy_runtime = prepare_worker_artifact(&mut database, tempdir.path(), "8.4")?;
        let _killed_listener = assign_php_worker_listener(&mut database, "8.3")?;
        let _healthy_listener = assign_php_worker_listener(&mut database, "8.4")?;
        drop(database);
        pv_fake::install_monitor(&paths)?;
        let killed_spec = worker_process_spec(&paths, &killed_runtime, "8.3");
        let healthy_spec = worker_process_spec(&paths, &healthy_runtime, "8.4");
        let killed_process = supervisor::start(&paths, killed_spec.clone()).await?;
        let healthy_process = supervisor::start(&paths, healthy_spec.clone()).await?;
        record_applied_fixture_config(&paths, &killed_spec, "sha256:v1:killed").await?;
        record_applied_fixture_config(&paths, &healthy_spec, "sha256:v1:healthy").await?;
        killed_process.stop(Duration::from_secs(1)).await?;

        let scan_result = scan_read_only(&paths).await;
        let cleanup_result = healthy_process.stop(Duration::from_secs(1)).await;
        let scan = scan_result?;
        cleanup_result?;
        let mut backoff = RuntimeRecoveryBackoff::default();
        let detected_at = clock::now();
        assert!(backoff.scopes_due(detected_at, &scan).is_empty());
        let scopes = backoff.scopes_due(detected_at + Duration::from_secs(1), &scan);

        assert_eq!(scopes.len(), 1);
        assert!(
            scopes.contains(&ReconciliationScope::project(killed_project_id)?)
                || scopes.contains(&ReconciliationScope::project(shared_project_id)?)
        );
        assert!(!scopes.contains(&ReconciliationScope::project(healthy_project_id)?));

        Ok(())
    }

    #[tokio::test]
    async fn scanner_rejects_replacement_required_and_stale_worker_artifacts() -> anyhow::Result<()>
    {
        let (tempdir, paths) = test_home()?;
        state::fs::write_sensitive_file(&paths.ca_certificate(), "unused certificate")?;
        state::fs::write_sensitive_file(&paths.ca_private_key(), "unused private key")?;
        let mut database = Database::open(&paths)?;
        link_runtime_project(&mut database, tempdir.path(), "project", "8.4")?;
        let runtime = prepare_worker_artifact(&mut database, tempdir.path(), "8.4")?;
        let _listener = assign_php_worker_listener(&mut database, "8.4")?;
        drop(database);
        pv_fake::install_monitor(&paths)?;
        let spec = worker_process_spec(&paths, &runtime, "8.4");
        let process = supervisor::start(&paths, spec.clone()).await?;
        let unrecorded_scan = scan_read_only(&paths).await?;
        record_applied_fixture_config(&paths, &spec, "sha256:v1:applied").await?;
        supervisor::mark_replacement_required(&paths, &spec, "sha256:v1:staged")?;

        let replacement_scan = scan_read_only(&paths).await?;
        supervisor::record_restored_config(&paths, &spec, "sha256:v1:applied")?;
        let unapplied_scan = scan_read_only(&paths).await?;
        record_applied_fixture_config(&paths, &spec, "sha256:v1:staged").await?;
        let mut database = Database::open(&paths)?;
        let new_artifact_root = tempdir.path().join("frankenphp-8.4-new");
        database.record_managed_resource_track_installed(
            "frankenphp",
            "8.4",
            "8.4.1-pv1",
            &new_artifact_root,
        )?;
        drop(database);
        let stale_scan_result = scan_read_only(&paths).await;
        let cleanup_result = process.stop(Duration::from_secs(1)).await;
        let stale_scan = stale_scan_result?;
        cleanup_result?;

        for scan in [
            unrecorded_scan,
            replacement_scan,
            unapplied_scan,
            stale_scan,
        ] {
            assert_eq!(scan.observations.len(), 1);
            assert_eq!(
                scan.observations[0].subject,
                RuntimeSubject::php_worker("8.4")
            );
            assert!(!scan.observations[0].healthy);
        }

        Ok(())
    }

    #[tokio::test]
    async fn managed_resource_scan_does_not_prepare_or_write_runtime_files() -> anyhow::Result<()> {
        let (tempdir, paths) = test_home()?;
        state::fs::write_sensitive_file(&paths.ca_certificate(), "unused certificate")?;
        state::fs::write_sensitive_file(&paths.ca_private_key(), "unused private key")?;
        let mut database = Database::open(&paths)?;
        let project_id =
            link_runtime_project(&mut database, tempdir.path(), "redis-project", "8.4")?;
        database.replace_project_managed_resources(
            &project_id,
            &[ResourceTrack::new("redis", "8.2")],
        )?;
        database.record_managed_resource_track_installed(
            "redis",
            "8.2",
            "8.2.0-pv1",
            &paths.resources().join("redis/8.2/releases/8.2.0-pv1"),
        )?;
        database.assign_port(
            PortRequest::resource("redis", "8.2", "default", 45_000).with_fallback(45_000..=48_999),
            loopback_port_available,
        )?;
        let config_path = paths.resource_runtime_config("redis", "8.2");
        let data_dir = paths.resource_data_dir("redis", "8.2");

        let scan = scan_read_only(&paths).await?;

        assert_eq!(scan.observations.len(), 1);
        assert_eq!(
            scan.observations[0].subject,
            RuntimeSubject::resource("redis", "8.2")
        );
        assert_eq!(
            scan.observations[0].scopes,
            BTreeSet::from([ReconciliationScope::resource("redis", "8.2")?])
        );
        assert!(!scan.observations[0].healthy);
        assert!(!state::fs::path_entry_exists(&config_path)?);
        assert!(!state::fs::path_entry_exists(&data_dir)?);
        Ok(())
    }

    fn link_runtime_project(
        database: &mut Database,
        root: &Utf8Path,
        directory: &str,
        php_track: &str,
    ) -> anyhow::Result<String> {
        let project_path = root.join(directory);
        let config_path = project_path.join("pv.yml");
        state::fs::write_sensitive_file(&config_path, &format!("php: \"{php_track}\"\n"))?;
        let project = database
            .link_project(project_input(
                &project_path,
                &format!("{directory}.test"),
                Some(php_track),
            ))?
            .project;

        Ok(project.id)
    }

    fn loopback_port_available(port: u16) -> bool {
        StdTcpListener::bind(("127.0.0.1", port)).is_ok()
    }

    /// Holds the assigned PHP worker port and answers its health route, as a running worker does.
    fn assign_php_worker_listener(
        database: &mut Database,
        php_track: &str,
    ) -> anyhow::Result<tokio::task::JoinHandle<()>> {
        let port = pv_fake::port()?;
        let assignment =
            database.assign_port(PortRequest::php_worker(php_track, port), |_port| true)?;
        let listener = StdTcpListener::bind(("127.0.0.1", assignment.port))?;
        let body = worker_health_response(listener.local_addr()?.port());
        listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(listener)?;

        Ok(tokio::spawn(async move {
            while let Ok((mut stream, _address)) = listener.accept().await {
                let mut request = [0_u8; 1024];
                let _read = stream.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _write = stream.write_all(response.as_bytes()).await;
            }
        }))
    }

    async fn record_applied_fixture_config(
        paths: &PvPaths,
        spec: &ProcessSpec,
        fingerprint: &str,
    ) -> anyhow::Result<()> {
        let deadline = real::now() + Duration::from_secs(5);
        loop {
            if supervisor::record_applied_config(paths, spec, fingerprint)? {
                return Ok(());
            }
            if real::now() >= deadline {
                return Err(anyhow!(
                    "runtime {} did not remain owned while recording applied config",
                    spec.name
                ));
            }
            clock::poll(Duration::from_millis(10)).await;
        }
    }

    fn prepare_worker_artifact(
        database: &mut Database,
        root: &Utf8Path,
        php_track: &str,
    ) -> anyhow::Result<Utf8PathBuf> {
        let artifact_root = root.join(format!("frankenphp-{php_track}"));
        let runtime = artifact_root.join("bin/frankenphp");
        pv_fake::install(&runtime, Persona::LongRunning)?;
        database.record_managed_resource_track_installed(
            "frankenphp",
            php_track,
            &format!("{php_track}.0-pv1"),
            &artifact_root,
        )?;

        Ok(runtime)
    }

    fn worker_process_spec(paths: &PvPaths, runtime: &Utf8Path, php_track: &str) -> ProcessSpec {
        ProcessSpec {
            name: format!("php-worker-{php_track}"),
            command: Utf8PathBuf::from(runtime),
            arguments: vec!["300".to_owned()],
            private_environment: Default::default(),
            config_path: paths.worker_root_config(php_track),
            config_fingerprint: None,
            log_path: paths.worker_log(php_track),
            metadata_path: paths.worker_runtime_metadata(php_track),
            resource_name: "frankenphp".to_owned(),
            track: php_track.to_owned(),
        }
    }
}
