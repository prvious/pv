use std::collections::{BTreeMap, BTreeSet, btree_map};
use std::fs::FileType;
use std::io::{self, Read as _, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt as _;
use std::process::{ExitStatus, Stdio};
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use config::{ProjectConfig, ProjectConfigFile};
use futures_util::{StreamExt, stream};
use platform::clock::{self, Deadline, Limit};
use platform::loopback_tcp_port_available;
use platform::{CommandGroup, GatewayListenerSource, LocalCa};
use resources::{
    ManagedResourceCommandError, Sha256Digest, caddy_adapter, frankenphp_adapter,
    read_php_extension_metadata,
};
use rustix::fs::fsync;
use rustix::io::retry_on_intr;
use rustix::process::Pid;
#[cfg(target_os = "macos")]
use rustix::process::test_kill_process_group;
use serde_json::Value;
use sha2::{Digest, Sha256};
use state::{
    Database, JobDiagnosticSubject, PortAssignment, PortOwner, ProjectMode, ProjectRecord, PvPaths,
    ResourceTrack, RuntimeObservedStatus, RuntimeSubject, StateError, fs, installed_release,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use self::ProjectGatewayOutcome::{Evaluated, PromoteSystem, Unchanged};
use self::RuntimeTransactionError::{PreservePending, Rollback};
use crate::gateway_config::{
    ConfigEntry, GATEWAY_HEALTH_HOSTNAME, GATEWAY_HEALTH_RESPONSE, GATEWAY_HTTPS_LISTENER,
    GatewayUpstream, HEALTH_PATH, PromotedConfigTree, WORKER_HEALTH_HOSTNAME,
    gateway_project_sites_match, promote_validated_config_tree, read_active_fragment,
    read_active_root, render_gateway_config, render_gateway_project_config,
    render_php_worker_config, render_worker_site, worker_health_response,
    worker_project_sites_match,
};
use crate::jobs::{ForegroundJobProgress, JobSuccess};
use crate::project_env::{
    plan_project_resources, record_project_env_failure, resolve_project_php_runtime,
};
use crate::structured_log::{
    self, PhaseOutcome, ReconciliationPhase, ReconciliationPhaseLog, usize_as_u64,
};
use crate::supervisor::ConfigUpdate::{self, Applied, Pending, Restored};
use crate::supervisor::{
    ManagedProcess, OwnedRuntime, READINESS_PROBE_TIMEOUT, RUNTIME_READINESS_CONCURRENCY_LIMIT,
    RecordedConfigFingerprint, runtime_exited_before_readiness_error,
    wait_for_started_runtime_readiness,
};
use crate::{
    CADDY_ADMIN_REQUEST_TIMEOUT, CaddyAdminError, CaddyAdminOperation, CaddyLoad, DaemonError,
    GatewayListenerHolder, ProcessSpec, ReadinessCheck, Result, load_caddyfile, supervisor,
    wait_until_ready,
};

/// How long Caddy or FrankenPHP gets to validate a config before PV stops the validator.
pub const CONFIG_VALIDATION_TIMEOUT: Limit =
    Limit::new("config validation", Duration::from_secs(10));
const CONFIG_VALIDATION_CLEANUP_TIMEOUT: Limit =
    Limit::new("config validation cleanup", Duration::from_secs(1));
/// How long the fallback reaper waits for a stopped validator's processes to exit.
const CONFIG_VALIDATION_REAP_TIMEOUT: Limit =
    Limit::new("config validation reap", Duration::from_secs(1));
/// How long a Gateway or worker gets to become ready after it starts. A first launch of a newly
/// installed binary can be slow while macOS scans it.
pub const RUNTIME_START_READINESS_TIMEOUT: Limit =
    Limit::new("runtime start readiness", Duration::from_secs(60));
/// Give a new Gateway time to issue its health certificate before retrying a stalled issuance.
pub const GATEWAY_CERTIFICATE_GRACE: Limit =
    Limit::new("Gateway health certificate", Duration::from_secs(1));
// CertMagic's first retry interval for a failed obtain.
const CERTIFICATE_RETRY_DELAY: Duration = Duration::from_secs(60);
// A retry still has to save the certificate and pass the next HTTPS probe.
// We saw issuance take 26 ms on retry. The probe interval is 25 ms.
const CERTIFICATE_RETRY_COMPLETION: Duration = Duration::from_millis(100);
/// How long a started Gateway or worker gets to open its admin API, before PV waits for it to
/// become ready.
pub const RUNTIME_ADMIN_READINESS_TIMEOUT: Limit = Limit::new(
    "runtime admin readiness",
    RUNTIME_START_READINESS_TIMEOUT.duration(),
);
/// How long a running Gateway or worker gets to become ready after a `/load`, which returns only
/// once Caddy has started the new config.
pub const RUNTIME_RELOAD_READINESS_TIMEOUT: Limit =
    Limit::new("runtime reload readiness", Duration::from_secs(5));
/// How long PV waits for a process it doesn't own to answer on a runtime's port.
pub const FOREIGN_LISTENER_PROBE_TIMEOUT: Limit =
    Limit::new("foreign listener probe", Duration::from_millis(100));
const OWNED_READINESS_POLL_INTERVAL: Duration = Duration::from_millis(25);
const GATEWAY_RUNTIME_RECONCILED: &str = "Gateway runtime reconciled";
const RUNTIME_CONFIG_FINGERPRINT_SCHEME: &[u8] = b"pv-runtime-config:v1";
pub(crate) const CADDY_NOT_INSTALLED: &str = "Gateway runtime skipped; Caddy is not installed";
static CANDIDATE_CONFIG_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

const GATEWAY_LISTENERS_ENV: &str = "PV_GATEWAY_LISTENERS";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimePlan {
    proxy_routes: Vec<(RuntimeProject, u16)>,
    pub workers: BTreeMap<String, PhpWorkerRuntimePlan>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhpWorkerRuntimePlan {
    pub php_track: String,
    pub runtime_key: String,
    pub port: u16,
    pub projects: Vec<RuntimeProject>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeProject {
    pub id: String,
    pub render_config: bool,
    pub primary_hostname: String,
    pub root: Utf8PathBuf,
}

impl RuntimeProject {
    fn from_record(project: ProjectRecord, render_config: bool) -> Result<Self> {
        Ok(Self {
            primary_hostname: project.served_hostname()?.to_owned(),
            id: project.id,
            render_config,
            root: project.path,
        })
    }
}

#[derive(Debug)]
pub enum ProjectGatewayOutcome {
    Evaluated(String),
    Unchanged(&'static str),
    PromoteSystem,
}

// Each project owns one file per runtime. The filename order is part of the
// fingerprint shared by desired configs and verified snapshots.
type ProjectFragments = BTreeMap<String, String>;

struct ActiveProjectGatewayImpact<'a> {
    gateway_required: bool,
    current_worker: Option<&'a PhpWorkerRuntimePlan>,
    gateway_fragments: ProjectFragments,
    // Workers serving the Project, plus its new worker if it already serves peers.
    worker_fragments: BTreeMap<String, ProjectFragments>,
}

impl ActiveProjectGatewayImpact<'_> {
    fn is_current_worker(&self, runtime_key: &str) -> bool {
        self.current_worker
            .is_some_and(|worker| worker.runtime_key == runtime_key)
    }

    async fn reconcile_worker(&self, paths: &PvPaths, worker: &PhpWorkerRuntimePlan) -> Result<()> {
        reconcile_planned_worker(
            paths,
            worker,
            self.worker_fragments.get(&worker.runtime_key),
            None,
        )
        .await
    }
}

struct ActiveRuntimeConfigSnapshot {
    root: String,
    fragments: ProjectFragments,
}

pub async fn reconcile_project_gateway_runtimes(
    paths: &PvPaths,
    listeners: &GatewayListenerHolder,
    project_id: &str,
    phase_log: &ReconciliationPhaseLog,
) -> Result<ProjectGatewayOutcome> {
    let Some(gateway_spec) = installed_gateway_spec(paths)? else {
        let gateway = reconcile_gateway_runtimes(paths, listeners, phase_log).await?;
        return Ok(Evaluated(gateway.summary));
    };
    let Some(mut targeted) = plan_gateway_projects(
        paths,
        GatewayScope::Project(project_id),
        &mut BTreeSet::new(),
    )
    .map_err(|error| record_primary_error(paths, RuntimeSubject::Gateway, error))?
    else {
        return Ok(PromoteSystem);
    };
    let Some(target_active_impact) =
        verified_active_project_gateway_impact(paths, &gateway_spec, &targeted, project_id)?
    else {
        return Ok(PromoteSystem);
    };
    if failed_worker_outside_target(paths, &target_active_impact)? {
        return Ok(PromoteSystem);
    }
    if !target_active_impact.gateway_required {
        let readiness = gateway_readiness_plan(paths, listeners.source());
        if !readiness.check.is_ready(&READINESS_PROBE_TIMEOUT).await {
            return Ok(PromoteSystem);
        }
        record_runtime_reconciled(paths, RuntimeSubject::Gateway)?;

        phase_log.skipped(
            ReconciliationPhase::Workers,
            "target_project",
            &[("worker_count", 0), ("project_count", 0)],
        );
        phase_log.skipped(
            ReconciliationPhase::Gateway,
            "target_project",
            &[("project_count", 0)],
        );
        return Ok(Unchanged(
            "Gateway runtime unchanged; Project has no route changes",
        ));
    }
    if !complete_targeted_runtime_plan(paths, project_id, &mut targeted)? {
        return Ok(PromoteSystem);
    }
    let Some(active_impact) =
        verified_active_project_gateway_impact(paths, &gateway_spec, &targeted, project_id)?
    else {
        return Ok(PromoteSystem);
    };
    let worker_timer = phase_log.start(ReconciliationPhase::Workers, "target_project");

    if let Some(worker) = active_impact.current_worker {
        active_impact.reconcile_worker(paths, worker).await?;
    }
    let count = u64::from(active_impact.current_worker.is_some());
    worker_timer.finish(
        PhaseOutcome::Succeeded,
        &[("worker_count", count), ("project_count", count)],
    );

    let gateway_required = active_impact.gateway_required;
    let gateway_timer = phase_log.start(ReconciliationPhase::Gateway, "target_project");
    if gateway_required {
        reconcile_planned_gateway(
            paths,
            listeners,
            &targeted,
            gateway_spec,
            Some(&active_impact.gateway_fragments),
        )
        .await?;
    }
    gateway_timer.finish(
        if gateway_required {
            PhaseOutcome::Succeeded
        } else {
            PhaseOutcome::Skipped
        },
        &[("project_count", u64::from(gateway_required))],
    );

    let stale_workers_timer = phase_log.start(ReconciliationPhase::Workers, "stale_workers");
    let mut stale_worker_count = 0;

    for previous_runtime_key in active_impact.worker_fragments.keys() {
        if active_impact.is_current_worker(previous_runtime_key) {
            continue;
        }
        if let Some(worker) = targeted.workers.get(previous_runtime_key) {
            active_impact.reconcile_worker(paths, worker).await?;
        } else if let Err(error) = stop_worker_if_undemanded(paths, previous_runtime_key).await {
            return Err(record_primary_error(
                paths,
                RuntimeSubject::php_worker(previous_runtime_key),
                error,
            ));
        }
        stale_worker_count += 1;
    }
    stale_workers_timer.finish(
        PhaseOutcome::Succeeded,
        &[
            ("worker_count", usize_as_u64(stale_worker_count)),
            ("project_count", 1),
        ],
    );

    Ok(if gateway_required {
        Evaluated(GATEWAY_RUNTIME_RECONCILED.to_owned())
    } else {
        Unchanged("Gateway runtime unchanged; Project has no routes")
    })
}

pub async fn reconcile_gateway_runtimes(
    paths: &PvPaths,
    listeners: &GatewayListenerHolder,
    phase_log: &ReconciliationPhaseLog,
) -> Result<JobSuccess> {
    reconcile_all_gateway_runtimes(paths, listeners, phase_log, &mut BTreeSet::new()).await
}

pub(crate) async fn reconcile_all_gateway_runtimes(
    paths: &PvPaths,
    listeners: &GatewayListenerHolder,
    phase_log: &ReconciliationPhaseLog,
    failed_php_tracks: &mut BTreeSet<String>,
) -> Result<JobSuccess> {
    let failed = |start| {
        phase_log.completed(
            ReconciliationPhase::Gateway,
            "gateway",
            PhaseOutcome::Failed,
            clock::elapsed(start),
            &[],
        )
    };
    let lookup_started_at = clock::now();
    let gateway_spec = installed_gateway_spec(paths).inspect_err(|_| {
        phase_log.report_progress(ReconciliationPhase::Gateway);
        failed(lookup_started_at);
    })?;
    let Some(gateway_spec) = gateway_spec else {
        phase_log.skipped(
            ReconciliationPhase::Workers,
            "php_workers",
            &[("worker_count", 0), ("project_count", 0)],
        );
        phase_log.report_progress(ReconciliationPhase::Gateway);

        let observation_started_at = clock::now();
        record_runtime_observed(
            paths,
            RuntimeSubject::Gateway,
            RuntimeObservedStatus::Stopped,
            Some(CADDY_NOT_INSTALLED),
        )
        .inspect_err(|_| failed(observation_started_at))?;
        phase_log.completed(
            ReconciliationPhase::Gateway,
            "gateway",
            PhaseOutcome::Skipped,
            Duration::ZERO,
            &[("project_count", 0)],
        );

        return Ok(JobSuccess {
            summary: CADDY_NOT_INSTALLED.to_owned(),
            coverage: vec![JobDiagnosticSubject::GatewayRuntime],
        });
    };

    let worker_timer = phase_log.start(ReconciliationPhase::Workers, "php_workers");
    let previous_gateway = match verified_recorded_applied_runtime_config(
        paths,
        &gateway_spec,
        &paths.gateway_projects_config_dir(),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let mut failures = Vec::new();
            if let Err(recording) = record_runtime_error(paths, RuntimeSubject::Gateway, &error) {
                failures.push(("gateway".to_owned(), recording));
            }
            failures.push(("gateway".to_owned(), error));
            return Err(combined_runtime_reconciliation_error(failures));
        }
    };
    let plan = match system_runtime_plan(paths, failed_php_tracks) {
        Ok(plan) => plan,
        Err(error) => {
            let recording = record_runtime_error(paths, RuntimeSubject::Gateway, &error).err();
            let recovery =
                recover_previous_gateway(paths, listeners, gateway_spec, None, previous_gateway)
                    .await;
            let mut failures = vec![("gateway".to_owned(), error)];
            if let Some(recording) = recording {
                failures.push(("gateway".to_owned(), recording));
            }
            if let Err(recovery) = recovery {
                failures.push(("gateway".to_owned(), recovery));
            }

            return Err(combined_runtime_reconciliation_error(failures));
        }
    };
    let mut worker_updates = Vec::new();
    let mut worker_failures = Vec::new();
    let mut moved_workers = Vec::new();
    let destinations = gateway_project_routes(&plan)
        .map(|(project, upstream)| (project_config_file_name(&project.id), (project, upstream)))
        .collect::<BTreeMap<_, _>>();

    for worker in plan.workers.values() {
        let release = match required_worker_release(paths, worker) {
            Ok(release) => release,
            Err(error) => {
                worker_failures.push((worker.runtime_key.clone(), error));
                continue;
            }
        };
        match prepare_worker_switch(
            paths,
            &destinations,
            worker,
            &release,
            previous_gateway.as_ref(),
        ) {
            Ok((spec, moved)) => {
                if !moved.is_empty() {
                    moved_workers.push(worker);
                }
                worker_updates.push(async move {
                    reconcile_planned_worker(paths, worker, None, Some((spec, moved)))
                        .await
                        .map_err(|error| (worker.runtime_key.clone(), error))
                });
            }
            Err(error) => {
                if let Err(recording) = record_runtime_error(
                    paths,
                    RuntimeSubject::php_worker(&worker.runtime_key),
                    &error,
                ) {
                    worker_failures.push((worker.runtime_key.clone(), recording));
                }
                worker_failures.push((worker.runtime_key.clone(), error));
            }
        }
    }
    let mut workers =
        stream::iter(worker_updates).buffer_unordered(RUNTIME_READINESS_CONCURRENCY_LIMIT);
    while let Some(result) = workers.next().await {
        if let Err(failure) = result {
            worker_failures.push(failure);
        }
    }
    if !worker_failures.is_empty() {
        // A worker key can include extensions. Roll back the track once for all of its workers.
        for (key, _) in &worker_failures {
            failed_php_tracks.insert(plan.workers[key].php_track.clone());
        }
        let recovery = recover_previous_gateway(
            paths,
            listeners,
            gateway_spec,
            Some(&plan),
            previous_gateway,
        )
        .await;
        if let Err(error) = recovery {
            worker_failures.push(("gateway".to_owned(), error));
        }
        return Err(combined_runtime_reconciliation_error(worker_failures));
    }
    let project_count = plan
        .workers
        .values()
        .map(|worker| worker.projects.len())
        .sum::<usize>();
    worker_timer.finish(
        PhaseOutcome::Succeeded,
        &[
            ("worker_count", usize_as_u64(plan.workers.len())),
            ("project_count", usize_as_u64(project_count)),
        ],
    );

    let gateway_timer = phase_log.start(ReconciliationPhase::Gateway, "gateway");
    reconcile_planned_gateway(paths, listeners, &plan, gateway_spec, None).await?;
    gateway_timer.finish(
        PhaseOutcome::Succeeded,
        &[(
            "project_count",
            usize_as_u64(project_count + plan.proxy_routes.len()),
        )],
    );

    let cleanup_timer = phase_log.start(ReconciliationPhase::Workers, "stale_workers");
    let mut cleanup_failures = Vec::new();
    for worker in moved_workers {
        if let Err(error) = reconcile_planned_worker(paths, worker, None, None).await {
            failed_php_tracks.insert(worker.php_track.clone());
            cleanup_failures.push((worker.runtime_key.clone(), error));
        }
    }
    for runtime_key in runtime_worker_tracks(paths)? {
        if !plan.workers.contains_key(&runtime_key)
            && let Err(error) = stop_stale_worker(
                paths,
                &runtime_key,
                "PHP worker stopped; no Projects remain on this track",
            )
            .await
        {
            cleanup_failures.push((runtime_key, error));
        }
    }
    cleanup_timer.finish(
        PhaseOutcome::from_succeeded(cleanup_failures.is_empty()),
        &[],
    );
    if !cleanup_failures.is_empty() {
        return Err(combined_runtime_reconciliation_error(cleanup_failures));
    }

    let verified_php_tracks = plan
        .workers
        .values()
        .map(|worker| worker.php_track.as_str())
        .collect::<BTreeSet<_>>();
    let mut coverage = vec![JobDiagnosticSubject::GatewayRuntime];
    coverage.extend(
        verified_php_tracks
            .into_iter()
            .map(|track| JobDiagnosticSubject::Resource(ResourceTrack::new("php", track))),
    );
    Ok(JobSuccess {
        summary: GATEWAY_RUNTIME_RECONCILED.to_owned(),
        coverage,
    })
}

async fn recover_previous_gateway(
    paths: &PvPaths,
    listeners: &GatewayListenerHolder,
    gateway_spec: ProcessSpec,
    plan: Option<&RuntimePlan>,
    snapshot: Option<ActiveRuntimeConfigSnapshot>,
) -> Result<()> {
    // An update can change the installed Caddy while the previous one is still serving.
    // Don't stop it to try a new binary while its workers are failing.
    let live = supervisor::adopt_recorded(paths, &gateway_spec.metadata_path)?;
    if let Some(gateway) = &live
        && gateway.applied_config_fingerprint().is_some()
        && !gateway.uses_current_artifact(&gateway_spec.command)
    {
        return Ok(());
    }
    let Some(snapshot) = snapshot else {
        // Prior bytes are unprovable: only a previously recorded Gateway that is now
        // definitively absent may be started from the desired plan, exactly once. A live,
        // unverifiable, or never-installed Gateway is left untouched so recovery never
        // issues a competing load or materializes a Gateway the plan never ran.
        if let Some(plan) = plan
            && live.is_none()
            && supervisor::recorded_config_fingerprint(paths, &gateway_spec)?.is_some()
        {
            return reconcile_planned_gateway(paths, listeners, plan, gateway_spec, None).await;
        }
        return Ok(());
    };
    let mut fragments = snapshot.fragments;
    let had_fragments = !fragments.is_empty();
    // Leave a live Gateway on its previous config. A fresh start must not serve
    // a retired site simply because it was part of the last applied snapshot.
    if had_fragments && supervisor::verify_ownership(paths, &gateway_spec)?.is_none() {
        let mut database = Database::open(paths)?;
        for project in database.projects()? {
            let file_name = project_config_file_name(&project.id);
            if let Some(fragment) = fragments.get(&file_name)
                && let Err(error) =
                    project_config_for_gateway(paths, &database, &project, GatewayScope::System)
            {
                record_project_env_failure(&mut database, &project.id, &error.to_string())?;
                if saved_project_upstream(paths, &database, &project, &file_name, fragment)?
                    .is_none()
                {
                    fragments.remove(&file_name);
                }
            }
        }
    }
    // Only the routes can be reused. A saved root may still name the old CA and storage.
    let desired = render_gateway_tree(paths, &gateway_spec, fragments)?;
    reconcile_gateway_config(paths, listeners, gateway_spec, desired).await
}

async fn reconcile_planned_gateway(
    paths: &PvPaths,
    listeners: &GatewayListenerHolder,
    plan: &RuntimePlan,
    gateway_spec: ProcessSpec,
    preserved_fragments: Option<&ProjectFragments>,
) -> Result<()> {
    let desired = desired_gateway_config(paths, &gateway_spec, plan, preserved_fragments)
        .map_err(|error| record_primary_error(paths, RuntimeSubject::Gateway, error))?;
    reconcile_gateway_config(paths, listeners, gateway_spec, desired).await
}

async fn reconcile_gateway_config(
    paths: &PvPaths,
    listeners: &GatewayListenerHolder,
    gateway_spec: ProcessSpec,
    desired: DesiredRuntimeConfigTree,
) -> Result<()> {
    let active_storage = gateway_storage_path(paths, &gateway_spec);
    reconcile_runtime(
        paths,
        gateway_spec,
        gateway_readiness_plan(paths, listeners.source()),
        desired,
        Some(listeners),
    )
    .await
    .map_err(|error| record_primary_error(paths, RuntimeSubject::Gateway, error))?;
    // A failed start can still roll back to the old config. Retire its keys
    // only after HTTPS is ready, without undoing a working replacement.
    record_runtime_reconciled(paths, RuntimeSubject::Gateway)?;
    remove_retired_gateway_storage(paths, &active_storage).map_err(|source| {
        structured_log::gateway_certificate_cleanup_failed(paths, &source.to_string());
        DaemonError::GatewayCertificateCleanup { source }
    })
}

fn remove_retired_gateway_storage(paths: &PvPaths, active: &Utf8Path) -> state::Result<()> {
    let directory = paths.certificates();
    if !fs::path_is_directory(directory)? {
        return Ok(());
    }
    for path in fs::read_dir_paths(directory)? {
        let Some(digest) = path
            .file_name()
            .and_then(|name| name.strip_prefix("caddy-"))
        else {
            continue;
        };
        // Earlier Gateways also cached an unrestricted issuer under pki/. Only
        // remove real PV cache directories, never links or similarly named files.
        if path != active
            && Sha256Digest::new(digest).is_ok_and(|sha| sha.as_str() == digest)
            && fs::path_is_directory(&path)?
            && (fs::path_is_directory(&path.join("pki/authorities/local"))?
                || fs::path_is_directory(&path.join("certificates/local"))?)
        {
            fs::remove_dir_all_if_exists(&path)?;
        }
    }
    Ok(())
}

/// Both admission and execution check the installed pair and all running workers.
/// Current Project config may be invalid, so use the workers PV actually owns.
pub(crate) fn require_php_restart_eligible(
    paths: &PvPaths,
    database: &Database,
    track: &str,
) -> Result<(Utf8PathBuf, Vec<String>)> {
    let tracks = database.managed_resource_tracks()?;
    let release = installed_release(&tracks, "php", track)
        .and_then(|_| installed_release(&tracks, "frankenphp", track))
        .ok_or_else(|| ManagedResourceCommandError::TrackNotInstalled {
            resource: "php".to_owned(),
            track: track.to_owned(),
        })?;

    let mut running = Vec::new();
    for runtime_key in runtime_worker_tracks(paths)? {
        if runtime_key.split('+').next() == Some(track)
            && let Some(worker) =
                supervisor::adopt_recorded(paths, &paths.worker_runtime_metadata(&runtime_key))?
        {
            if worker.has_unapplied_config_change() {
                return Err(DaemonError::PhpWorkerConfigNotApplied {
                    track: track.to_owned(),
                });
            }
            running.push(runtime_key);
        }
    }
    if running.is_empty() {
        return Err(DaemonError::NoRunningPhpWorkers {
            track: track.to_owned(),
        });
    }
    Ok((release.to_owned(), running))
}

pub(crate) async fn restart_running_php_workers(
    paths: &PvPaths,
    track: &str,
    progress: ForegroundJobProgress,
) -> Result<JobSuccess> {
    let mut database = Database::open(paths)?;
    let (frankenphp, keys) = match require_php_restart_eligible(paths, &database, track) {
        Ok(targets) => targets,
        Err(DaemonError::ManagedResourceCommand(
            ManagedResourceCommandError::TrackNotInstalled { .. },
        )) => {
            return Ok(JobSuccess::skipped_resource_restart(
                "php",
                track,
                "installed",
            ));
        }
        Err(error) => return Err(error),
    };
    frankenphp_adapter()?.validate_installation(&frankenphp)?;
    progress.log(format!(
        "warning: Requests to Projects on PHP track {track} may receive a 502 Bad Gateway while their workers restart."
    )).await;

    let mut failures = Vec::new();
    for runtime_key in keys {
        progress
            .log(format!(
                "Restarting PHP worker {runtime_key} and waiting for readiness"
            ))
            .await;
        if let Err(source) =
            restart_php_worker(paths, &mut database, &runtime_key, &frankenphp).await
        {
            let error = DaemonError::PhpWorkerRestartFailed {
                log: paths.worker_log(&runtime_key),
                runtime_key: runtime_key.clone(),
                source: Box::new(source),
            };
            let error =
                record_primary_error(paths, RuntimeSubject::php_worker(&runtime_key), error);
            failures.push((runtime_key, error));
        }
    }
    if !failures.is_empty() {
        return Err(combined_runtime_reconciliation_error(failures));
    }
    Ok(JobSuccess {
        summary: format!("Restarted PHP workers for track {track}"),
        coverage: vec![JobDiagnosticSubject::Resource(ResourceTrack::new(
            "php", track,
        ))],
    })
}

async fn restart_php_worker(
    paths: &PvPaths,
    database: &mut Database,
    runtime_key: &str,
    release: &Utf8Path,
) -> Result<()> {
    let worker = active_worker_plan(database, runtime_key)?.ok_or_else(|| {
        DaemonError::unexpected(format!(
            "PHP worker {runtime_key} is missing its assigned port"
        ))
    })?;
    let spec = worker_process_spec(paths, &worker, release)?;
    let config = active_runtime_config_snapshot(
        &spec.config_path,
        &paths.worker_projects_config_dir(runtime_key),
    )?
    .ok_or_else(|| {
        DaemonError::unexpected(format!(
            "could not read the active config for PHP worker {runtime_key}"
        ))
    })?;
    check_worker_storage(paths, runtime_key, &config.fragments)?;
    // Restart from the existing worker config, keeping the routes already pointed at it.
    let fingerprint = runtime_config_fingerprint(&config.root, &config.fragments);
    RuntimeActivation {
        paths,
        spec: &spec,
        readiness: &worker_readiness_plan(paths, &worker),
        fingerprint: &fingerprint,
    }
    .start(None)
    .await
    .map_err(|failure| match failure {
        Rollback { error, .. } | PreservePending(error) => error,
    })?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::php_worker(runtime_key),
        RuntimeObservedStatus::Running,
        Some("PHP worker is ready"),
    )?;
    Ok(())
}

async fn reconcile_planned_worker(
    paths: &PvPaths,
    worker: &PhpWorkerRuntimePlan,
    preserved_fragments: Option<&ProjectFragments>,
    prepared: Option<(ProcessSpec, ProjectFragments)>,
) -> Result<()> {
    let subject = RuntimeSubject::php_worker(&worker.runtime_key);
    let record_error = |error| record_primary_error(paths, subject.clone(), error);
    let (spec, moved_fragments) = match prepared {
        Some(update) => update,
        None => {
            let release = required_worker_release(paths, worker)?;
            let spec = worker_process_spec(paths, worker, &release).map_err(record_error)?;
            (spec, ProjectFragments::new())
        }
    };
    let desired = desired_worker_config(
        paths,
        worker,
        preserved_fragments,
        moved_fragments,
        spec.private_environment.contains_key("PV_SPX_EXTENSION"),
    )
    .map_err(record_error)?;
    check_worker_storage(paths, &worker.runtime_key, &desired.fragments).map_err(record_error)?;
    resources::ensure_php_track_defaults(paths, &worker.php_track)
        .map_err(|error| record_error(error.into()))?;
    reconcile_runtime(
        paths,
        spec,
        worker_readiness_plan(paths, worker),
        desired,
        None,
    )
    .await
    .map_err(record_error)?;
    record_runtime_reconciled(paths, subject)
}

fn combined_runtime_reconciliation_error(mut failures: Vec<(String, DaemonError)>) -> DaemonError {
    failures.sort_by(|left, right| left.0.cmp(&right.0));
    if failures.len() == 1 {
        return failures.remove(0).1;
    }

    DaemonError::RuntimeReconciliationFailures { failures }
}

fn required_worker_release(paths: &PvPaths, worker: &PhpWorkerRuntimePlan) -> Result<Utf8PathBuf> {
    let read = || {
        installed_worker_release(&Database::open(paths)?, &worker.php_track)?.ok_or_else(|| {
            DaemonError::unexpected(format!(
                "FrankenPHP is not installed for PHP track `{}`",
                worker.php_track
            ))
        })
    };
    read().map_err(|error| {
        record_primary_error(
            paths,
            RuntimeSubject::php_worker(&worker.runtime_key),
            error,
        )
    })
}

/// The Gateway is ready once it answers its health route over HTTP and HTTPS, with a certificate
/// from PV's CA.
fn gateway_readiness_plan(paths: &PvPaths, source: GatewayListenerSource) -> RuntimeReadinessPlan {
    let (http_port, https_port) = source.ports();
    RuntimeReadinessPlan {
        check: gateway_readiness_check(http_port, https_port, &paths.ca_certificate()),
        admin_endpoint: paths.gateway_admin_socket(),
    }
}

fn worker_readiness_plan(paths: &PvPaths, worker: &PhpWorkerRuntimePlan) -> RuntimeReadinessPlan {
    RuntimeReadinessPlan {
        check: worker_readiness_check(worker.port),
        admin_endpoint: paths.worker_admin_socket(&worker.runtime_key),
    }
}

struct RuntimeReadinessPlan {
    check: ReadinessCheck,
    admin_endpoint: Utf8PathBuf,
}

/// Asks the Gateway for its health route over HTTP and HTTPS, which must present a certificate from
/// PV's CA.
pub fn gateway_readiness_check(
    http_port: u16,
    https_port: u16,
    ca_certificate_path: &Utf8Path,
) -> ReadinessCheck {
    ReadinessCheck::GatewayIdentity {
        http_host: "127.0.0.1".to_owned(),
        http_port,
        https_host: "127.0.0.1".to_owned(),
        https_port,
        server_name: GATEWAY_HEALTH_HOSTNAME.to_owned(),
        path: HEALTH_PATH.to_owned(),
        expected_body: GATEWAY_HEALTH_RESPONSE.to_owned(),
        ca_certificate_path: ca_certificate_path.to_path_buf(),
    }
}

/// Asks the worker on `port` for its health route, which Caddy answers from the worker's root
/// config. A route that ran PHP would need a PV-owned PHP file and could break when a user edits
/// their `php.ini`.
pub(crate) fn worker_readiness_check(port: u16) -> ReadinessCheck {
    ReadinessCheck::WorkerIdentity {
        host: "127.0.0.1".to_owned(),
        port,
        server_name: WORKER_HEALTH_HOSTNAME.to_owned(),
        path: HEALTH_PATH.to_owned(),
        expected_body: worker_health_response(port),
    }
}

/// Validate the candidate with the same executable and environment that will run it.
/// The Gateway's listener marker describes inherited sockets only the running server gets.
pub async fn validate_config(
    paths: &PvPaths,
    spec: &ProcessSpec,
    config_path: &Utf8Path,
) -> Result<()> {
    let phase = if spec.resource_name == "frankenphp" {
        "FrankenPHP config validation"
    } else {
        "Caddy config validation"
    };
    let mut validator = Command::new(&spec.command);
    validator
        .args(caddyfile_arguments("validate", config_path))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    supervisor::clear_inherited_php_ini(validator.as_std_mut());
    validator.envs(
        spec.private_environment
            .iter()
            .filter(|(key, _)| key.as_str() != GATEWAY_LISTENERS_ENV),
    );

    let mut guard = ValidationGuard::start(paths, phase)?;
    let children = guard
        .pending
        .as_mut()
        .expect("a new validation owns its group");
    let child = match children.group.spawn(&mut validator) {
        Ok(child) => children.child.insert(child),
        Err(error) => {
            return match guard.dispatch() {
                Ok(()) => Err(error.into()),
                Err(cleanup) => Err(runtime_cleanup_failed_error(
                    "config validation",
                    error.into(),
                    cleanup,
                )),
            };
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Drain both pipes while waiting. A descendant can keep either open until the
    // group stops, so only start the output deadline after process cleanup.
    let output = async move {
        let (stdout, stderr) = tokio::join!(read_child_output(stdout), read_child_output(stderr));
        validation_results("config validation output", stdout, stderr)
    };
    let wait = guard.finish();
    tokio::pin!(wait, output);
    let ((status, stopped), output) = tokio::select! {
        bytes = &mut output => (wait.await, bytes),
        result = &mut wait => {
            let bytes = clock::timeout(&CONFIG_VALIDATION_CLEANUP_TIMEOUT, output)
                .await
                .unwrap_or(Err(DaemonError::ProtocolTimedOut {
                    phase: "config validation output cleanup",
                }));
            (result, bytes)
        }
    };
    let cleanup =
        validation_results("config validation", stopped, output).map(|((), output)| output);
    let (status, (stdout, stderr)) = validation_results("config validation", status, cleanup)?;
    if status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    Err(DaemonError::unexpected(format!(
        "{phase} failed for {config_path}: status={status}; stdout={stdout}; stderr={stderr}",
    )))
}

/// If validation is cancelled or cleanup times out, a thread independent of the
/// async runtime finishes reaping. Reserve it before starting either child.
struct ValidationGuard {
    pending: Option<ValidationChildren>,
    reaper: mpsc::Sender<ValidationChildren>,
}

impl ValidationGuard {
    fn start(paths: &PvPaths, phase: &'static str) -> Result<Self> {
        let (reaper, receiver) = mpsc::channel::<ValidationChildren>();
        std::thread::Builder::new()
            .name("pv-config-validation-reaper".to_owned())
            .spawn(move || {
                if let Ok(children) = receiver.recv() {
                    children.reap();
                }
            })?;
        Ok(Self {
            pending: Some(ValidationChildren {
                group: CommandGroup::start()?,
                child: None,
                paths: paths.clone(),
                phase,
                failures: Vec::new(),
            }),
            reaper,
        })
    }

    async fn finish(mut self) -> (Result<ExitStatus>, Result<()>) {
        let children = self.pending.as_mut().expect("validation owns its group");
        let child = children.child.as_mut().expect("validation started");
        let status = match clock::timeout(&CONFIG_VALIDATION_TIMEOUT, child.wait()).await {
            Ok(result) => result.map_err(DaemonError::from),
            Err(_) => Err(DaemonError::ProtocolTimedOut {
                phase: children.phase,
            }),
        };
        let stopped = clock::timeout(&CONFIG_VALIDATION_CLEANUP_TIMEOUT, children.stop())
            .await
            .unwrap_or(Err(DaemonError::ProtocolTimedOut {
                phase: "config validation process cleanup",
            }));
        if stopped.is_ok() {
            self.pending = None;
        }
        (status, stopped)
    }

    fn dispatch(&mut self) -> Result<()> {
        let Some(mut children) = self.pending.take() else {
            return Ok(());
        };
        // Signal synchronously so cancellation never leaves the validator running
        // while the reaper is waiting to be scheduled.
        let result = children.signal();
        if let Err(error) = &result {
            children.failures.push(error.to_string());
        }
        if let Err(error) = self.reaper.send(children) {
            error.0.reap();
        }
        result
    }
}

impl Drop for ValidationGuard {
    fn drop(&mut self) {
        let _cleanup = self.dispatch();
    }
}

struct ValidationChildren {
    group: CommandGroup,
    child: Option<Child>,
    paths: PvPaths,
    phase: &'static str,
    failures: Vec<String>,
}

impl ValidationChildren {
    fn signal(&mut self) -> Result<()> {
        let group = self.group.signal().map_err(DaemonError::from);
        // The direct child can leave the process group.
        let child = self
            .child
            .as_mut()
            .map(Child::start_kill)
            .transpose()
            .map_err(DaemonError::from);
        validation_results("config validation", group, child).map(drop)
    }

    async fn stop(&mut self) -> Result<()> {
        let signal = self.signal();
        let child = self
            .child
            .as_mut()
            .expect("validation started")
            .wait()
            .await
            .map_err(DaemonError::from);
        let result = validation_results("config validation", signal, child);
        let anchor = self.group.wait().await.map_err(DaemonError::from);
        validation_results("config validation", result, anchor)?;
        let deadline = Deadline::after(&CONFIG_VALIDATION_CLEANUP_TIMEOUT);
        while validation_process_group_exists(self.group.id())? {
            if deadline.is_expired() {
                return Err(DaemonError::ProtocolTimedOut {
                    phase: "config validation process-group cleanup",
                });
            }
            clock::poll(OWNED_READINESS_POLL_INTERVAL).await;
        }
        Ok(())
    }

    fn reap(mut self) {
        let group_id = self.group.id();
        let mut deadline = Deadline::after(&CONFIG_VALIDATION_REAP_TIMEOUT);
        let mut retried_signal = false;
        let mut signal_failure_reported = false;
        loop {
            let child_exited = match self.child.as_mut().map(Child::try_wait) {
                Some(Ok(None)) => false,
                Some(Err(error)) => {
                    let pid = self
                        .child
                        .take()
                        .and_then(|child| child.id())
                        .unwrap_or_default();
                    self.failures
                        .push(format!("failed to reap validation process {pid}: {error}"));
                    true
                }
                _ => true,
            };

            // Never reap the anchor or release its group ID while a signal is pending.
            if let Err(error) = self.group.signal() {
                retried_signal = true;
                if !signal_failure_reported && deadline.is_expired() {
                    if self.failures.is_empty() {
                        self.failures.push(error.to_string());
                    }
                    self.log_cleanup_failures();
                    self.failures.clear();
                    signal_failure_reported = true;
                }
                clock::poll_blocking(OWNED_READINESS_POLL_INTERVAL);
                continue;
            }
            if retried_signal {
                deadline = Deadline::after(&CONFIG_VALIDATION_REAP_TIMEOUT);
                retried_signal = false;
            }
            let anchor_exited = self.group.try_wait().unwrap_or_else(|error| {
                self.failures.push(format!(
                    "failed to reap validation process-group anchor {}: {error}",
                    group_id.as_raw_pid()
                ));
                true
            });
            let group_exited = match validation_process_group_exists(group_id) {
                Ok(exists) => !exists,
                Err(error) => {
                    self.failures.push(error.to_string());
                    true
                }
            };
            if child_exited && anchor_exited && group_exited {
                break;
            }
            if deadline.is_expired() {
                if !child_exited && let Some(pid) = self.child.as_ref().and_then(Child::id) {
                    self.failures.push(format!(
                        "validation process {pid} was not reaped within one second"
                    ));
                }
                if !anchor_exited {
                    self.failures.push(format!(
                        "validation process-group anchor {} was not reaped within one second",
                        group_id.as_raw_pid()
                    ));
                }
                if !group_exited {
                    self.failures.push(format!(
                        "validation process group {} did not exit within one second",
                        group_id.as_raw_pid()
                    ));
                }
                break;
            }
            clock::poll_blocking(OWNED_READINESS_POLL_INTERVAL);
        }
        self.log_cleanup_failures();
    }

    fn log_cleanup_failures(&self) {
        if !self.failures.is_empty() {
            structured_log::runtime_config_cleanup_failed(
                &self.paths,
                self.phase,
                &self.failures.join("; "),
            );
        }
    }
}

fn validation_results<A, B>(runtime: &str, first: Result<A>, second: Result<B>) -> Result<(A, B)> {
    match (first, second) {
        (Ok(first), Ok(second)) => Ok((first, second)),
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(runtime_cleanup_failed_error(runtime, error, cleanup)),
    }
}

async fn read_child_output(output: Option<impl AsyncRead + Unpin>) -> Result<Vec<u8>> {
    let mut content = Vec::new();
    if let Some(mut output) = output {
        output.read_to_end(&mut content).await?;
    }
    Ok(content)
}

fn validation_process_group_exists(process_group: Pid) -> Result<bool> {
    #[cfg(target_os = "linux")]
    return Ok(platform::process_group_has_live_members(
        u32::try_from(process_group.as_raw_pid()).map_err(io::Error::other)?,
    )?);
    #[cfg(target_os = "macos")]
    match test_kill_process_group(process_group) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH | rustix::io::Errno::PERM) => Ok(false),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

pub fn gateway_process_spec(paths: &PvPaths, command: &Utf8Path) -> Result<ProcessSpec> {
    let mut private_environment = caddy_xdg_environment(paths);
    // Documents how the Gateway listens, and makes Gateways started without inherited listeners
    // fail the metadata match so reconciliation replaces them instead of loading a config that
    // binds fd/3.
    private_environment.insert(GATEWAY_LISTENERS_ENV.to_owned(), "fd:3,4".to_owned());
    // Caddy keeps live certificates in memory across loads. A new CA requires both
    // a fresh process and fresh storage, even when the site list hasn't changed.
    let ca = LocalCa::read(paths)?;
    Ok(ProcessSpec {
        name: "gateway".to_owned(),
        command: command.to_owned(),
        arguments: caddyfile_arguments("run", &paths.gateway_root_config()),
        private_environment,
        config_path: paths.gateway_root_config(),
        config_fingerprint: Some(ca.metadata.fingerprint),
        log_path: paths.gateway_supervisor_log(),
        metadata_path: paths.gateway_runtime_metadata(),
        resource_name: "caddy".to_owned(),
        track: "2".to_owned(),
    })
}

pub fn worker_process_spec(
    paths: &PvPaths,
    worker: &PhpWorkerRuntimePlan,
    artifact_root: &Utf8Path,
) -> Result<ProcessSpec> {
    Ok(ProcessSpec {
        name: format!("php-worker-{}", worker.runtime_key),
        command: frankenphp_adapter()?.executable_path(artifact_root),
        arguments: caddyfile_arguments("run", &paths.worker_root_config(&worker.runtime_key)),
        private_environment: frankenphp_worker_environment(paths, worker, artifact_root)?,
        config_path: paths.worker_root_config(&worker.runtime_key),
        config_fingerprint: None,
        log_path: paths.worker_log(&worker.runtime_key),
        metadata_path: paths.worker_runtime_metadata(&worker.runtime_key),
        resource_name: "frankenphp".to_owned(),
        track: worker.runtime_key.clone(),
    })
}

pub fn build_runtime_plan(paths: &PvPaths) -> Result<RuntimePlan> {
    system_runtime_plan(paths, &mut BTreeSet::new())
}

fn system_runtime_plan(
    paths: &PvPaths,
    failed_php_tracks: &mut BTreeSet<String>,
) -> Result<RuntimePlan> {
    Ok(
        plan_gateway_projects(paths, GatewayScope::System, failed_php_tracks)?
            .expect("only a Project scope can request promotion to System"),
    )
}

#[derive(Clone, Copy)]
enum GatewayScope<'a> {
    System,
    Project(&'a str),
}

/// A Project scope reads only that Project's config. A valid change of mode,
/// proxy port or worker returns None so System reconciliation can apply it.
fn plan_gateway_projects(
    paths: &PvPaths,
    scope: GatewayScope<'_>,
    failed_php_tracks: &mut BTreeSet<String>,
) -> Result<Option<RuntimePlan>> {
    let mut database = Database::open(paths)?;
    let mut workers = BTreeMap::new();
    let mut proxy_routes = Vec::new();
    let projects = match scope {
        GatewayScope::System => database.projects()?,
        GatewayScope::Project(id) => vec![database.require_project(id)?],
    };
    let targeted = matches!(scope, GatewayScope::Project(_));
    for project in projects {
        if project.mode == ProjectMode::ResourceOnly || project.is_held() {
            continue;
        }
        let config = match project_config_for_gateway(paths, &database, &project, scope) {
            Ok(Some(config)) => config,
            Ok(None) if targeted => return Ok(None),
            Err(error) if targeted => return Err(error),
            result => {
                let valid = result.is_ok();
                if let Err(error) = result {
                    record_project_env_failure(&mut database, &project.id, &error.to_string())?;
                }
                append_persisted_runtime_project(
                    paths,
                    &mut database,
                    &mut workers,
                    &mut proxy_routes,
                    project,
                    valid,
                )?;
                continue;
            }
        };
        if let Some(port) = project.proxy_port {
            proxy_routes.push((RuntimeProject::from_record(project, true)?, port));
            continue;
        }
        let primary_hostname = project.served_hostname()?.to_owned();
        let runtime =
            resolve_project_php_runtime(paths, &database, &project, &config, failed_php_tracks)?;
        if targeted
            && persisted_project_runtime(&project)?
                .is_none_or(|(_, key)| key != runtime.runtime_key)
        {
            return Ok(None);
        }
        let root = resolve_project_root(&project.path, &config)?;
        append_runtime_project(
            &mut database,
            &mut workers,
            runtime.selection.track,
            runtime.runtime_key,
            RuntimeProject {
                id: project.id,
                render_config: true,
                primary_hostname,
                root,
            },
        )?;
    }
    let mut plan = RuntimePlan {
        proxy_routes,
        workers,
    };
    plan.sort_projects();
    Ok(Some(plan))
}

impl RuntimePlan {
    fn sort_projects(&mut self) {
        for worker in self.workers.values_mut() {
            worker
                .projects
                .sort_by(|left, right| left.primary_hostname.cmp(&right.primary_hostname));
        }
    }
}

fn project_config_for_gateway(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    scope: GatewayScope<'_>,
) -> Result<Option<ProjectConfig>> {
    let file = ProjectConfigFile::read_from_root(&project.path)?;
    if matches!(scope, GatewayScope::Project(_)) && !file.config.serve {
        return Ok(None);
    }
    plan_project_resources(paths, database, project, &file, None)?;
    Ok(
        (file.config.serve && file.config.active_proxy_port() == project.proxy_port)
            .then_some(file.config),
    )
}

fn complete_targeted_runtime_plan(
    paths: &PvPaths,
    project_id: &str,
    targeted: &mut RuntimePlan,
) -> Result<bool> {
    let mut database = Database::open(paths)?;
    let gateway_dir = paths.gateway_projects_config_dir();
    let mut assigned_ports = None;
    for project in database.projects()? {
        if project.id == project_id
            || project.is_held()
            || project.mode == ProjectMode::ResourceOnly
        {
            continue;
        }
        let file_name = project_config_file_name(&project.id);
        let gateway_path = gateway_dir.join(&file_name);
        if let Some(port) = project.proxy_port {
            let route = RuntimeProject::from_record(project, false)?;
            if !fs::path_is_directory(&route.root)? {
                return Ok(false);
            }
            let fragment = fs::read_optional_to_string(&gateway_path)?;
            let expected = render_gateway_project_config(
                paths,
                &route.primary_hostname,
                GatewayUpstream::Proxy(port),
            )?;
            if fragment != Some(expected) {
                return Ok(false);
            }
            targeted.proxy_routes.push((route, port));
            continue;
        }
        let Some((track, runtime_key)) = persisted_project_runtime(&project)? else {
            return Ok(false);
        };
        // Peers must already have a worker port. This pass only reuses assignments.
        let ports = match &assigned_ports {
            Some(ports) => ports,
            None => assigned_ports.insert(database.assigned_ports()?),
        };
        let Some(worker_port) = PortAssignment::worker_port(ports, &runtime_key) else {
            return Ok(false);
        };
        let Some(gateway_fragment) = fs::read_optional_to_string(&gateway_path)? else {
            return Ok(false);
        };
        let route = RuntimeProject::from_record(project, false)?;
        if gateway_fragment
            != render_gateway_project_config(
                paths,
                &route.primary_hostname,
                GatewayUpstream::Php(worker_port),
            )?
        {
            return Ok(false);
        }
        if !saved_worker_matches(
            paths,
            &runtime_key,
            &file_name,
            &route.primary_hostname,
            worker_port,
        )? {
            return Ok(false);
        }
        append_runtime_project(
            &mut database,
            &mut targeted.workers,
            track,
            runtime_key,
            route,
        )?;
    }
    targeted.sort_projects();

    Ok(true)
}

fn verified_active_project_gateway_impact<'a>(
    paths: &PvPaths,
    gateway_spec: &ProcessSpec,
    targeted: &'a RuntimePlan,
    project_id: &str,
) -> Result<Option<ActiveProjectGatewayImpact<'a>>> {
    let file_name = project_config_file_name(project_id);
    let Some(snapshot) =
        verified_active_runtime_config(paths, gateway_spec, &paths.gateway_projects_config_dir())?
    else {
        return Ok(None);
    };
    let gateway_fragments = snapshot.fragments;
    let mut worker_fragments = BTreeMap::new();
    let tracks = runtime_worker_tracks(paths)?;
    let database = Database::open(paths)?;
    for runtime_key in tracks {
        let active;
        let worker = if let Some(worker) = targeted.workers.get(&runtime_key) {
            worker
        } else {
            let Some(worker) = active_worker_plan(&database, &runtime_key)? else {
                return Ok(None);
            };
            active = worker;
            &active
        };
        let Some(snapshot) = verified_active_worker_config(paths, &database, worker)? else {
            return Ok(None);
        };
        if snapshot.fragments.contains_key(&file_name) {
            worker_fragments.insert(runtime_key, snapshot.fragments);
        }
    }

    if worker_fragments.is_empty()
        && gateway_fragments.get(&file_name).is_some_and(|fragment| {
            !matches!(
                generated_gateway_upstream(fragment),
                Some(GatewayUpstream::Proxy(_))
            )
        })
    {
        return Ok(None);
    }

    let current_worker = targeted.workers.values().find(|worker| {
        worker
            .projects
            .iter()
            .any(|project| project.id == project_id)
    });
    if let Some(worker) = current_worker
        && !worker_fragments.contains_key(&worker.runtime_key)
        && worker.projects.iter().any(|project| !project.render_config)
    {
        let Some(snapshot) = verified_active_worker_config(paths, &database, worker)? else {
            return Ok(None);
        };
        worker_fragments.insert(worker.runtime_key.clone(), snapshot.fragments);
    }

    let gateway_required = current_worker.is_some()
        || targeted
            .proxy_routes
            .iter()
            .any(|(project, _)| project.id == project_id)
        || gateway_fragments.contains_key(&file_name)
        || !worker_fragments.is_empty();
    Ok(Some(ActiveProjectGatewayImpact {
        gateway_required,
        current_worker,
        gateway_fragments,
        worker_fragments,
    }))
}

fn failed_worker_outside_target(
    paths: &PvPaths,
    active_impact: &ActiveProjectGatewayImpact<'_>,
) -> Result<bool> {
    let database = Database::open(paths)?;
    let tracked_workers = runtime_worker_tracks(paths)?;

    Ok(database
        .runtime_observed_states()?
        .into_iter()
        .filter(|state| state.status == RuntimeObservedStatus::Failed)
        .filter_map(|state| state.subject.into_worker_key())
        .any(|runtime_key| {
            tracked_workers.contains(&runtime_key)
                && !active_impact.is_current_worker(&runtime_key)
                && !active_impact.worker_fragments.contains_key(&runtime_key)
        }))
}

fn active_worker_plan(
    database: &Database,
    runtime_key: &str,
) -> Result<Option<PhpWorkerRuntimePlan>> {
    let Some(php_track) = canonical_worker_track(runtime_key)? else {
        return Ok(None);
    };
    let Some(port) = PortAssignment::worker_port(&database.assigned_ports()?, runtime_key) else {
        return Ok(None);
    };
    Ok(Some(PhpWorkerRuntimePlan {
        php_track,
        runtime_key: runtime_key.to_owned(),
        port,
        projects: Vec::new(),
    }))
}

fn canonical_worker_track(runtime_key: &str) -> Result<Option<String>> {
    let mut components = runtime_key.split('+');
    let track = components.next().unwrap_or_default();
    let extensions = components.map(str::to_owned).collect::<Vec<_>>();
    Ok((state::php_runtime_key(track, &extensions)? == runtime_key).then(|| track.to_owned()))
}

fn verified_active_worker_config(
    paths: &PvPaths,
    database: &Database,
    worker: &PhpWorkerRuntimePlan,
) -> Result<Option<ActiveRuntimeConfigSnapshot>> {
    let spec = installed_worker_release(database, &worker.php_track).and_then(|release| {
        release
            .map(|release| worker_process_spec(paths, worker, &release))
            .transpose()
    });
    let spec = match spec {
        Ok(Some(spec)) => spec,
        // System reconciliation can report this worker's failure and still repair its peers.
        Ok(None) | Err(DaemonError::Resources(_)) => return Ok(None),
        Err(error) => return Err(error),
    };

    verified_active_runtime_config(
        paths,
        &spec,
        &paths.worker_projects_config_dir(&worker.runtime_key),
    )
}

fn verified_active_runtime_config(
    paths: &PvPaths,
    spec: &ProcessSpec,
    fragments_directory: &Utf8Path,
) -> Result<Option<ActiveRuntimeConfigSnapshot>> {
    if let Some(runtime) = supervisor::verify_ownership(paths, spec)?
        && !runtime.replacement_required()
        && let Some(fingerprint) = runtime.applied_config_fingerprint()
    {
        verified_runtime_config_snapshot(&spec.config_path, fragments_directory, fingerprint)
    } else {
        Ok(None)
    }
}

fn verified_recorded_applied_runtime_config(
    paths: &PvPaths,
    spec: &ProcessSpec,
    fragments_directory: &Utf8Path,
) -> Result<Option<ActiveRuntimeConfigSnapshot>> {
    let Some(RecordedConfigFingerprint::Applied(recorded_fingerprint)) =
        supervisor::recorded_config_fingerprint(paths, spec)?
    else {
        return Ok(None);
    };
    verified_runtime_config_snapshot(
        &spec.config_path,
        fragments_directory,
        &recorded_fingerprint,
    )
}

fn verified_runtime_config_snapshot(
    root_path: &Utf8Path,
    fragments_directory: &Utf8Path,
    recorded_fingerprint: &str,
) -> Result<Option<ActiveRuntimeConfigSnapshot>> {
    Ok(
        active_runtime_config_snapshot(root_path, fragments_directory)?.filter(|snapshot| {
            runtime_config_fingerprint(&snapshot.root, &snapshot.fragments) == recorded_fingerprint
        }),
    )
}

fn active_runtime_config_snapshot(
    root_path: &Utf8Path,
    fragments_directory: &Utf8Path,
) -> Result<Option<ActiveRuntimeConfigSnapshot>> {
    let Some(root) = read_active_root(root_path)? else {
        return Ok(None);
    };
    let mut fragments = BTreeMap::new();
    for path in read_directory_paths(fragments_directory, FileType::is_file)? {
        if path.extension() != Some("Caddyfile") {
            continue;
        }
        let Some(file_name) = path.file_name() else {
            continue;
        };
        let Some(content) = read_active_fragment(&path)? else {
            return Ok(None);
        };
        fragments.insert(file_name.to_owned(), content);
    }

    Ok(Some(ActiveRuntimeConfigSnapshot { root, fragments }))
}

fn persisted_project_runtime(project: &ProjectRecord) -> Result<Option<(String, String)>> {
    let Some(track) = &project.php_runtime.track else {
        return Ok(None);
    };
    let runtime_key = state::php_runtime_key(track, &project.php_runtime.loaded_extensions)?;
    Ok(Some((track.clone(), runtime_key)))
}

fn resolve_project_root(project_root: &Utf8Path, config: &ProjectConfig) -> Result<Utf8PathBuf> {
    if let Some(root) = &config.root {
        return Ok(project_root.join(root));
    }

    let public_root = project_root.join("public");
    if fs::path_is_directory(&public_root)? {
        Ok(public_root)
    } else {
        Ok(project_root.to_path_buf())
    }
}

fn append_persisted_runtime_project(
    paths: &PvPaths,
    database: &mut Database,
    projects_by_runtime_key: &mut BTreeMap<String, PhpWorkerRuntimePlan>,
    proxy_routes: &mut Vec<(RuntimeProject, u16)>,
    project: ProjectRecord,
    config_valid: bool,
) -> Result<()> {
    if project.proxy_port.is_some() && !fs::path_is_directory(&project.path)? {
        return Ok(());
    }
    let primary_hostname = project.served_hostname()?;
    let file_name = project_config_file_name(&project.id);
    let gateway_fragment =
        fs::read_optional_to_string(&paths.gateway_projects_config_dir().join(&file_name))?;
    // Project Apply records the new PHP runtime before the Gateway switches upstreams.
    // A failed switch can leave the previous proxy route active.
    let (track, runtime_key) = if let Some(fragment) = gateway_fragment {
        match saved_project_upstream(paths, database, &project, &file_name, &fragment)? {
            Some(GatewayUpstream::Proxy(port)) => {
                proxy_routes.push((RuntimeProject::from_record(project, false)?, port));
                return Ok(());
            }
            Some(GatewayUpstream::Php(runtime_key)) => {
                let Some(track) = canonical_worker_track(&runtime_key)? else {
                    return Ok(());
                };
                (track, runtime_key)
            }
            None => return Ok(()),
        }
    } else {
        // A valid config can still be waiting for its mode or upstream to be applied.
        if !config_valid {
            return Ok(());
        }
        if let Some(port) = project.proxy_port {
            proxy_routes.push((RuntimeProject::from_record(project, true)?, port));
            return Ok(());
        }
        let Some((track, runtime_key)) = persisted_project_runtime(&project)? else {
            return Ok(());
        };
        if let Some(fragment) = fs::read_optional_to_string(
            &paths
                .worker_projects_config_dir(&runtime_key)
                .join(&file_name),
        )? {
            let Some(port) = PortAssignment::worker_port(&database.assigned_ports()?, &runtime_key)
            else {
                return Ok(());
            };
            if !worker_project_sites_match(&fragment, primary_hostname, port)? {
                return Ok(());
            }
        }
        (track, runtime_key)
    };
    append_runtime_project(
        database,
        projects_by_runtime_key,
        track,
        runtime_key,
        RuntimeProject::from_record(project, false)?,
    )
}

// The profile store is shared across PHP tracks. Check both directions
// under the route lock: admitting a recording and activating a worker.
fn require_protected_sites(key: &str, sites: &ProjectFragments) -> Result<()> {
    for site in sites.values() {
        // Only PV-generated fragments are imported. This includes preserved
        // routes which can predate the installed worker's file server.
        if !site
            .lines()
            .any(|line| matches!(line.trim(), "fs pv_public" | "respond 404"))
        {
            return Err(DaemonError::Profile(format!(
                "PHP worker {key} cannot protect saved profiles. Run `pv php:update` and check `pv status`"
            )));
        }
    }
    Ok(())
}

fn check_worker_storage(paths: &PvPaths, key: &str, sites: &ProjectFragments) -> Result<()> {
    if let Err(error) = require_protected_sites(key, sites)
        && !fs::read_dir_paths(&paths.profiles())?.is_empty()
    {
        return Err(error);
    }
    Ok(())
}

fn route_unavailable() -> DaemonError {
    DaemonError::Profile("the PHP route is not ready for profiling. Check `pv status` and retry when the Project is served".into())
}

// A promoted tree can outlive a failed reload. The files alone cannot
// prove which Project a running worker has actually stopped serving.
fn applied_routes(
    paths: &PvPaths,
    metadata: &Utf8Path,
    root: &Utf8Path,
    directory: &Utf8Path,
) -> Result<(OwnedRuntime, ProjectFragments)> {
    let runtime = supervisor::adopt_recorded(paths, metadata)?
        .filter(|runtime| runtime.has_applied_desired_config())
        .ok_or_else(route_unavailable)?;
    let fingerprint = runtime
        .applied_config_fingerprint()
        .ok_or_else(route_unavailable)?;
    let config = verified_runtime_config_snapshot(root, directory, fingerprint)?
        .ok_or_else(route_unavailable)?;
    Ok((runtime, config.fragments))
}

/// Check every live worker before writing a CLI or web recording.
pub(crate) fn profile_workers(
    paths: &PvPaths,
) -> Result<Vec<(String, OwnedRuntime, ProjectFragments)>> {
    let mut workers = Vec::new();
    for key in runtime_worker_tracks(paths)? {
        let metadata = paths.worker_runtime_metadata(&key);
        if !supervisor::subject_runtime_is_live(paths, &metadata)? {
            // A monitor can exit before the worker it supervised.
            let subject = supervisor::monitor_subject(paths, &metadata)?;
            supervisor::require_no_unmonitored_runtime(paths, &metadata, &subject)?;
            continue;
        }
        let (runtime, sites) = applied_routes(
            paths,
            &metadata,
            &paths.worker_root_config(&key),
            &paths.worker_projects_config_dir(&key),
        )?;
        require_protected_sites(&key, &sites)?;
        workers.push((key, runtime, sites));
    }
    Ok(workers)
}

/// During a track change, two workers may temporarily contain the same
/// site. Only arm a rule after the Gateway and the sole worker agree.
pub(crate) fn profile_worker(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    worker: &str,
    release: &Utf8Path,
) -> Result<u32> {
    let filename = project_config_file_name(&project.id);
    let (_, sites) = applied_routes(
        paths,
        &paths.gateway_runtime_metadata(),
        &paths.gateway_root_config(),
        &paths.gateway_projects_config_dir(),
    )?;
    let fragment = sites.get(&filename).ok_or_else(route_unavailable)?;
    let upstream = saved_project_upstream(paths, database, project, &filename, fragment)?;
    if !matches!(upstream, Some(GatewayUpstream::Php(key)) if key == worker) {
        return Err(route_unavailable());
    }

    let mut pid = None;
    for (key, runtime, projects) in profile_workers(paths)? {
        if projects.contains_key(&filename) {
            if key != worker || !runtime.uses_current_artifact(release) {
                return Err(route_unavailable());
            }
            pid = Some(runtime.pid());
        }
    }
    pid.ok_or_else(route_unavailable)
}

fn saved_project_upstream(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    file_name: &str,
    gateway_fragment: &str,
) -> Result<Option<GatewayUpstream<String>>> {
    let (Some(upstream), Some(hostname)) = (
        generated_gateway_upstream(gateway_fragment),
        project.primary_hostname.as_deref(),
    ) else {
        return Ok(None);
    };
    if !gateway_project_sites_match(gateway_fragment, hostname, upstream)? {
        return Ok(None);
    }
    match upstream {
        GatewayUpstream::Proxy(port) => {
            if !fs::path_is_directory(&project.path)? {
                return Ok(None);
            }
            match database.validate_project_proxy_port(&project.id, port) {
                Ok(()) => Ok(Some(GatewayUpstream::Proxy(port))),
                Err(
                    StateError::ProjectProxyPortCollision { .. }
                    | StateError::ProjectProxyPortReserved { .. },
                ) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }
        GatewayUpstream::Php(port) => {
            for assignment in database.assigned_ports()? {
                if assignment.port == port
                    && let PortOwner::PhpWorker {
                        php_runtime_key: key,
                    } = assignment.owner
                {
                    return Ok(
                        saved_worker_matches(paths, &key, file_name, hostname, port)?
                            .then_some(GatewayUpstream::Php(key)),
                    );
                }
            }
            Ok(None)
        }
    }
}

fn saved_worker_matches(
    paths: &PvPaths,
    runtime_key: &str,
    file_name: &str,
    hostname: &str,
    port: u16,
) -> Result<bool> {
    let path = paths
        .worker_projects_config_dir(runtime_key)
        .join(file_name);
    let Some(fragment) = fs::read_optional_to_string(&path)? else {
        return Ok(false);
    };
    worker_project_sites_match(&fragment, hostname, port)
}

fn generated_gateway_upstream(gateway_fragment: &str) -> Option<GatewayUpstream> {
    gateway_fragment.lines().find_map(|line| {
        let target = line.strip_prefix("    reverse_proxy 127.0.0.1:")?;
        let worker_target = target.strip_suffix(" {");
        let port = worker_target
            .unwrap_or(target)
            .parse()
            .ok()
            .filter(|port| *port != 0)?;
        Some(if worker_target.is_some() {
            GatewayUpstream::Php(port)
        } else {
            GatewayUpstream::Proxy(port)
        })
    })
}

fn append_runtime_project(
    database: &mut Database,
    projects_by_runtime_key: &mut BTreeMap<String, PhpWorkerRuntimePlan>,
    track: String,
    runtime_key: String,
    runtime_project: RuntimeProject,
) -> Result<()> {
    match projects_by_runtime_key.entry(runtime_key.clone()) {
        btree_map::Entry::Occupied(mut entry) => {
            entry.get_mut().projects.push(runtime_project);
        }
        btree_map::Entry::Vacant(entry) => {
            let port_assignment =
                database.assign_php_worker_port(&runtime_key, loopback_tcp_port_available)?;

            entry.insert(PhpWorkerRuntimePlan {
                php_track: track,
                runtime_key,
                port: port_assignment.port,
                projects: vec![runtime_project],
            });
        }
    }

    Ok(())
}

struct DesiredRuntimeConfigTree {
    active_dir: Utf8PathBuf,
    candidate_dir: Utf8PathBuf,
    active_content: String,
    candidate_content: String,
    fragments: ProjectFragments,
    fingerprint: String,
}

fn desired_gateway_config(
    paths: &PvPaths,
    spec: &ProcessSpec,
    plan: &RuntimePlan,
    preserved_fragments: Option<&ProjectFragments>,
) -> Result<DesiredRuntimeConfigTree> {
    let active_dir = paths.gateway_projects_config_dir();
    let mut fragments = ProjectFragments::new();

    for (route, upstream) in gateway_project_routes(plan) {
        let file_name = project_config_file_name(&route.id);
        let content = if route.render_config {
            Some(render_gateway_project_config(
                paths,
                &route.primary_hostname,
                upstream,
            )?)
        } else {
            preserved_fragment(&active_dir, &file_name, preserved_fragments, "Gateway")?
        };
        if let Some(content) = content {
            fragments.insert(file_name, content);
        }
    }
    render_gateway_tree(paths, spec, fragments)
}

fn gateway_storage_path(paths: &PvPaths, spec: &ProcessSpec) -> Utf8PathBuf {
    let fingerprint = spec
        .config_fingerprint
        .as_deref()
        .expect("a Gateway spec identifies its CA");
    paths.certificates().join(format!("caddy-{fingerprint}"))
}

fn render_gateway_tree(
    paths: &PvPaths,
    spec: &ProcessSpec,
    mut fragments: ProjectFragments,
) -> Result<DesiredRuntimeConfigTree> {
    let storage = gateway_storage_path(paths, spec);
    enforce_project_bind_policy(&mut fragments, GATEWAY_HTTPS_LISTENER);
    let import_project_configs = !fragments.is_empty();
    render_config_tree(
        paths.gateway_projects_config_dir(),
        fragments,
        import_project_configs,
        |dir| render_gateway_config(paths, &storage, dir),
    )
}

fn desired_worker_config(
    paths: &PvPaths,
    worker: &PhpWorkerRuntimePlan,
    preserved_fragments: Option<&ProjectFragments>,
    moved_fragments: ProjectFragments,
    profiling: bool,
) -> Result<DesiredRuntimeConfigTree> {
    let active_dir = paths.worker_projects_config_dir(&worker.runtime_key);
    let mut fragments = ProjectFragments::new();

    for project in &worker.projects {
        let file_name = project_config_file_name(&project.id);
        let content = if project.render_config {
            Some(render_worker_site(
                &project.primary_hostname,
                &project.root,
                worker.port,
                profiling.then_some(&project.id),
                Some(paths),
            )?)
        } else {
            preserved_fragment(&active_dir, &file_name, preserved_fragments, "PHP worker")?
        };
        if let Some(content) = content {
            fragments.insert(file_name, content);
        }
    }
    // Only this worker's own projects enable the import. Moved sites stay available
    // while the Gateway still points here, but can't activate an otherwise idle worker.
    let import_project_configs = !fragments.is_empty();
    fragments.extend(moved_fragments);
    enforce_project_bind_policy(&mut fragments, "127.0.0.1");
    let admin_socket = paths.worker_admin_socket(&worker.runtime_key);
    render_config_tree(active_dir, fragments, import_project_configs, |dir| {
        render_php_worker_config(&admin_socket, worker.port, dir)
    })
}

fn render_config_tree(
    active_dir: Utf8PathBuf,
    fragments: ProjectFragments,
    import_project_configs: bool,
    render: impl Fn(Option<&Utf8Path>) -> Result<String>,
) -> Result<DesiredRuntimeConfigTree> {
    let candidate_dir = candidate_config_dir_for(&active_dir);
    let active_content = render(import_project_configs.then_some(&active_dir))?;
    let candidate_content = render(import_project_configs.then_some(&candidate_dir))?;
    let fingerprint = runtime_config_fingerprint(&active_content, &fragments);

    Ok(DesiredRuntimeConfigTree {
        active_dir,
        candidate_dir,
        active_content,
        candidate_content,
        fragments,
        fingerprint,
    })
}

/// Use the same process spec to verify and then reconcile this worker. Keep the previous
/// fragments of Projects that now use another upstream under the same
/// hostname, while the committed Gateway still sends that hostname here, or can't be verified. The
/// worker keeps serving them until the Gateway switches, so a new worker that fails to start leaves
/// the site working where it was. A renamed Project keeps nothing, so no hostname is defined twice.
fn prepare_worker_switch(
    paths: &PvPaths,
    destinations: &BTreeMap<String, (&RuntimeProject, GatewayUpstream)>,
    worker: &PhpWorkerRuntimePlan,
    release: &Utf8Path,
    previous_gateway: Option<&ActiveRuntimeConfigSnapshot>,
) -> Result<(ProcessSpec, ProjectFragments)> {
    let spec = worker_process_spec(paths, worker, release)?;
    let Some(snapshot) = verified_recorded_applied_runtime_config(
        paths,
        &spec,
        &paths.worker_projects_config_dir(&worker.runtime_key),
    )?
    else {
        return Ok((spec, ProjectFragments::new()));
    };
    let mut moved_fragments = BTreeMap::new();
    for (file_name, content) in snapshot.fragments {
        // Assigned ports are unique. A proxy on the same port is still a different upstream.
        if let Some(&(project, upstream)) = destinations.get(&file_name)
            && upstream != GatewayUpstream::Php(worker.port)
            && worker_project_sites_match(&content, &project.primary_hostname, worker.port)?
            && previous_gateway.is_none_or(|gateway| {
                gateway
                    .fragments
                    .get(&file_name)
                    .and_then(|fragment| generated_gateway_upstream(fragment))
                    == Some(GatewayUpstream::Php(worker.port))
            })
        {
            moved_fragments.insert(file_name, content);
        }
    }
    Ok((spec, moved_fragments))
}

fn enforce_project_bind_policy(fragments: &mut ProjectFragments, bind: &str) {
    // Preserved routes keep their last valid roots, but use PV's current bind policy.
    // Change desired bytes before fingerprinting; rollback still uses the exact backup.
    for content in fragments.values_mut() {
        *content = content
            .split_inclusive('\n')
            .map(|line| {
                let directive = line.trim_start();
                if directive.split_whitespace().next() == Some("bind") {
                    let indent = &line[..line.len() - directive.len()];
                    let newline = if line.ends_with('\n') { "\n" } else { "" };
                    format!("{indent}bind {bind}{newline}")
                } else {
                    line.to_owned()
                }
            })
            .collect();
    }
}

async fn promote_runtime_config_tree(
    paths: &PvPaths,
    spec: &ProcessSpec,
    desired: &DesiredRuntimeConfigTree,
) -> Result<PromotedConfigTree> {
    let directory = &desired.candidate_dir;
    let candidate = ConfigEntry::Fragments.guard(paths, directory);
    let result = async {
        // The guard removes this private tree on failure. Only the complete, validated
        // directory is promoted, so each file can be created exclusively in place.
        fs::remove_dir_all_if_exists(directory)?;
        fs::ensure_user_dir(directory)?;
        for (name, content) in &desired.fragments {
            let path = directory.join(name);
            let mut file = fs::create_new_file(&path)?;
            fs::secure_sensitive_file(&path)?;
            file.write_all(content.as_bytes())
                .and_then(|()| retry_on_intr(|| fsync(&file)).map_err(io::Error::from))
                .map_err(|source| pv_fs::Error::new(&path, source))?;
        }
        // On macOS sync_all issues F_FULLFSYNC. One directory flush covers every
        // file already fsynced on the same device (fcntl(2)).
        pv_fs::sync_directory(directory)?;
        promote_validated_config_tree(
            paths,
            &spec.config_path,
            &desired.candidate_content,
            &desired.active_content,
            &desired.active_dir,
            directory,
            async |candidate| validate_config(paths, spec, candidate).await,
        )
        .await
    }
    .await;
    candidate.finish(result)
}

async fn reconcile_unchanged_runtime(
    paths: &PvPaths,
    spec: &ProcessSpec,
    readiness: &RuntimeReadinessPlan,
    desired: &DesiredRuntimeConfigTree,
) -> Result<bool> {
    let config_path = &spec.config_path;
    let matching_runtime = || {
        supervisor::verify_ownership(paths, spec)
            .ok()
            .flatten()
            .filter(|runtime| {
                !runtime.replacement_required()
                    && runtime.applied_config_fingerprint() == Some(desired.fingerprint.as_str())
            })
    };
    if matching_runtime().is_none() {
        return Ok(false);
    }

    if !readiness.check.is_ready(&READINESS_PROBE_TIMEOUT).await {
        return Ok(false);
    }

    if active_runtime_config_matches(config_path, desired).unwrap_or(false) {
        harden_generated_runtime_config(config_path, desired)?;
    } else if restore_generated_runtime_config(config_path, desired).is_err() {
        return Ok(false);
    }

    // Recheck ownership after probing and repairing the on-disk tree.
    let Some(runtime) = matching_runtime() else {
        return Ok(false);
    };

    Ok(runtime.has_applied_desired_config()
        || matches!(Applied(&desired.fingerprint).record(paths, spec), Ok(true)))
}

async fn reconcile_runtime(
    paths: &PvPaths,
    spec: ProcessSpec,
    readiness: RuntimeReadinessPlan,
    desired: DesiredRuntimeConfigTree,
    gateway_listeners: Option<&GatewayListenerHolder>,
) -> Result<()> {
    if reconcile_unchanged_runtime(paths, &spec, &readiness, &desired).await? {
        return Ok(());
    }

    let promoted = promote_runtime_config_tree(paths, &spec, &desired).await?;
    let activation = RuntimeActivation {
        paths,
        spec: &spec,
        readiness: &readiness,
        fingerprint: &desired.fingerprint,
    };
    let mut previous_fingerprint = None;
    let result = match supervisor::verify_ownership(paths, &spec) {
        Ok(Some(runtime))
            if !runtime.replacement_required()
                && promoted.previous_root_content().is_some_and(|config| {
                    runtime_config_uses_admin_endpoint(config, &readiness.admin_endpoint)
                }) =>
        {
            previous_fingerprint = runtime.applied_config_fingerprint().map(str::to_owned);
            activation.reload().await
        }
        Ok(_) => {
            activation
                .start(gateway_listeners.map(|holder| (holder, &desired)))
                .await
        }
        Err(error) => Err(error.into()),
    };

    let outcome = match result {
        Ok(()) => Ok(()),
        // An uncertain load keeps the desired tree and its pending marker for the next reconciliation.
        Err(PreservePending(error)) => Err(error),
        Err(Rollback {
            error,
            restore_marker,
        }) => {
            let rollback = promoted.rollback().and_then(|()| {
                if restore_marker {
                    // A rejected or undelivered load leaves Caddy on its previous config.
                    activation.record(Restored(previous_fingerprint.as_deref()))?;
                }
                Ok(())
            });
            return Err(match rollback {
                Ok(()) => error,
                Err(rollback_error) => CaddyAdminError::rollback_failed(
                    CaddyAdminOperation::Readiness,
                    error,
                    rollback_error,
                ),
            });
        }
    };

    if let Err(error) = promoted.cleanup() {
        structured_log::runtime_config_cleanup_failed(paths, &spec.name, &error);
    }
    outcome
}

fn runtime_config_uses_admin_endpoint(config: &str, endpoint: &Utf8Path) -> bool {
    let expected = format!("admin \"unix/{endpoint}|0600\"");

    config.lines().any(|line| line.trim() == expected)
}

struct RuntimeActivation<'a> {
    paths: &'a PvPaths,
    spec: &'a ProcessSpec,
    readiness: &'a RuntimeReadinessPlan,
    fingerprint: &'a str,
}

type ActivationResult = std::result::Result<(), RuntimeTransactionError>;

enum StartReadiness<'a> {
    Ready,
    RetryCertificate(&'a DesiredRuntimeConfigTree),
}

// Caddy sends this alert when the certificate is unavailable. A trust or
// hostname verification error must never trigger a reload.
fn internal_tls_alert(error: &DaemonError) -> bool {
    let DaemonError::Io(error) = error else {
        return false;
    };
    matches!(
        error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<rustls::Error>()),
        Some(rustls::Error::AlertReceived(
            rustls::AlertDescription::InternalError
        ))
    )
}

// Caddy's error log survives restarts. Only consider complete entries appended
// after the old process stopped, and never infer a failed issuance from silence.
struct GatewayStart<'a> {
    desired: &'a DesiredRuntimeConfigTree,
    started: SystemTime,
    log: Utf8PathBuf,
    identity: Option<(u64, u64)>,
    offset: AtomicU64,
}

impl<'a> GatewayStart<'a> {
    fn checkpoint(paths: &PvPaths, desired: &'a DesiredRuntimeConfigTree) -> Option<Self> {
        let log = paths.gateway_error_log();
        let previous = pv_fs::optional(pv_fs::symlink_metadata(&log)).ok()?;
        Some(Self {
            desired,
            started: clock::system_time(),
            log,
            identity: previous.as_ref().map(|entry| (entry.dev(), entry.ino())),
            offset: AtomicU64::new(previous.map_or(0, |entry| entry.len())),
        })
    }

    fn new_log_entries(&self) -> Option<String> {
        let entry = pv_fs::symlink_metadata(&self.log).ok()?;
        let offset = self.offset.load(Ordering::Relaxed);
        // A large site batch may still be making progress. Leave it alone, and
        // keep the normal readiness budget on rotation or ambiguous evidence.
        if !entry.is_file()
            || entry.len() <= offset
            || self
                .identity
                .is_some_and(|id| id != (entry.dev(), entry.ino()))
            || clock::system_time()
                .duration_since(entry.modified().ok()?)
                .ok()?
                < GATEWAY_CERTIFICATE_GRACE.duration()
        {
            return None;
        }
        let mut file = pv_fs::open_file(&self.log).ok()?;
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut lines = String::new();
        (&mut file)
            .take(entry.len() - offset)
            .read_to_string(&mut lines)
            .ok()?;
        let read = file.metadata().ok()?;
        if (entry.dev(), entry.ino(), entry.len()) != (read.dev(), read.ino(), read.len())
            || !lines.ends_with('\n')
        {
            return None;
        }
        self.offset.store(entry.len(), Ordering::Relaxed);
        Some(lines)
    }

    fn certificate_retry_misses_deadline(&self, service_deadline: SystemTime) -> bool {
        let Some(lines) = self.new_log_entries() else {
            return false;
        };
        // CertMagic names the failed certificate in the error prefix. A later
        // event for that name (e.g. successful issuance) supersedes the failure.
        let prefix = format!("[{GATEWAY_HEALTH_HOSTNAME}] Obtain: ");
        for line in lines
            .lines()
            .rev()
            .filter(|line| line.contains(GATEWAY_HEALTH_HOSTNAME))
        {
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                return false;
            };
            if record["logger"] != "tls.obtain" {
                continue;
            }
            if record["identifier"] == GATEWAY_HEALTH_HOSTNAME {
                return false;
            }
            if record["error"]
                .as_str()
                .is_some_and(|error| error.starts_with(&prefix))
            {
                // A rotated or restored log can contain old events at new offsets.
                let time = record["ts"]
                    .as_f64()
                    .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                    .and_then(|elapsed| SystemTime::UNIX_EPOCH.checked_add(elapsed));
                return time
                    .filter(|at| (self.started..=clock::system_time()).contains(at))
                    .and_then(|at| {
                        at.checked_add(CERTIFICATE_RETRY_DELAY + CERTIFICATE_RETRY_COMPLETION)
                    })
                    .is_some_and(|completion| completion >= service_deadline)
                    && record["level"] == "error"
                    && record["msg"] == "will retry"
                    && record["attempt"] == 1
                    && record["retrying_in"] == CERTIFICATE_RETRY_DELAY.as_secs();
            }
        }
        false
    }
}

impl RuntimeActivation<'_> {
    fn record(&self, update: ConfigUpdate<'_>) -> Result<()> {
        require_owned(self.spec, update.record(self.paths, self.spec)?)
    }

    fn commit(&self) -> ActivationResult {
        self.record(Applied(self.fingerprint))
            .map_err(PreservePending)
    }

    async fn reload(&self) -> ActivationResult {
        let (paths, spec) = (self.paths, self.spec);
        require_owned(spec, supervisor::verify_ownership(paths, spec)?.is_some())?;
        let content = pv_fs::read_bytes(&spec.config_path)
            .map_err(|error| DaemonError::from(error.source))?;
        self.record(Pending(self.fingerprint))?;
        self.load(&content, None).await
    }

    async fn load(&self, content: &[u8], starting: Option<ManagedProcess>) -> ActivationResult {
        // Only a fresh Gateway retries the same configuration. It has never
        // been ready, so a definite failure still belongs to startup cleanup.
        let mode = if starting.is_some() {
            CaddyLoad::Force
        } else {
            CaddyLoad::IfChanged
        };
        if let Err(error) = load_caddyfile(&self.readiness.admin_endpoint, content, mode).await {
            if matches!(error, CaddyAdminError::RequestOutcomeUnknown { .. }) {
                return Err(PreservePending(error.into()));
            }
            if let Some(process) = starting {
                return Err(self.cleanup_failed_start(process, error.into()).await);
            }
            return Err(Rollback {
                error: error.into(),
                restore_marker: true,
            });
        }
        self.verify().map_err(PreservePending)?;
        let check = &self.readiness.check;
        if let Err(error) = check
            .wait_while(
                &RUNTIME_RELOAD_READINESS_TIMEOUT,
                || self.verify(),
                |check| format!("{check:?}"),
                || check.probe_once(),
            )
            .await
        {
            if let Some(process) = starting
                && matches!(error, DaemonError::ReadinessTimedOut { .. })
            {
                return Err(self.cleanup_failed_start(process, error).await);
            }
            return Err(PreservePending(error));
        }
        self.verify().map_err(PreservePending)?;
        self.commit()
    }

    async fn start(
        &self,
        gateway: Option<(&GatewayListenerHolder, &DesiredRuntimeConfigTree)>,
    ) -> ActivationResult {
        let (paths, spec, readiness) = (self.paths, self.spec, self.readiness);
        // Whatever monitor the subject still has, including one a cancelled start left with no record.
        let stopped_own_runtime = supervisor::stop_subject(paths, &spec.metadata_path).await?;
        // The Gateway's listeners are verified PV sockets, so only a worker's port can be foreign.
        if gateway.is_none()
            && !stopped_own_runtime
            && foreign_listener_is_ready(&readiness.check).await
        {
            return Err(DaemonError::unexpected(format!(
                "runtime `{}` is listening but no PV-owned process could be verified",
                spec.name
            ))
            .into());
        }

        fs::remove_file_if_exists(&readiness.admin_endpoint).map_err(DaemonError::from)?;
        let checkpoint = gateway.and_then(|(_, desired)| GatewayStart::checkpoint(paths, desired));
        let process = match gateway {
            // Bound only now, once the previous Gateway has released the ports.
            Some((holder, _)) => {
                let listeners = holder.for_start()?;
                supervisor::start_gateway(paths, spec, &listeners).await?
            }
            None => supervisor::start(paths, spec).await?,
        };
        let ready = async {
            if !Pending(self.fingerprint).record(paths, spec)? {
                // A runtime that exits right after it starts is no longer PV's to mark.
                return Err(if process.has_exited()? {
                    runtime_exited_before_readiness_error(&spec.name)
                } else {
                    CaddyAdminError::runtime_ownership_changed(&spec.name).into()
                });
            }
            let readiness = self
                .wait_for_start(&process, checkpoint)
                .await
                .inspect_err(|error| {
                    record_runtime_readiness_diagnostics(paths, spec, &process, error)
                })?;
            if process.has_exited()? {
                return Err(runtime_exited_before_readiness_error(&spec.name));
            }
            if let StartReadiness::RetryCertificate(desired) = readiness {
                if !active_runtime_config_matches(&spec.config_path, desired)? {
                    return Err(DaemonError::unexpected(
                        "Gateway config changed while waiting for its health certificate",
                    ));
                }
                self.verify()?;
            }
            Ok(readiness)
        }
        .await;
        match ready {
            Err(error) => Err(self.cleanup_failed_start(process, error).await),
            Ok(StartReadiness::Ready) => self.commit(),
            Ok(StartReadiness::RetryCertificate(desired)) => {
                self.load(desired.active_content.as_bytes(), Some(process))
                    .await
            }
        }
    }

    async fn wait_for_start<'a>(
        &self,
        process: &ManagedProcess,
        gateway: Option<GatewayStart<'a>>,
    ) -> Result<StartReadiness<'a>> {
        // The admin and service probes each get their own start budget.
        let admin = async {
            wait_until_ready(
                &self.readiness.admin_endpoint,
                &RUNTIME_ADMIN_READINESS_TIMEOUT,
            )
            .await
            .map_err(DaemonError::from)
        };
        let name = &self.spec.name;
        wait_for_started_runtime_readiness(process, name, admin, OWNED_READINESS_POLL_INTERVAL)
            .await?;
        let check = &self.readiness.check;
        let certificate_grace = OnceLock::new();
        // Caddy can schedule the retry while PV is still waiting for the admin API.
        let service_deadline = clock::system_time() + RUNTIME_START_READINESS_TIMEOUT.duration();
        // Leave room for both the admin request and its readiness checks in the start budget.
        let retry_before = clock::now() + RUNTIME_START_READINESS_TIMEOUT.duration()
            - CADDY_ADMIN_REQUEST_TIMEOUT.duration()
            - RUNTIME_RELOAD_READINESS_TIMEOUT.duration();
        let service = check.wait_while(
            &RUNTIME_START_READINESS_TIMEOUT,
            || self.verify(),
            |check| format!("{check:?}"),
            || async {
                let Err(error) = check.probe_once().await else {
                    return Ok(StartReadiness::Ready);
                };
                if let Some(start) = &gateway
                    && internal_tls_alert(&error)
                    && clock::now() < retry_before
                    && certificate_grace
                        .get_or_init(|| Deadline::after(&GATEWAY_CERTIFICATE_GRACE))
                        .is_expired()
                    && start.certificate_retry_misses_deadline(service_deadline)
                {
                    return Ok(StartReadiness::RetryCertificate(start.desired));
                }
                Err(error)
            },
        );
        wait_for_started_runtime_readiness(process, name, service, OWNED_READINESS_POLL_INTERVAL)
            .await
    }

    fn verify(&self) -> Result<()> {
        match supervisor::verify_ownership(self.paths, self.spec) {
            Ok(runtime) => require_owned(self.spec, runtime.is_some()),
            Err(error) => Err(CaddyAdminError::TaskFailed {
                operation: CaddyAdminOperation::Readiness,
                reason: error.to_string(),
            }
            .into()),
        }
    }

    async fn cleanup_failed_start(
        &self,
        process: ManagedProcess,
        readiness_error: DaemonError,
    ) -> RuntimeTransactionError {
        let (paths, spec) = (self.paths, self.spec);
        let failed = |error, cleanup| runtime_cleanup_failed_error(&spec.name, error, cleanup);
        if let Err(stop) = process.stop(Duration::from_secs(1)).await {
            // A process that may still be alive needs its promoted config and marker.
            // Only confirmed ownership loss lets us undo the promotion after a failed stop.
            match Pending(self.fingerprint).record(paths, spec) {
                Ok(false) => {}
                Ok(true) => return PreservePending(failed(readiness_error, stop)),
                Err(mark) => return PreservePending(failed(readiness_error, failed(stop, mark))),
            }
        }
        match fs::remove_file_if_exists(&spec.metadata_path) {
            Ok(()) => readiness_error,
            Err(error) => failed(readiness_error, error.into()),
        }
        .into()
    }
}

#[derive(Debug)]
enum RuntimeTransactionError {
    Rollback {
        error: DaemonError,
        restore_marker: bool,
    },
    PreservePending(DaemonError),
}

impl From<DaemonError> for RuntimeTransactionError {
    fn from(error: DaemonError) -> Self {
        Rollback {
            error,
            restore_marker: false,
        }
    }
}

fn require_owned(spec: &ProcessSpec, owned: bool) -> Result<()> {
    if owned {
        Ok(())
    } else {
        Err(CaddyAdminError::runtime_ownership_changed(&spec.name).into())
    }
}

async fn foreign_listener_is_ready(readiness: &ReadinessCheck) -> bool {
    // A foreign process wouldn't answer a worker's health route, so only ask whether its port is
    // taken.
    let port_check;
    let readiness = match readiness {
        ReadinessCheck::WorkerIdentity { host, port, .. } => {
            port_check = ReadinessCheck::Tcp {
                host: host.clone(),
                port: *port,
            };
            &port_check
        }
        readiness => readiness,
    };
    readiness.is_ready(&FOREIGN_LISTENER_PROBE_TIMEOUT).await
}

fn record_runtime_readiness_diagnostics(
    paths: &PvPaths,
    spec: &ProcessSpec,
    process: &ManagedProcess,
    error: &DaemonError,
) {
    let process_exited = match process.has_exited() {
        Ok(exited) => exited.to_string(),
        Err(error) => format!("unknown: {error}"),
    };
    structured_log::runtime_readiness_diagnostics(
        paths,
        &spec.name,
        &error.to_string(),
        &process_exited,
    );
}

fn gateway_project_routes(
    plan: &RuntimePlan,
) -> impl Iterator<Item = (&RuntimeProject, GatewayUpstream)> {
    let workers = plan.workers.values().flat_map(|worker| {
        worker
            .projects
            .iter()
            .map(|project| (project, GatewayUpstream::Php(worker.port)))
    });
    workers.chain(
        plan.proxy_routes
            .iter()
            .map(|(project, port)| (project, GatewayUpstream::Proxy(*port))),
    )
}

fn runtime_config_fingerprint(root: &str, fragments: &ProjectFragments) -> String {
    let mut hasher = Sha256::new();
    update_fingerprint_component(&mut hasher, RUNTIME_CONFIG_FINGERPRINT_SCHEME);
    update_fingerprint_component(&mut hasher, root.as_bytes());
    for (file_name, content) in fragments {
        update_fingerprint_component(&mut hasher, file_name.as_bytes());
        update_fingerprint_component(&mut hasher, content.as_bytes());
    }

    format!("sha256:v1:{:x}", hasher.finalize())
}

fn update_fingerprint_component(hasher: &mut Sha256, component: &[u8]) {
    hasher.update((component.len() as u64).to_be_bytes());
    hasher.update(component);
}

fn preserved_fragment(
    active_dir: &Utf8Path,
    file_name: &str,
    preserved: Option<&ProjectFragments>,
    runtime: &str,
) -> Result<Option<String>> {
    let Some(verified) = preserved else {
        return Ok(fs::read_optional_to_string(&active_dir.join(file_name))?);
    };
    let content = verified.get(file_name).ok_or_else(|| {
        DaemonError::unexpected(format!(
            "verified {runtime} config is missing preserved Project fragment `{file_name}`"
        ))
    })?;
    Ok(Some(content.clone()))
}

// The applied fingerprint was verified against the plan. Check the files themselves
// before deciding whether to repair the generated tree.
fn active_runtime_config_matches(
    config_path: &Utf8Path,
    desired: &DesiredRuntimeConfigTree,
) -> state::Result<bool> {
    if fs::read_to_string(config_path)? != desired.active_content {
        return Ok(false);
    }
    let mut found = 0;
    for path in fs::read_dir_paths(&desired.active_dir)? {
        if let Some(name) = path.file_name()
            && name.ends_with(".Caddyfile")
        {
            if desired.fragments.get(name) != Some(&fs::read_to_string(&path)?) {
                return Ok(false);
            }
            found += 1;
        }
    }
    Ok(found == desired.fragments.len())
}

fn restore_generated_runtime_config(
    config_path: &Utf8Path,
    desired: &DesiredRuntimeConfigTree,
) -> Result<()> {
    fs::remove_dir_all_if_exists(&desired.active_dir)?;
    write_project_config_fragments(&desired.active_dir, &desired.fragments)?;
    fs::write_sensitive_file(config_path, &desired.active_content)?;

    Ok(())
}

fn harden_generated_runtime_config(
    config_path: &Utf8Path,
    desired: &DesiredRuntimeConfigTree,
) -> Result<()> {
    let config_directory = config_path.parent().ok_or_else(|| {
        DaemonError::unexpected(format!(
            "generated config path `{config_path}` has no parent"
        ))
    })?;
    fs::ensure_user_dir(config_directory)?;
    fs::ensure_user_dir(&desired.active_dir)?;
    fs::secure_sensitive_file(config_path)?;
    for file_name in desired.fragments.keys() {
        fs::secure_sensitive_file(&desired.active_dir.join(file_name))?;
    }

    Ok(())
}

fn write_project_config_fragments(
    directory: &Utf8Path,
    fragments: &ProjectFragments,
) -> Result<()> {
    if fragments.is_empty() {
        fs::ensure_user_dir(directory)?;
    }
    for (file_name, content) in fragments {
        fs::write_sensitive_file(&directory.join(file_name), content)?;
    }

    Ok(())
}

async fn stop_worker_if_undemanded(paths: &PvPaths, runtime_key: &str) -> Result<()> {
    if Database::open(paths)?.php_runtime_is_demanded(runtime_key)? {
        return Ok(());
    }
    stop_stale_worker(
        paths,
        runtime_key,
        "PHP worker stopped; no Projects remain on this runtime",
    )
    .await
}

async fn stop_stale_worker(paths: &PvPaths, runtime_key: &str, reason: &str) -> Result<()> {
    supervisor::stop_subject(paths, &paths.worker_runtime_metadata(runtime_key)).await?;
    record_runtime_observed(
        paths,
        RuntimeSubject::php_worker(runtime_key),
        RuntimeObservedStatus::Stopped,
        Some(reason),
    )?;
    let mut database = Database::open(paths)?;
    database.release_port(PortOwner::PhpWorker {
        php_runtime_key: runtime_key.to_owned(),
    })?;

    fs::remove_file_if_exists(&paths.worker_admin_socket(runtime_key))?;
    fs::remove_dir_all_if_exists(&paths.worker_config_dir(runtime_key))?;
    fs::remove_file_if_exists(&paths.worker_runtime_metadata(runtime_key))?;

    Ok(())
}

fn project_config_file_name(project_id: &str) -> String {
    format!("{project_id}.Caddyfile")
}

fn candidate_config_dir_for(directory: &Utf8Path) -> Utf8PathBuf {
    let file_name = directory.file_name().unwrap_or("projects");
    let process_id = std::process::id();
    let counter = CANDIDATE_CONFIG_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);

    directory.with_file_name(format!("{file_name}.candidate.{process_id}.{counter}.tmp"))
}

fn runtime_worker_tracks(paths: &PvPaths) -> Result<BTreeSet<String>> {
    let mut tracks = BTreeSet::new();
    let records = read_directory_paths(&paths.run().join("workers"), FileType::is_file)?;
    let configs = read_directory_paths(&paths.config().join("workers"), FileType::is_dir)?;
    for (entries, suffix) in [(records, ".json"), (configs, "")] {
        for path in entries {
            if let Some(name) = path.file_name()
                && let Some(worker) = name.strip_prefix("php-")
                && let Some(track) = worker.strip_suffix(suffix)
            {
                tracks.insert(track.to_owned());
            }
        }
    }
    Ok(tracks)
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon Gateway reconciliation inspects generated runtime paths"
)]
fn read_directory_paths(
    directory: &Utf8Path,
    include: impl Fn(&FileType) -> bool,
) -> Result<Vec<Utf8PathBuf>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();

    for entry in entries {
        let entry = entry?;
        if !include(&entry.file_type()?) {
            continue;
        }
        let path = Utf8PathBuf::from_path_buf(entry.path()).map_err(|path| {
            DaemonError::unexpected(format!(
                "generated Gateway config path is not UTF-8: {path:?}"
            ))
        })?;
        paths.push(path);
    }

    Ok(paths)
}

fn runtime_cleanup_failed_error(
    runtime: &str,
    original: DaemonError,
    cleanup: DaemonError,
) -> DaemonError {
    DaemonError::RuntimeCleanupFailed {
        runtime: runtime.to_owned(),
        source: Box::new(original),
        cleanup: Box::new(cleanup),
    }
}

fn installed_gateway_spec(paths: &PvPaths) -> Result<Option<ProcessSpec>> {
    let tracks = Database::open(paths)?.managed_resource_tracks()?;
    let Some(artifact_path) = installed_release(&tracks, "caddy", "2") else {
        return Ok(None);
    };
    let adapter = caddy_adapter()?;

    adapter.validate_installation(artifact_path)?;

    gateway_process_spec(paths, &adapter.executable_path(artifact_path))
        .map(Some)
        .map_err(|error| record_primary_error(paths, RuntimeSubject::Gateway, error))
}

fn installed_worker_release(database: &Database, track: &str) -> Result<Option<Utf8PathBuf>> {
    let tracks = database.managed_resource_tracks()?;
    let Some(release) = installed_release(&tracks, "frankenphp", track) else {
        return Ok(None);
    };
    frankenphp_adapter()?.validate_installation(release)?;
    Ok(Some(release.to_owned()))
}

fn record_runtime_error(
    paths: &PvPaths,
    subject: RuntimeSubject,
    error: &DaemonError,
) -> Result<()> {
    record_runtime_observed(
        paths,
        subject,
        RuntimeObservedStatus::Failed,
        Some(&error.to_string()),
    )
}

/// Records a primary failure without letting a recording failure replace it: returns
/// the primary error alone, or the existing keyed aggregate when recording also fails.
fn record_primary_error(
    paths: &PvPaths,
    subject: RuntimeSubject,
    error: DaemonError,
) -> DaemonError {
    let runtime = match &subject {
        RuntimeSubject::Gateway => "gateway".to_owned(),
        RuntimeSubject::PhpWorker { php_track: key }
        | RuntimeSubject::PhpRuntimeWorker {
            php_runtime_key: key,
        } => format!("php-worker-{key}"),
        RuntimeSubject::Resource { name, track } => format!("{name}-{track}"),
    };
    match record_runtime_error(paths, subject, &error) {
        Ok(()) => error,
        Err(recording) => runtime_cleanup_failed_error(&runtime, error, recording),
    }
}

fn record_runtime_reconciled(paths: &PvPaths, subject: RuntimeSubject) -> Result<()> {
    record_runtime_observed(
        paths,
        subject,
        RuntimeObservedStatus::Running,
        Some(GATEWAY_RUNTIME_RECONCILED),
    )
}

fn record_runtime_observed(
    paths: &PvPaths,
    subject: RuntimeSubject,
    status: RuntimeObservedStatus,
    message: Option<&str>,
) -> Result<()> {
    let mut database = Database::open(paths)?;
    database.record_runtime_observed_snapshot(subject, status, message)?;

    Ok(())
}

fn caddyfile_arguments(action: &str, config_path: &Utf8Path) -> Vec<String> {
    vec![
        action.to_owned(),
        "--config".to_owned(),
        config_path.as_str().to_owned(),
        "--adapter".to_owned(),
        "caddyfile".to_owned(),
    ]
}

fn caddy_xdg_environment(paths: &PvPaths) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "XDG_CONFIG_HOME".to_owned(),
            paths.config().as_str().to_owned(),
        ),
        (
            "XDG_DATA_HOME".to_owned(),
            paths.certificates().as_str().to_owned(),
        ),
    ])
}

fn frankenphp_worker_environment(
    paths: &PvPaths,
    worker: &PhpWorkerRuntimePlan,
    artifact_root: &Utf8Path,
) -> Result<BTreeMap<String, String>> {
    let mut environment = caddy_xdg_environment(paths);
    // Persisted runtime keys can name extensions that the installed serving artifact lacks.
    let modules = if let Some((_, extensions)) = worker.runtime_key.split_once('+') {
        read_php_extension_metadata(artifact_root, "frankenphp")?
            .into_iter()
            .filter(|module| extensions.split('+').any(|name| name == module.name))
            .collect()
    } else {
        Vec::new()
    };
    environment.extend(resources::php_runtime_environment(
        paths,
        &worker.php_track,
        &worker.runtime_key,
        artifact_root,
        &modules,
    )?);

    let extension = artifact_root.join(resources::php_extensions::SPX_EXTENSION_PATH);
    if fs::path_is_file(&extension)? {
        // This overlay must never reach the ordinary php/composer shims.
        // Environment expansion keeps paths out of the ini grammar.
        let directory = paths.config().join("php-runtimes/spx/conf.d");
        let ini = directory.join("90-pv-profile.ini");
        let contents = "extension=\"${PV_SPX_EXTENSION}\"\nspx.data_dir=\"${PV_SPX_DIRECTORY}\"\n";
        if !fs::sensitive_file_matches(&ini, contents) {
            fs::write_sensitive_file(&ini, contents)?;
        }
        let scan = environment
            .get_mut("PHP_INI_SCAN_DIR")
            .expect("PHP always has a scan directory");
        scan.push(':');
        scan.push_str(directory.as_str());
        environment.insert("PV_SPX_EXTENSION".into(), extension.into_string());
        environment.insert("PV_SPX_DIRECTORY".into(), paths.profiles().into_string());
        // Never inherit activation variables from the login environment.
        for key in [
            "PV_SPX_ID",
            "PV_SPX_INDEX",
            "PV_SPX_METRICS",
            "PV_SPX_BUILTINS",
        ] {
            environment.insert(key.into(), String::new());
        }
    }

    Ok(environment)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use anyhow::Result;
    use camino::Utf8PathBuf;
    use insta::assert_debug_snapshot;
    use state::Database;
    use state::testing::{project_input, test_home};

    use crate::DaemonError;

    use super::{
        GATEWAY_HTTPS_LISTENER, GatewayScope, PhpWorkerRuntimePlan, RuntimeProject,
        combined_runtime_reconciliation_error, desired_worker_config, enforce_project_bind_policy,
        plan_gateway_projects,
    };
    use crate::gateway_config::promote_validated_config_tree;

    #[test]
    fn runtime_reconciliation_failures_are_sorted_by_runtime_key() -> Result<()> {
        let error = combined_runtime_reconciliation_error(vec![
            (
                "8.4+xdebug".to_owned(),
                DaemonError::UnexpectedProtocolResponse {
                    reason: "xdebug failed".to_owned(),
                },
            ),
            (
                "8.4+redis".to_owned(),
                DaemonError::UnexpectedProtocolResponse {
                    reason: "redis failed".to_owned(),
                },
            ),
        ]);

        match error {
            DaemonError::RuntimeReconciliationFailures { failures } => {
                let failures = failures
                    .iter()
                    .map(|(key, error)| format!("{key}: {error}"))
                    .collect::<Vec<_>>();
                assert_eq!(
                    failures,
                    [
                        "8.4+redis: daemon protocol error: redis failed",
                        "8.4+xdebug: daemon protocol error: xdebug failed",
                    ]
                );
            }
            error => anyhow::bail!("expected aggregate runtime failure, got {error:?}"),
        }

        Ok(())
    }

    #[test]
    fn targeted_runtime_plan_returns_config_error_for_invalid_project() -> Result<()> {
        let (tempdir, paths) = test_home()?;
        let project_path = tempdir.path().join("project");
        let config_path = project_path.join("pv.yml");
        state::fs::write_sensitive_file(&config_path, "php: [\n")?;
        let mut database = Database::open(&paths)?;
        let project = database
            .link_project(project_input(&project_path, "project.test", Some("8.4")))?
            .project;
        drop(database);

        assert!(matches!(
            plan_gateway_projects(
                &paths,
                GatewayScope::Project(&project.id),
                &mut BTreeSet::new()
            ),
            Err(crate::DaemonError::Config(_))
        ));

        Ok(())
    }

    /// A site an older PV rendered, preserved for an invalid Project, binds where its runtime now
    /// listens: the Gateway's inherited HTTPS listener, or a worker's loopback port.
    #[test]
    fn preserved_sites_bind_where_their_runtime_listens() {
        for (site, bind, expected) in [
            (
                "old.test {\n    bind 127.0.0.1\n    reverse_proxy 127.0.0.1:8000\n}\n",
                GATEWAY_HTTPS_LISTENER,
                "old.test {\n    bind fd/4\n    reverse_proxy 127.0.0.1:8000\n}\n",
            ),
            (
                "http://old.test:8000 {\n    bind 127.0.0.1 ::1\n    root * /project\n}\n",
                "127.0.0.1",
                "http://old.test:8000 {\n    bind 127.0.0.1\n    root * /project\n}\n",
            ),
        ] {
            let mut fragments = BTreeMap::from([("project.Caddyfile".to_owned(), site.to_owned())]);
            enforce_project_bind_policy(&mut fragments, bind);

            assert_eq!(fragments["project.Caddyfile"], expected);
        }
    }

    #[tokio::test]
    async fn preserved_worker_sites_use_current_binds_and_rollback_exact_bytes() -> Result<()> {
        let previous =
            "http://old.test:8000 {\n    bind 127.0.0.1 ::1\n    root * /project/old-public\n}\n";
        let desired =
            "http://new.test:8000 {\n    bind 127.0.0.1\n    root * /project/new-public\n}\n";
        let (tempdir, paths) = test_home()?;
        let worker = PhpWorkerRuntimePlan {
            php_track: "8.4".to_owned(),
            runtime_key: "8.4".to_owned(),
            port: 8000,
            projects: vec![RuntimeProject {
                id: "project".to_owned(),
                render_config: false,
                primary_hostname: "new.test".to_owned(),
                root: Utf8PathBuf::from("/project/new-public"),
            }],
        };
        let mut fragments = desired_worker_config(
            &paths,
            &worker,
            Some(&BTreeMap::from([(
                "project.Caddyfile".to_owned(),
                desired.to_owned(),
            )])),
            BTreeMap::from([("moved.Caddyfile".to_owned(), previous.to_owned())]),
            false,
        )?
        .fragments;
        assert_debug_snapshot!([
            &fragments["project.Caddyfile"],
            &fragments["moved.Caddyfile"]
        ]);
        let normalized = fragments.clone();
        enforce_project_bind_policy(&mut fragments, "127.0.0.1");
        assert_eq!(fragments, normalized);

        let root = tempdir.path().join("root.Caddyfile");
        let active_dir = tempdir.path().join("active");
        let candidate_dir = tempdir.path().join("candidate");
        state::fs::write_sensitive_file(&root, "previous root\n")?;
        state::fs::write_sensitive_file(&active_dir.join("moved.Caddyfile"), previous)?;
        state::fs::write_sensitive_file(
            &candidate_dir.join("moved.Caddyfile"),
            &fragments["moved.Caddyfile"],
        )?;
        let promoted = promote_validated_config_tree(
            &paths,
            &root,
            "candidate root\n",
            "desired root\n",
            &active_dir,
            &candidate_dir,
            async |_| Ok(()),
        )
        .await?;
        promoted.rollback()?;
        assert_eq!(state::fs::read_to_string(&root)?, "previous root\n");
        assert_eq!(
            state::fs::read_to_string(&active_dir.join("moved.Caddyfile"))?,
            previous
        );
        Ok(())
    }
}
