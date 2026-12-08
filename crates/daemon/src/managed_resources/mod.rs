#[cfg(test)]
mod fake;
mod mailpit;
pub(crate) mod mysql;
#[cfg(test)]
mod mysql_tests;
mod postgres;
mod redis;
#[cfg(all(test, unix))]
mod runtime_contracts;
mod rustfs;
pub(crate) mod sql;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use camino::Utf8Path;
use futures_util::{StreamExt, stream::FuturesUnordered};
use platform::clock::{self, Deadline, Limit};
use platform::loopback_tcp_port_available;
use protocol::{
    ManagedResourceUpdateCheck as ProtocolUpdateCheck,
    ManagedResourceUpdateCheckTrack as ProtocolUpdateCheckTrack,
};
use resources::{ManagedResourceCommandError, ManagedResourceCommands, ResourceAdapter, TrackName};
use state::{
    Database, EnvContextValues, JobDiagnosticSubject, ManagedResourceDesiredState,
    ManagedResourceTrackRecord, PendingCleanupRecord, PortOwner, PortRequest, ProjectRecord,
    PvPaths, RUNTIME_PORT_FALLBACK_END, RUNTIME_PORT_FALLBACK_START, ResourceAllocationRecord,
    RuntimeObservedStatus, RuntimeSubject, StateError,
};

use crate::jobs::{CompletedReconciliationJob, DaemonDownloadProgress, ResourceRestartProgress};
use crate::project_env::DemandedResourceTrack;
use crate::supervisor::{
    ManagedProcess, RUNTIME_READINESS_CONCURRENCY_LIMIT, StopSignal,
    runtime_exited_before_readiness_error, stop_policy, wait_for_started_runtime_readiness,
};
use crate::{
    DaemonError, ManagedResourceProjectFailure, ProcessSpec, ProcessSupervisor, ReadinessCheck,
    wait_for_readiness,
};

const RESOURCE_HOST: &str = "127.0.0.1";
/// How long a managed resource gets to become ready after PV starts or adopts it.
pub(crate) const RESOURCE_READINESS_TIMEOUT: Limit =
    Limit::new("resource readiness", Duration::from_secs(15));
const ASYNC_READINESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const RESOURCE_STOP_GRACE_PERIOD: Duration = Duration::from_secs(10);
const RESOURCE_PROCESS_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const RESOURCE_START_ATTEMPTS: usize = 10;
const RESERVED_RESOURCE_PORT_NAME: &str = "default";
/// Nothing listens on loopback port 9, so a test daemon's manifest fetch fails at once. The
/// compiled default is a `.test` host, which a Mac with PV installed resolves to its own Gateway.
const OFFLINE_MANIFEST_URL: &str = "https://127.0.0.1:9/manifest.json";

pub(crate) type ManagedResourceReadinessFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), DaemonError>> + Send + 'a>>;
pub(crate) type ManagedResourcePreparationFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), DaemonError>> + Send + 'a>>;
pub(crate) type ManagedResourceAllocationFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), DaemonError>> + Send + 'a>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ManagedResourcePortSpec {
    pub name: &'static str,
    pub preferred_port: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ManagedResourceRuntimeContext {
    pub resource_name: String,
    pub track: String,
    pub artifact_path: camino::Utf8PathBuf,
    pub data_dir: camino::Utf8PathBuf,
    pub ports: BTreeMap<String, u16>,
    pub env: EnvContextValues,
}

pub(crate) enum ManagedResourceReadiness {
    TcpHttp(ReadinessCheck),
    Async(AsyncManagedResourceReadiness),
}

pub(crate) struct AsyncManagedResourceReadiness {
    name: String,
    check: Box<dyn Fn() -> ManagedResourceReadinessFuture<'static> + Send + Sync>,
}

impl ManagedResourceReadiness {
    pub(crate) fn async_check(
        name: impl Into<String>,
        check: impl Fn() -> ManagedResourceReadinessFuture<'static> + Send + Sync + 'static,
    ) -> Self {
        Self::Async(AsyncManagedResourceReadiness {
            name: name.into(),
            check: Box::new(check),
        })
    }

    pub(crate) async fn probe_once(&self) -> Result<(), DaemonError> {
        match self {
            Self::TcpHttp(check) => crate::supervisor::probe_readiness_once(check).await,
            Self::Async(check) => (check.check)().await,
        }
    }
}

impl From<ReadinessCheck> for ManagedResourceReadiness {
    fn from(check: ReadinessCheck) -> Self {
        Self::TcpHttp(check)
    }
}

pub(crate) trait ManagedResourceRuntimeAdapter: Send + Sync {
    fn resource_name(&self) -> &'static str;

    fn artifact_adapter(&self) -> Result<resources::RuntimeArtifactAdapter, DaemonError>;

    fn port_specs(&self) -> &'static [ManagedResourcePortSpec];

    fn prepare_runtime<'a>(
        &'a self,
        _paths: &'a PvPaths,
        _context: &'a ManagedResourceRuntimeContext,
    ) -> ManagedResourcePreparationFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec, DaemonError>;

    fn readiness(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ManagedResourceReadiness, DaemonError>;

    /// The signal that starts this runtime's graceful shutdown whenever PV stops it.
    fn stop_signal(&self) -> StopSignal {
        StopSignal::Terminate
    }

    fn resource_env(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<EnvContextValues, DaemonError>;

    fn reconcile_allocations<'a>(
        &'a self,
        _paths: &'a PvPaths,
        _database: &'a mut Database,
        _context: &'a ManagedResourceRuntimeContext,
        _resource_env: &'a EnvContextValues,
        _allocations: &'a [ResourceAllocationRecord],
    ) -> ManagedResourceAllocationFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    /// Deletes the object behind one Resource allocation: a database, the keys under a prefix, or
    /// a bucket and its contents. Deleting an object that is already gone succeeds.
    fn delete_allocation<'a>(
        &'a self,
        _context: &'a ManagedResourceRuntimeContext,
        _resource_env: &'a EnvContextValues,
        _generated_name: &'a str,
    ) -> ManagedResourceAllocationFuture<'a> {
        let resource = self.resource_name().to_string();

        Box::pin(async move {
            Err(resources::ResourcesError::UnsupportedResourceAllocation { resource }.into())
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ManagedResourceInstallOptions {
    pub manifest_url: String,
    pub target_platform: resources::TargetPlatform,
}

pub(crate) struct ManagedResourceRuntimeCatalog {
    adapters: BTreeMap<&'static str, Box<dyn ManagedResourceRuntimeAdapter>>,
    install_options: ManagedResourceInstallOptions,
    http_client: Option<Arc<dyn resources::ResourceHttpClient + Send + Sync>>,
}

#[derive(Debug)]
pub(crate) struct ManagedResourceUpdateReport {
    pub installed_count: usize,
    pub updated_count: usize,
    update: resources::ManagedResourceUpdate,
    failure: Option<DaemonError>,
}

impl ManagedResourceUpdateReport {
    pub(crate) fn blocked_tracks(&self) -> &[String] {
        self.update.blocked_tracks()
    }

    pub(crate) fn rollback_caddy(&self, paths: &PvPaths) -> Result<bool, DaemonError> {
        self.update.rollback_caddy(paths).map_err(DaemonError::from)
    }

    pub(crate) fn into_result(self) -> Result<Self, DaemonError> {
        let Some(source) = self.failure else {
            return Ok(self);
        };
        if self.updated_count == 0 {
            return Err(source);
        }

        Err(DaemonError::ManagedResourcePartialUpdateFailed {
            update: self.update,
            source: Box::new(source),
        })
    }
}

impl ManagedResourceRuntimeCatalog {
    pub(crate) fn production() -> Result<Self, DaemonError> {
        let mut adapters: BTreeMap<&'static str, Box<dyn ManagedResourceRuntimeAdapter>> =
            BTreeMap::new();
        adapters.insert(
            mailpit::MailpitRuntimeAdapter::NAME,
            Box::new(mailpit::MailpitRuntimeAdapter::new()),
        );
        let redis = redis::RedisRuntimeAdapter::new();
        adapters.insert(redis.resource_name(), Box::new(redis));
        adapters.insert("rustfs", Box::new(rustfs::RustfsRuntimeAdapter));
        adapters.insert(
            mysql::RESOURCE_NAME,
            Box::new(mysql::MysqlRuntimeAdapter::new()),
        );
        let target_platform = resources::TargetPlatform::current()?;
        let postgres = postgres::PostgresRuntimeAdapter::new(target_platform);
        adapters.insert(postgres.resource_name(), Box::new(postgres));

        Ok(Self {
            adapters,
            install_options: ManagedResourceInstallOptions {
                manifest_url: resources::default_artifact_manifest_url().to_string(),
                target_platform,
            },
            http_client: None,
        })
    }

    pub(crate) fn without_adapters() -> Result<Self, DaemonError> {
        Self::without_adapters_with_manifest_url(OFFLINE_MANIFEST_URL)
    }

    pub(crate) fn without_adapters_with_manifest_url(
        manifest_url: impl Into<String>,
    ) -> Result<Self, DaemonError> {
        Ok(Self {
            adapters: BTreeMap::new(),
            install_options: ManagedResourceInstallOptions {
                manifest_url: manifest_url.into(),
                target_platform: resources::TargetPlatform::current()?,
            },
            http_client: None,
        })
    }

    pub(crate) fn without_adapters_with_manifest_client(
        manifest_url: impl Into<String>,
        client: impl resources::ResourceHttpClient + Send + Sync + 'static,
    ) -> Result<Self, DaemonError> {
        Ok(Self {
            adapters: BTreeMap::new(),
            install_options: ManagedResourceInstallOptions {
                manifest_url: manifest_url.into(),
                target_platform: resources::TargetPlatform::current()?,
            },
            http_client: Some(Arc::new(client)),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_adapter(
        install_options: ManagedResourceInstallOptions,
        adapter: impl ManagedResourceRuntimeAdapter + 'static,
    ) -> Self {
        let mut adapters: BTreeMap<&'static str, Box<dyn ManagedResourceRuntimeAdapter>> =
            BTreeMap::new();
        adapters.insert(adapter.resource_name(), Box::new(adapter));

        Self {
            adapters,
            install_options,
            http_client: None,
        }
    }

    fn adapter(&self, resource_name: &str) -> Option<&dyn ManagedResourceRuntimeAdapter> {
        self.adapters.get(resource_name).map(Box::as_ref)
    }

    /// Whether this catalog contains a runtime adapter for the Managed Resource.
    pub(crate) fn has_adapter(&self, resource_name: &str) -> bool {
        self.adapters.contains_key(resource_name)
    }

    pub(crate) fn persisted_health_probe(
        &self,
        paths: &PvPaths,
        track: &ManagedResourceTrackRecord,
        assignments: &[state::PortAssignment],
    ) -> Result<Option<ManagedResourceReadiness>, DaemonError> {
        let Some(adapter) = self.adapter(&track.resource_name) else {
            return Ok(None);
        };
        let Some(artifact_path) = track.current_artifact_path.clone() else {
            return Ok(None);
        };
        let ports = assignments
            .iter()
            .filter_map(|assignment| match &assignment.owner {
                state::PortOwner::Resource {
                    name,
                    track: assigned_track,
                    port,
                } if name == &track.resource_name && assigned_track == &track.track => {
                    Some((port.clone(), assignment.port))
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        if adapter
            .port_specs()
            .iter()
            .any(|port| !ports.contains_key(port.name))
        {
            return Ok(None);
        }
        let context = ManagedResourceRuntimeContext {
            resource_name: track.resource_name.clone(),
            track: track.track.clone(),
            artifact_path,
            data_dir: paths.resource_data_dir(&track.resource_name, &track.track),
            ports,
            env: track.env.clone(),
        };

        adapter.readiness(&context).map(Some)
    }

    fn artifact_adapters(&self) -> Result<Vec<resources::RuntimeArtifactAdapter>, DaemonError> {
        self.adapters
            .values()
            .map(|adapter| adapter.artifact_adapter())
            .collect()
    }
}

pub(crate) async fn reconcile_project_resources(
    paths: &PvPaths,
    database: &mut Database,
    project: &ProjectRecord,
    plan: &crate::project_env::ProjectResourcePlan,
    demanded_tracks: &BTreeSet<DemandedResourceTrack>,
) -> Result<(), DaemonError> {
    let catalog = ManagedResourceRuntimeCatalog::production()?;

    reconcile_project_resources_with_catalog(
        paths,
        database,
        project,
        plan,
        &catalog,
        demanded_tracks,
    )
    .await
}

pub(crate) async fn reconcile_project_resources_with_catalog(
    paths: &PvPaths,
    database: &mut Database,
    project: &ProjectRecord,
    plan: &crate::project_env::ProjectResourcePlan,
    catalog: &ManagedResourceRuntimeCatalog,
    demanded_tracks: &BTreeSet<DemandedResourceTrack>,
) -> Result<(), DaemonError> {
    let supervisor = ProcessSupervisor::new(paths.clone());
    let mut demanded_tracks = demanded_tracks.clone();
    demanded_tracks.extend(plan.resources.iter().map(|resource| {
        DemandedResourceTrack::new(resource.resource_name.clone(), resource.track.clone())
    }));

    stop_undemanded_catalog_runtimes(paths, database, catalog, &supervisor, &demanded_tracks)
        .await?;
    let mut context = ResourceTrackReconciliationContext {
        catalog,
        supervisor: &supervisor,
    };

    reconcile_resource_tracks(paths, database, &mut context, project, plan).await
}

/// Reconciles one resource track for the Projects demanding it, including runtime
/// readiness and allocation reconciliation. Only tests exercise this entry point
/// directly now; the resource scope passes its dependents explicitly.
#[cfg(test)]
pub(crate) async fn reconcile_persisted_resource_track_with_progress(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
    runtime_catalog: Option<&ManagedResourceRuntimeCatalog>,
    progress: DaemonDownloadProgress,
) -> Result<(Vec<ProjectRecord>, BTreeMap<String, DaemonError>), DaemonError> {
    let projects =
        Database::open(paths)?.projects_demanding_managed_resource_track(resource_name, track)?;
    let (_, failures) = reconcile_persisted_resource_track_for_projects_with_progress(
        paths,
        resource_name,
        track,
        runtime_catalog,
        &projects,
        progress,
    )
    .await?;

    Ok((projects, failures))
}

/// Reconciles one resource track for an explicit set of dependent Projects, installing
/// a missing artifact first when the catalog provides a runtime adapter. Returns
/// whether an install ran alongside any per-Project allocation failures.
pub(crate) async fn reconcile_persisted_resource_track_for_projects_with_progress(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
    runtime_catalog: Option<&ManagedResourceRuntimeCatalog>,
    projects: &[ProjectRecord],
    progress: DaemonDownloadProgress,
) -> Result<(bool, BTreeMap<String, DaemonError>), DaemonError> {
    use crate::project_env::record_project_env_failure;
    use state::ResourceAllocationStatus;
    let production_catalog;
    let catalog = if let Some(catalog) = runtime_catalog {
        catalog
    } else {
        production_catalog = ManagedResourceRuntimeCatalog::production()?;
        &production_catalog
    };
    let mut database = Database::open(paths)?;
    let supervisor = ProcessSupervisor::new(paths.clone());

    if projects.is_empty() {
        let track_record = database
            .managed_resource_tracks()?
            .into_iter()
            .find(|record| record.resource_name == resource_name && record.track == track);
        if let Some(track_record) = track_record {
            if track_record.usage_count > 0 {
                return Err(DaemonError::UnexpectedProtocolResponse {
                    reason: format!(
                        "resource {resource_name} track {track} has usage without dependent Projects"
                    ),
                });
            }
            if let Some(adapter) = catalog.adapter(resource_name) {
                stop_resource_runtime(
                    paths,
                    &mut database,
                    &supervisor,
                    &track_record,
                    adapter.stop_signal(),
                )
                .await?;
            }
        }

        return Ok((false, BTreeMap::new()));
    }

    let mut project_failures = BTreeMap::new();
    let result: Result<bool, DaemonError> = async {
        let installed = if catalog.adapter(resource_name).is_some() {
            let scoped_track = BTreeSet::from([DemandedResourceTrack::new(
                resource_name.to_owned(),
                track.to_owned(),
            )]);
            install_missing_resource_tracks(paths, Some(catalog), &scoped_track, progress.clone())
                .await?
        } else {
            false
        };
        let resource = state::ProjectManagedResourceInput {
            resource_name: resource_name.to_owned(),
            track: track.to_owned(),
        };
        let mut context = ResourceTrackReconciliationContext {
            catalog,
            supervisor: &supervisor,
        };

        reconcile_resource_track(paths, &mut database, &mut context, &resource, &[]).await?;

        if let Some(adapter) = catalog.adapter(resource_name) {
            let runtime_context =
                persisted_resource_runtime_context(paths, &mut database, adapter, &resource)?;
            for project in projects {
                let allocations = database
                    .resource_allocations(&project.id, resource_name)?
                    .into_iter()
                    .filter(|allocation| {
                        allocation.track == track
                            && allocation.status != ResourceAllocationStatus::Inactive
                    })
                    .collect::<Vec<_>>();
                if let Err(error) = adapter
                    .reconcile_allocations(
                        paths,
                        &mut database,
                        &runtime_context,
                        &runtime_context.env,
                        &allocations,
                    )
                    .await
                {
                    let error = record_allocation_reconciliation_failure(
                        &mut database,
                        &allocations,
                        error,
                    );
                    if matches!(
                        &error,
                        DaemonError::ProjectAllocationFailureRecordingFailed { .. }
                    ) {
                        return Err(error);
                    }
                    project_failures.insert(project.id.clone(), error);
                }
            }
        }

        Ok(installed)
    }
    .await;

    match result {
        Ok(installed) => Ok((installed, project_failures)),
        Err(reconciliation) => {
            for project in projects {
                let message = if let Some(error) = project_failures.get(&project.id) {
                    error.to_string()
                } else {
                    if let DaemonError::ProjectAllocationFailureRecordingFailed {
                        project_id, ..
                    } = &reconciliation
                        && project_id != &project.id
                    {
                        continue;
                    }
                    reconciliation.to_string()
                };
                if let Err(recording) =
                    record_project_env_failure(&mut database, &project.id, &message)
                {
                    return Err(DaemonError::ProjectEnvFailureRecordingFailed {
                        project_id: project.id.clone(),
                        reconciliation: Box::new(reconciliation),
                        recording: Box::new(recording),
                    });
                }
            }
            Err(reconciliation)
        }
    }
}

fn record_allocation_reconciliation_failure(
    database: &mut Database,
    allocations: &[ResourceAllocationRecord],
    error: DaemonError,
) -> DaemonError {
    if let Some(allocation) = allocations.first()
        && let Err(recording) = database.invalidate_project_resource_allocation_readiness(
            &allocation.project_id,
            &allocation.resource_name,
            &allocation.track,
        )
    {
        return DaemonError::ProjectAllocationFailureRecordingFailed {
            project_id: allocation.project_id.clone(),
            allocation: Box::new(error),
            recording: Box::new(recording.into()),
        };
    }
    error
}

/// Builds the runtime context for persisted allocation reconciliation.
fn persisted_resource_runtime_context(
    paths: &PvPaths,
    database: &mut Database,
    adapter: &dyn ManagedResourceRuntimeAdapter,
    resource: &state::ProjectManagedResourceInput,
) -> Result<ManagedResourceRuntimeContext, DaemonError> {
    let track = database.managed_resource_track(&resource.resource_name, &resource.track)?;
    let Some(artifact_path) = track.current_artifact_path else {
        return Err(DaemonError::ManagedResourceArtifactMissing {
            resource: resource.resource_name.clone(),
            track: resource.track.clone(),
        });
    };
    let ports = assign_named_ports(database, adapter, &resource.resource_name, &resource.track)?;

    Ok(ManagedResourceRuntimeContext {
        resource_name: resource.resource_name.clone(),
        track: resource.track.clone(),
        artifact_path,
        data_dir: paths.resource_data_dir(&resource.resource_name, &resource.track),
        ports,
        env: track.env,
    })
}

pub(crate) fn require_resource_restart_eligible(
    paths: &PvPaths,
    database: &Database,
    resource_name: &str,
    track: &str,
) -> Result<(), DaemonError> {
    match installed_track(database, resource_name, track) {
        Ok(Some(record)) if record.installed_version.is_some() => {}
        Ok(_) | Err(DaemonError::ManagedResourceTrackRemoved { .. }) => {
            return Err(ManagedResourceCommandError::TrackNotInstalled {
                resource: resource_name.to_owned(),
                track: track.to_owned(),
            }
            .into());
        }
        Err(error) => return Err(error),
    }
    let supervisor = ProcessSupervisor::new(paths.clone());
    let metadata_path = paths.resource_runtime_metadata(resource_name, track);
    if supervisor.adopt_recorded(&metadata_path)?.is_none() {
        return Err(DaemonError::ManagedResourceNotRunning {
            resource: resource_name.to_owned(),
            track: track.to_owned(),
        });
    }
    Ok(())
}

pub(crate) async fn restart_running_resource(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
    runtime_catalog: Option<&ManagedResourceRuntimeCatalog>,
    progress: ResourceRestartProgress,
) -> Result<CompletedReconciliationJob, DaemonError> {
    let production_catalog;
    let catalog = match runtime_catalog {
        Some(catalog) => catalog,
        None => {
            production_catalog = ManagedResourceRuntimeCatalog::production()?;
            &production_catalog
        }
    };
    let adapter = catalog.adapter(resource_name).ok_or_else(|| {
        DaemonError::UnsupportedManagedResourceRuntime {
            resource: resource_name.to_owned(),
        }
    })?;
    let mut database = Database::open(paths)?;
    let resource = state::ProjectManagedResourceInput {
        resource_name: resource_name.to_owned(),
        track: track.to_owned(),
    };
    let runtime_subject = runtime_subject(&resource);
    let skipped = match require_resource_restart_eligible(paths, &database, resource_name, track) {
        Ok(()) => None,
        Err(DaemonError::ManagedResourceCommand(
            ManagedResourceCommandError::TrackNotInstalled { .. },
        )) => Some("installed"),
        Err(DaemonError::ManagedResourceNotRunning { .. })
            if database.runtime_observed_states()?.iter().any(|state| {
                state.subject == runtime_subject && state.status == RuntimeObservedStatus::Stopped
            }) =>
        {
            Some("running")
        }
        Err(error) => return Err(error),
    };
    if let Some(state) = skipped {
        return Ok(CompletedReconciliationJob::skipped_resource_restart(
            resource_name,
            track,
            state,
        ));
    }

    let supervisor = ProcessSupervisor::new(paths.clone());
    let metadata_path = paths.resource_runtime_metadata(resource_name, track);
    let context = persisted_resource_runtime_context(paths, &mut database, adapter, &resource)?;
    let spec = adapter.build_process_spec(paths, &context)?;
    let readiness = adapter.readiness(&context)?;
    adapter.prepare_runtime(paths, &context).await?;
    let mut warnings = Vec::new();
    if resource_name == "postgres" {
        warnings.extend(postgres::check_restart_config(paths, &context, &spec, &progress).await?);
    }
    progress.log(format!(
        "warning: Restarting {resource_name} track {track} will disconnect every Project and worktree using this track."
    )).await;

    progress
        .log(format!("Stopping {resource_name} track {track}"))
        .await;
    let stopped = stop_policy(resource_name);
    let result = async {
        supervisor
            .stop_subject(&metadata_path, stopped.signal, stopped.grace())
            .await?;
        progress
            .log(format!(
                "Starting {resource_name} track {track} and waiting for readiness"
            ))
            .await;
        async {
            // The restart prepared the config before stopping so Postgres could validate it.
            let runtime =
                start_or_adopt_runtime(&supervisor, spec, stopped.signal, readiness, async {
                    Ok(())
                })
                .await?;
            runtime.wait().await
        }
        .await
        .map_err(|error| runtime_start_error(paths, resource_name, track, error))
    }
    .await;
    result.map_err(|error| record_resource_runtime_failure(&mut database, &resource, error))?;
    if resource_name == "postgres" {
        warnings.extend(postgres::warn_on_unapplied_settings(&context, &progress).await);
    }
    database.record_runtime_observed_snapshot(
        runtime_subject,
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;
    let mut summary = format!("Restarted {resource_name} track {track}");
    if !warnings.is_empty() {
        summary.push_str(&format!(" with warnings: {}", warnings.join("; ")));
    }
    Ok(CompletedReconciliationJob {
        summary,
        coverage: vec![JobDiagnosticSubject::Resource {
            name: resource.resource_name,
            track: resource.track,
        }],
    })
}

pub(crate) async fn reconcile_system_resources_with_progress(
    paths: &PvPaths,
    demanded_tracks: &BTreeSet<DemandedResourceTrack>,
    progress: DaemonDownloadProgress,
) -> Result<(), DaemonError> {
    let catalog = ManagedResourceRuntimeCatalog::production()?;
    let mut database = Database::open(paths)?;

    reconcile_system_resources_with_catalog_and_progress(
        paths,
        &mut database,
        &catalog,
        demanded_tracks,
        progress,
    )
    .await
}

pub(crate) fn update_check(
    paths: PvPaths,
    catalog: Option<&ManagedResourceRuntimeCatalog>,
) -> Result<ProtocolUpdateCheck, DaemonError> {
    state::UpdateLock::require_no_update_in_progress(&paths)?;

    match catalog {
        Some(catalog) => update_check_with_catalog(paths, catalog),
        None => {
            let catalog = ManagedResourceRuntimeCatalog::production()?;

            update_check_with_catalog(paths, &catalog)
        }
    }
}

fn update_check_with_catalog(
    paths: PvPaths,
    catalog: &ManagedResourceRuntimeCatalog,
) -> Result<ProtocolUpdateCheck, DaemonError> {
    let commands = ManagedResourceCommands::new(
        paths.clone(),
        catalog.install_options.manifest_url.clone(),
        catalog.install_options.target_platform,
    );
    let check = if let Some(client) = catalog.http_client.as_deref() {
        commands.check_updates(client)?
    } else {
        let client = resources::UreqResourceHttpClient::default();

        commands.check_updates(&client)?
    };
    for warning in check.manifest_warnings() {
        crate::structured_log::artifact_manifest_warning(&paths, warning);
    }
    let managed_resources = check
        .tracks()
        .iter()
        .map(protocol_update_check_track)
        .collect();

    Ok(ProtocolUpdateCheck { managed_resources })
}

pub(crate) fn update_installed_with_progress(
    paths: PvPaths,
    catalog: Option<&ManagedResourceRuntimeCatalog>,
    progress: &DaemonDownloadProgress,
) -> Result<ManagedResourceUpdateReport, DaemonError> {
    match catalog {
        Some(catalog) => update_installed_with_catalog(paths, catalog, progress),
        None => {
            let catalog = ManagedResourceRuntimeCatalog::production()?;

            update_installed_with_catalog(paths, &catalog, progress)
        }
    }
}

fn update_installed_with_catalog(
    paths: PvPaths,
    catalog: &ManagedResourceRuntimeCatalog,
    progress: &DaemonDownloadProgress,
) -> Result<ManagedResourceUpdateReport, DaemonError> {
    let commands = ManagedResourceCommands::new(
        paths,
        catalog.install_options.manifest_url.clone(),
        catalog.install_options.target_platform,
    );
    let installed_count = commands.list(None)?.len();
    let artifact_adapters = update_artifact_adapters(catalog)?;
    let resource_adapters = artifact_adapters
        .iter()
        .map(|adapter| adapter as &dyn resources::ResourceAdapter)
        .collect::<Vec<_>>();
    let update_result = if let Some(client) = catalog.http_client.as_deref() {
        let snapshot = progress.latest_manifest_snapshot(&commands, client)?;
        commands.update_all_installed_from_manifest_prefetched_with_progress(
            &resource_adapters,
            &snapshot,
            client,
            progress,
        )
    } else {
        let client = resources::UreqResourceHttpClient::default();
        let snapshot = progress.latest_manifest_snapshot(&commands, &client)?;
        commands.update_all_installed_from_manifest_prefetched_with_progress(
            &resource_adapters,
            &snapshot,
            &client,
            progress,
        )
    };
    let (update, failure) = match update_result {
        Ok(update) => (update, None),
        Err(resources::ManagedResourceCommandError::PartialUpdate { source, update }) => {
            (update, Some((*source).into()))
        }
        Err(error) => return Err(error.into()),
    };

    Ok(ManagedResourceUpdateReport {
        installed_count,
        updated_count: update.installs().len(),
        update,
        failure,
    })
}

fn update_artifact_adapters(
    catalog: &ManagedResourceRuntimeCatalog,
) -> Result<Vec<resources::RuntimeArtifactAdapter>, DaemonError> {
    let mut artifact_adapters = catalog.artifact_adapters()?;
    artifact_adapters.push(resources::caddy_adapter()?);

    Ok(artifact_adapters)
}

fn protocol_update_check_track(
    track: &resources::ManagedResourceUpdateCheckTrack,
) -> ProtocolUpdateCheckTrack {
    track.clone().into()
}

#[cfg(test)]
pub(crate) async fn reconcile_system_resources_with_catalog(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &ManagedResourceRuntimeCatalog,
) -> Result<(), DaemonError> {
    reconcile_system_resources_with_catalog_and_progress(
        paths,
        database,
        catalog,
        &BTreeSet::new(),
        DaemonDownloadProgress::disabled(),
    )
    .await
}

pub(crate) async fn reconcile_system_resources_with_catalog_and_progress(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &ManagedResourceRuntimeCatalog,
    demanded_tracks: &BTreeSet<DemandedResourceTrack>,
    progress: DaemonDownloadProgress,
) -> Result<(), DaemonError> {
    database.record_managed_resource_track_desired(
        "caddy",
        "2",
        ManagedResourceDesiredState::Installed,
    )?;
    let supervisor = ProcessSupervisor::new(paths.clone());

    stop_undemanded_catalog_runtimes(paths, database, catalog, &supervisor, demanded_tracks)
        .await?;

    let installs =
        missing_desired_resource_installs_with_demands(database, catalog, demanded_tracks)?;
    install_missing_desired_resource_tracks(
        paths,
        catalog.install_options.clone(),
        catalog.http_client.clone(),
        installs,
        progress,
    )
    .await
}

pub(crate) fn verify_system_resource_installations(
    paths: &PvPaths,
    runtime_catalog: Option<&ManagedResourceRuntimeCatalog>,
    mut demanded_tracks: BTreeSet<DemandedResourceTrack>,
    progress: &DaemonDownloadProgress,
) -> Result<(), DaemonError> {
    let production_catalog;
    let catalog = if let Some(catalog) = runtime_catalog {
        catalog
    } else {
        production_catalog = ManagedResourceRuntimeCatalog::production()?;
        &production_catalog
    };
    let database = Database::open(paths)?;
    demanded_tracks.insert(DemandedResourceTrack::new("caddy", "2"));
    let plan =
        missing_desired_resource_installs_with_demands(&database, catalog, &demanded_tracks)?;
    if !plan.is_empty() {
        let failures = plan
            .installs
            .iter()
            .map(|install| {
                let label = install.label();
                let cause = progress
                    .install_failure(&label)
                    .unwrap_or_else(|| "installation is still pending".to_owned());
                format!("{label}: {cause}")
            })
            .chain(
                plan.failures
                    .iter()
                    .map(DesiredResourceInstallFailure::message),
            )
            .collect();
        return Err(DaemonError::ManagedResourceDefaultInstallFailures { failures });
    }

    let commands = ManagedResourceCommands::new(
        paths.clone(),
        catalog.install_options.manifest_url.clone(),
        catalog.install_options.target_platform,
    );
    for installed in commands.list(None)? {
        commands.validate_installed_track(&installed)?;
    }
    Ok(())
}

/// Deletes the allocation objects that removed worktree Projects left in `pending_cleanups`. Runs
/// after the Gateway has reloaded without their routes. An installed track that isn't running is
/// started for this and stopped again if no Project uses it. A failure stays on its row, and the
/// next system reconciliation tries again.
pub(crate) async fn clean_up_removed_allocations(
    paths: &PvPaths,
    runtime_catalog: Option<&ManagedResourceRuntimeCatalog>,
) -> Result<(), DaemonError> {
    let mut database = Database::open(paths)?;
    database.forget_reclaimed_cleanups()?;
    let mut cleanups_by_track = BTreeMap::<(String, String), Vec<PendingCleanupRecord>>::new();
    for cleanup in database.pending_cleanups()? {
        cleanups_by_track
            .entry((cleanup.resource_name.clone(), cleanup.track.clone()))
            .or_default()
            .push(cleanup);
    }
    if cleanups_by_track.is_empty() {
        return Ok(());
    }
    let production_catalog;
    let catalog = if let Some(catalog) = runtime_catalog {
        catalog
    } else {
        production_catalog = ManagedResourceRuntimeCatalog::production()?;
        &production_catalog
    };
    let supervisor = ProcessSupervisor::new(paths.clone());

    for ((resource_name, track), cleanups) in cleanups_by_track {
        let resource = state::ProjectManagedResourceInput {
            resource_name,
            track,
        };
        if let Err(error) = clean_up_track(
            paths,
            &mut database,
            catalog,
            &supervisor,
            &resource,
            &cleanups,
        )
        .await
        {
            for cleanup in &cleanups {
                database.record_cleanup_failure(cleanup, &error.to_string())?;
            }
        }
    }

    stop_undemanded_catalog_runtimes(paths, &mut database, catalog, &supervisor, &BTreeSet::new())
        .await
}

async fn clean_up_track(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &ManagedResourceRuntimeCatalog,
    supervisor: &ProcessSupervisor,
    resource: &state::ProjectManagedResourceInput,
    cleanups: &[PendingCleanupRecord],
) -> Result<(), DaemonError> {
    // Uninstalling a track with --prune deletes its data directory, and every object with it.
    if !state::fs::path_entry_exists(
        &paths.resource_data_dir(&resource.resource_name, &resource.track),
    )? {
        for cleanup in cleanups {
            database.complete_cleanup(cleanup)?;
        }
        return Ok(());
    }
    match installed_track(database, &resource.resource_name, &resource.track) {
        Ok(Some(_)) => {}
        Ok(None) | Err(DaemonError::ManagedResourceTrackRemoved { .. }) => {
            return Err(DaemonError::CleanupTrackNotInstalled {
                resource: resource.resource_name.clone(),
                track: resource.track.clone(),
            });
        }
        Err(error) => return Err(error),
    }
    let Some(adapter) = catalog.adapter(&resource.resource_name) else {
        return Err(resources::ResourcesError::UnsupportedResourceAllocation {
            resource: resource.resource_name.clone(),
        }
        .into());
    };
    let mut reconciliation = ResourceTrackReconciliationContext {
        catalog,
        supervisor,
    };
    reconcile_resource_track(paths, database, &mut reconciliation, resource, &[]).await?;
    let context = persisted_resource_runtime_context(paths, database, adapter, resource)?;

    for cleanup in cleanups {
        match adapter
            .delete_allocation(&context, &context.env, &cleanup.generated_name)
            .await
        {
            Ok(()) => database.complete_cleanup(cleanup)?,
            Err(error) => database.record_cleanup_failure(cleanup, &error.to_string())?,
        }
    }

    Ok(())
}

pub(crate) async fn stop_undemanded_system_resource_runtimes(
    paths: &PvPaths,
    runtime_catalog: Option<&ManagedResourceRuntimeCatalog>,
) -> Result<(), DaemonError> {
    // Post-apply usage supersedes conservative discovery demand while Projects with invalid config
    // retain their last-valid usage protection.
    let production_catalog;
    let catalog = if let Some(catalog) = runtime_catalog {
        catalog
    } else {
        production_catalog = ManagedResourceRuntimeCatalog::production()?;
        &production_catalog
    };
    let mut database = Database::open(paths)?;
    let supervisor = ProcessSupervisor::new(paths.clone());

    stop_undemanded_catalog_runtimes(paths, &mut database, catalog, &supervisor, &BTreeSet::new())
        .await
}

async fn install_missing_desired_resource_tracks(
    paths: &PvPaths,
    install_options: ManagedResourceInstallOptions,
    http_client: Option<Arc<dyn resources::ResourceHttpClient + Send + Sync>>,
    installs: DesiredResourceInstallPlan,
    progress: DaemonDownloadProgress,
) -> Result<(), DaemonError> {
    if installs.is_empty() {
        return Ok(());
    }

    let install_paths = paths.clone();

    tokio::task::spawn_blocking(move || {
        install_missing_desired_resource_tracks_blocking(
            install_paths,
            install_options,
            http_client,
            installs,
            progress,
        )
    })
    .await?
}

#[derive(Debug)]
enum DesiredResourceInstall {
    PhpPair {
        track: String,
    },
    Composer,
    Runtime {
        adapter: resources::RuntimeArtifactAdapter,
        resource_name: String,
        track: String,
    },
}

#[derive(Debug, Default)]
struct DesiredResourceInstallPlan {
    installs: Vec<DesiredResourceInstall>,
    failures: Vec<DesiredResourceInstallFailure>,
}

impl DesiredResourceInstallPlan {
    fn is_empty(&self) -> bool {
        self.installs.is_empty() && self.failures.is_empty()
    }
}

#[derive(Debug)]
struct DesiredResourceInstallFailure {
    order: usize,
    label: String,
    error: DaemonError,
}

impl DesiredResourceInstallFailure {
    fn new(order: usize, label: String, error: DaemonError) -> Self {
        Self {
            order,
            label,
            error,
        }
    }

    fn message(&self) -> String {
        format!("{}: {}", self.label, self.error)
    }
}

impl DesiredResourceInstall {
    fn label(&self) -> String {
        match self {
            DesiredResourceInstall::PhpPair { track } => {
                format!("php/frankenphp {track}")
            }
            DesiredResourceInstall::Composer => "composer 2".to_string(),
            DesiredResourceInstall::Runtime {
                resource_name,
                track,
                ..
            } => {
                format!("{resource_name} {track}")
            }
        }
    }
}

/// Installs the missing artifacts of the named Managed Resource tracks, and reports whether any
/// install ran. Unlike the system pass this records no defaults and stops no runtimes.
/// Tracks with no runtime adapter have no artifact to install and are skipped.
pub(crate) async fn install_missing_resource_tracks(
    paths: &PvPaths,
    catalog: Option<&ManagedResourceRuntimeCatalog>,
    tracks: &BTreeSet<DemandedResourceTrack>,
    progress: DaemonDownloadProgress,
) -> Result<bool, DaemonError> {
    if tracks.is_empty() {
        return Ok(false);
    }

    let production_catalog;
    let catalog = match catalog {
        Some(catalog) => catalog,
        None => {
            production_catalog = ManagedResourceRuntimeCatalog::production()?;
            &production_catalog
        }
    };
    let tracks = tracks
        .iter()
        .filter(|track| catalog.has_adapter(track.resource_name.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>();
    if tracks.is_empty() {
        return Ok(false);
    }

    let installs = {
        let database = Database::open(paths)?;

        missing_resource_installs(&database, catalog, &tracks)?
    };
    if installs.is_empty() {
        return Ok(false);
    }

    install_missing_desired_resource_tracks(
        paths,
        catalog.install_options.clone(),
        catalog.http_client.clone(),
        installs,
        progress,
    )
    .await?;

    Ok(true)
}

#[cfg(test)]
fn missing_desired_resource_installs(
    database: &Database,
    catalog: &ManagedResourceRuntimeCatalog,
) -> Result<DesiredResourceInstallPlan, DaemonError> {
    missing_desired_resource_installs_with_demands(database, catalog, &BTreeSet::new())
}

fn missing_desired_resource_installs_with_demands(
    database: &Database,
    catalog: &ManagedResourceRuntimeCatalog,
    demanded_tracks: &BTreeSet<DemandedResourceTrack>,
) -> Result<DesiredResourceInstallPlan, DaemonError> {
    let mut demanded_tracks = demanded_tracks.clone();
    demanded_tracks.extend(
        database
            .managed_resource_tracks()?
            .into_iter()
            .filter(|record| record.desired_state == ManagedResourceDesiredState::Installed)
            .map(|record| DemandedResourceTrack::new(record.resource_name, record.track)),
    );

    missing_resource_installs(database, catalog, &demanded_tracks)
}

fn missing_resource_installs(
    database: &Database,
    catalog: &ManagedResourceRuntimeCatalog,
    demanded_tracks: &BTreeSet<DemandedResourceTrack>,
) -> Result<DesiredResourceInstallPlan, DaemonError> {
    let mut php_pair_tracks = BTreeSet::new();
    let mut caddy_tracks = BTreeSet::new();
    let mut composer_missing = false;
    let mut runtime_installs = Vec::new();
    let mut failures = Vec::new();

    let records = database.managed_resource_tracks()?;
    let installed_tracks = records
        .iter()
        .filter(|record| {
            record.desired_state == ManagedResourceDesiredState::Installed
                && record.current_artifact_path.is_some()
        })
        .map(|record| {
            DemandedResourceTrack::new(record.resource_name.clone(), record.track.clone())
        })
        .collect::<BTreeSet<_>>();
    let missing_tracks = demanded_tracks.difference(&installed_tracks).cloned();

    for demanded_track in missing_tracks {
        let DemandedResourceTrack {
            resource_name,
            track,
        } = demanded_track;
        if let Some(removed) = records.iter().find(|record| {
            record.track == track
                && record.desired_state == ManagedResourceDesiredState::Removed
                && (record.resource_name == resource_name
                    || (matches!(resource_name.as_str(), "php" | "frankenphp")
                        && matches!(record.resource_name.as_str(), "php" | "frankenphp")))
        }) {
            let label = format!("{} {track}", removed.resource_name);
            if !failures
                .iter()
                .any(|failure: &DesiredResourceInstallFailure| failure.label == label)
            {
                failures.push(DesiredResourceInstallFailure::new(
                    failures.len(),
                    label,
                    DaemonError::ManagedResourceTrackRemoved {
                        resource: removed.resource_name.clone(),
                        track,
                    },
                ));
            }
            continue;
        }
        match resource_name.as_str() {
            "caddy" => {
                caddy_tracks.insert(track);
            }
            "php" | "frankenphp" => {
                php_pair_tracks.insert(track);
            }
            "composer" => {
                if track != "2" {
                    let error = DaemonError::UnexpectedProtocolResponse {
                        reason: format!(
                            "Composer setup default expected track `2`, got `{}`",
                            track
                        ),
                    };
                    failures.push(DesiredResourceInstallFailure::new(
                        failures.len(),
                        format!("composer {track}"),
                        error,
                    ));
                    continue;
                }
                composer_missing = true;
            }
            _ => {
                let Some(adapter) = catalog.adapter(&resource_name) else {
                    let error = DaemonError::UnsupportedManagedResourceRuntime {
                        resource: resource_name.clone(),
                    };
                    failures.push(DesiredResourceInstallFailure::new(
                        failures.len(),
                        format!("{resource_name} {track}"),
                        error,
                    ));
                    continue;
                };
                let artifact_adapter = match adapter.artifact_adapter() {
                    Ok(adapter) => adapter,
                    Err(error) => {
                        failures.push(DesiredResourceInstallFailure::new(
                            failures.len(),
                            format!("{resource_name} {track}"),
                            error,
                        ));
                        continue;
                    }
                };
                runtime_installs.push(DesiredResourceInstall::Runtime {
                    adapter: artifact_adapter,
                    resource_name,
                    track,
                });
            }
        }
    }

    let mut installs = Vec::new();
    if !caddy_tracks.is_empty() {
        let caddy_adapter = resources::caddy_adapter()?;
        installs.extend(
            caddy_tracks
                .into_iter()
                .map(|track| DesiredResourceInstall::Runtime {
                    adapter: caddy_adapter.clone(),
                    resource_name: "caddy".to_owned(),
                    track,
                }),
        );
    }
    installs.extend(
        php_pair_tracks
            .into_iter()
            .map(|track| DesiredResourceInstall::PhpPair { track })
            .collect::<Vec<_>>(),
    );
    if composer_missing {
        installs.push(DesiredResourceInstall::Composer);
    }
    installs.extend(runtime_installs);

    Ok(DesiredResourceInstallPlan { installs, failures })
}

fn install_missing_desired_resource_tracks_blocking(
    paths: PvPaths,
    install_options: ManagedResourceInstallOptions,
    http_client: Option<Arc<dyn resources::ResourceHttpClient + Send + Sync>>,
    installs: DesiredResourceInstallPlan,
    progress: DaemonDownloadProgress,
) -> Result<(), DaemonError> {
    let downloads_dir = paths.downloads().to_path_buf();
    let commands = ManagedResourceCommands::new(
        paths,
        install_options.manifest_url,
        install_options.target_platform,
    );
    let default_client = resources::UreqResourceHttpClient::default();
    let client: &(dyn resources::ResourceHttpClient + Send + Sync) =
        http_client.as_deref().unwrap_or(&default_client);
    let DesiredResourceInstallPlan {
        installs,
        mut failures,
    } = installs;
    if installs.is_empty() {
        return finish_desired_resource_install_failures(failures);
    }
    for install in &installs {
        progress.set_install_failure(install.label(), None);
    }
    let manifest_snapshot = match progress.manifest_snapshot(&commands, client) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            for install in &installs {
                progress.set_install_failure(install.label(), Some(error.to_string()));
            }
            if failures.is_empty() {
                return Err(error);
            }
            failures.push(DesiredResourceInstallFailure::new(
                failures.len(),
                "artifact manifest".to_owned(),
                error,
            ));

            return finish_desired_resource_install_failures(failures);
        }
    };
    let mut resolved_installs = Vec::new();
    let first_install_order = failures.len();
    for (index, install) in installs.into_iter().enumerate() {
        let order = first_install_order + index;
        let label = install.label();
        match resolve_desired_resource_install(&commands, &manifest_snapshot, install) {
            Ok(install) => resolved_installs.push(ResolvedDesiredResourceInstall {
                order,
                label,
                install,
            }),
            Err(error) => {
                progress.set_install_failure(label.clone(), Some(error.to_string()));
                failures.push(DesiredResourceInstallFailure::new(order, label, error));
            }
        }
    }
    let artifacts = unique_resolved_artifacts(&resolved_installs);
    let downloads = prefetch_artifacts(&downloads_dir, client, artifacts, &progress);

    for resolved in resolved_installs {
        let download_failures =
            resolved_download_failures(&downloads, &resolved.install, resolved.label.as_str());
        if !download_failures.is_empty() {
            let cause = download_failures
                .iter()
                .map(|(label, error)| {
                    if label == &resolved.label {
                        error.to_string()
                    } else {
                        format!("{label}: {error}")
                    }
                })
                .collect::<Vec<_>>()
                .join("; ");
            progress.set_install_failure(resolved.label.clone(), Some(cause));
            failures.extend(download_failures.into_iter().map(|(label, error)| {
                DesiredResourceInstallFailure::new(resolved.order, label, error)
            }));
            continue;
        }
        if let Err(error) =
            install_resolved_desired_resource(&commands, &downloads, &progress, &resolved.install)
        {
            progress.set_install_failure(resolved.label.clone(), Some(error.to_string()));
            failures.push(DesiredResourceInstallFailure::new(
                resolved.order,
                resolved.label,
                error,
            ));
        }
    }
    finish_desired_resource_install_failures(failures)
}

fn finish_desired_resource_install_failures(
    mut failures: Vec<DesiredResourceInstallFailure>,
) -> Result<(), DaemonError> {
    failures.sort_by_key(|failure| failure.order);
    match failures.len() {
        0 => Ok(()),
        1 => Err(failures.remove(0).error),
        _ => Err(DaemonError::ManagedResourceDefaultInstallFailures {
            failures: failures
                .into_iter()
                .map(|failure| failure.message())
                .collect(),
        }),
    }
}

#[derive(Debug)]
struct ResolvedDesiredResourceInstall {
    order: usize,
    label: String,
    install: ResolvedDesiredResourceInstallKind,
}

#[derive(Debug)]
enum ResolvedDesiredResourceInstallKind {
    PhpPair {
        php: resources::ManagedResourceInstallArtifact,
        frankenphp: Box<resources::ManagedResourceInstallArtifact>,
    },
    Composer {
        adapter: resources::RuntimeArtifactAdapter,
        artifact: resources::ManagedResourceInstallArtifact,
    },
    Runtime {
        adapter: resources::RuntimeArtifactAdapter,
        artifact: resources::ManagedResourceInstallArtifact,
    },
}

type ArtifactDownloadKey = (String, String, String);

fn resolve_desired_resource_install(
    commands: &ManagedResourceCommands,
    manifest: &resources::ArtifactManifestRefresh,
    install: DesiredResourceInstall,
) -> Result<ResolvedDesiredResourceInstallKind, DaemonError> {
    match install {
        DesiredResourceInstall::PhpPair { track } => {
            let track = TrackName::new(track)?;
            let php_adapter = resources::php_adapter()?;
            let frankenphp_adapter = resources::frankenphp_adapter()?;
            let php = commands.resolve_install_artifact(&php_adapter, track.clone(), manifest)?;
            let frankenphp =
                commands.resolve_install_artifact(&frankenphp_adapter, track, manifest)?;

            Ok(ResolvedDesiredResourceInstallKind::PhpPair {
                php,
                frankenphp: Box::new(frankenphp),
            })
        }
        DesiredResourceInstall::Composer => {
            let adapter = resources::composer_adapter()?;
            let artifact =
                commands.resolve_install_artifact(&adapter, TrackName::new("2")?, manifest)?;

            Ok(ResolvedDesiredResourceInstallKind::Composer { adapter, artifact })
        }
        DesiredResourceInstall::Runtime {
            adapter,
            resource_name,
            track,
        } => {
            if adapter.resource_name().as_str() != resource_name {
                return Err(DaemonError::UnexpectedProtocolResponse {
                    reason: format!(
                        "runtime adapter resolved `{}` while reconciling `{resource_name}`",
                        adapter.resource_name()
                    ),
                });
            }
            let artifact =
                commands.resolve_install_artifact(&adapter, TrackName::new(track)?, manifest)?;

            Ok(ResolvedDesiredResourceInstallKind::Runtime { adapter, artifact })
        }
    }
}

fn unique_resolved_artifacts(
    installs: &[ResolvedDesiredResourceInstall],
) -> BTreeMap<ArtifactDownloadKey, resources::ManifestArtifact> {
    let mut artifacts = BTreeMap::new();
    for resolved in installs {
        match &resolved.install {
            ResolvedDesiredResourceInstallKind::PhpPair { php, frankenphp } => {
                insert_required_artifact(&mut artifacts, php);
                insert_required_artifact(&mut artifacts, frankenphp);
            }
            ResolvedDesiredResourceInstallKind::Composer { artifact, .. }
            | ResolvedDesiredResourceInstallKind::Runtime { artifact, .. } => {
                insert_required_artifact(&mut artifacts, artifact);
            }
        }
    }

    artifacts
}

fn insert_required_artifact(
    artifacts: &mut BTreeMap<ArtifactDownloadKey, resources::ManifestArtifact>,
    resolved: &resources::ManagedResourceInstallArtifact,
) {
    if !resolved.download_required() {
        return;
    }
    let artifact = resolved.artifact();
    artifacts
        .entry(artifact_download_key(artifact))
        .or_insert_with(|| artifact.clone());
}

fn artifact_download_key(artifact: &resources::ManifestArtifact) -> ArtifactDownloadKey {
    (
        artifact.resource_name().as_str().to_owned(),
        artifact.artifact_version().as_str().to_owned(),
        artifact.sha256().as_str().to_owned(),
    )
}

fn prefetch_artifacts(
    downloads_dir: &Utf8Path,
    client: &(impl resources::ResourceHttpClient + Sync + ?Sized),
    artifacts: BTreeMap<ArtifactDownloadKey, resources::ManifestArtifact>,
    progress: &(impl resources::DownloadProgress + Sync),
) -> BTreeMap<ArtifactDownloadKey, resources::Result<resources::ArtifactDownload>> {
    let (keys, artifacts): (Vec<_>, Vec<_>) = artifacts.into_iter().unzip();
    let downloads = resources::ArtifactDownloader::new(downloads_dir)
        .download_many_with_progress(&artifacts, client, progress);

    keys.into_iter().zip(downloads).collect()
}

fn install_resolved_desired_resource(
    commands: &ManagedResourceCommands,
    downloads: &BTreeMap<ArtifactDownloadKey, resources::Result<resources::ArtifactDownload>>,
    progress: &DaemonDownloadProgress,
    install: &ResolvedDesiredResourceInstallKind,
) -> Result<(), DaemonError> {
    match install {
        ResolvedDesiredResourceInstallKind::PhpPair { php, frankenphp } => {
            let php_download = prefetched_download(downloads, php)?;
            let frankenphp_download = prefetched_download(downloads, frankenphp)?;
            commands.install_resolved_php_pair_with_progress(
                php.clone(),
                php_download,
                frankenphp.as_ref().clone(),
                frankenphp_download,
                progress,
            )?;
        }
        ResolvedDesiredResourceInstallKind::Composer { adapter, artifact } => {
            let download = prefetched_download(downloads, artifact)?;
            commands.install_resolved_artifact_with_progress(
                adapter,
                artifact.clone(),
                download,
                progress,
            )?;
        }
        ResolvedDesiredResourceInstallKind::Runtime { adapter, artifact } => {
            let download = prefetched_download(downloads, artifact)?;
            commands.install_resolved_artifact_with_progress(
                adapter,
                artifact.clone(),
                download,
                progress,
            )?;
        }
    }

    Ok(())
}

fn prefetched_download<'downloads>(
    downloads: &'downloads BTreeMap<
        ArtifactDownloadKey,
        resources::Result<resources::ArtifactDownload>,
    >,
    resolved: &resources::ManagedResourceInstallArtifact,
) -> Result<Option<&'downloads resources::ArtifactDownload>, DaemonError> {
    if !resolved.download_required() {
        return Ok(None);
    }
    let artifact = resolved.artifact();
    let result = downloads
        .get(&artifact_download_key(artifact))
        .ok_or_else(|| DaemonError::UnexpectedProtocolResponse {
            reason: format!(
                "missing prefetched artifact for {} {}",
                artifact.resource_name(),
                artifact.artifact_version()
            ),
        })?;

    result
        .as_ref()
        .map(Some)
        .map_err(|error| resources::ManagedResourceCommandError::from(error.clone()).into())
}

fn resolved_download_failures(
    downloads: &BTreeMap<ArtifactDownloadKey, resources::Result<resources::ArtifactDownload>>,
    install: &ResolvedDesiredResourceInstallKind,
    label: &str,
) -> Vec<(String, DaemonError)> {
    let mut failures = Vec::new();
    match install {
        ResolvedDesiredResourceInstallKind::PhpPair { php, frankenphp } => {
            for (resource_name, resolved) in [("php", php), ("frankenphp", frankenphp.as_ref())] {
                if let Err(error) = prefetched_download(downloads, resolved) {
                    failures.push((
                        format!("{resource_name} {}", resolved.artifact().track()),
                        error,
                    ));
                }
            }
        }
        ResolvedDesiredResourceInstallKind::Composer { artifact, .. }
        | ResolvedDesiredResourceInstallKind::Runtime { artifact, .. } => {
            if let Err(error) = prefetched_download(downloads, artifact) {
                failures.push((label.to_owned(), error));
            }
        }
    }

    failures
}

struct ResourceTrackReconciliationContext<'context> {
    catalog: &'context ManagedResourceRuntimeCatalog,
    supervisor: &'context ProcessSupervisor,
}

type ProjectTrackKey = (String, String);

async fn reconcile_resource_track(
    paths: &PvPaths,
    database: &mut Database,
    reconciliation: &mut ResourceTrackReconciliationContext<'_>,
    resource: &state::ProjectManagedResourceInput,
    allocations: &[ResourceAllocationRecord],
) -> Result<(), DaemonError> {
    let Some(prepared) =
        prepare_resource_track(paths, database, reconciliation, resource, allocations)
            .await
            .map_err(|error| record_resource_runtime_failure(database, resource, error))?
    else {
        return Ok(());
    };
    let completed = prepared.wait().await;
    match finish_resource_track(paths, database, reconciliation.catalog, completed).await {
        Ok(()) => Ok(()),
        Err(error) => Err(record_resource_runtime_failure(database, resource, error)),
    }
}

async fn reconcile_resource_tracks(
    paths: &PvPaths,
    database: &mut Database,
    reconciliation: &mut ResourceTrackReconciliationContext<'_>,
    project: &ProjectRecord,
    plan: &crate::project_env::ProjectResourcePlan,
) -> Result<(), DaemonError> {
    let mut pending = FuturesUnordered::new();
    let mut ready = VecDeque::new();
    let mut failures = Vec::new();
    for resource in &plan.resources {
        if pending.len() == RUNTIME_READINESS_CONCURRENCY_LIMIT
            && let Some(runtime) = pending.next().await
        {
            ready.push_back(runtime);
        }
        let allocations = match desired_allocations(database, project, plan, resource) {
            Ok(allocations) => allocations,
            Err(error) => {
                failures.push((resource_key(resource), error));
                continue;
            }
        };
        let result = {
            let preparation =
                prepare_resource_track(paths, database, reconciliation, resource, &allocations);
            tokio::pin!(preparation);
            loop {
                tokio::select! {
                    result = &mut preparation => break result,
                    Some(runtime) = pending.next(), if !pending.is_empty() => {
                        ready.push_back(runtime);
                    }
                }
            }
        };
        match result {
            Ok(Some(runtime)) => pending.push(runtime.wait()),
            Ok(None) => {}
            Err(error) => {
                let error = record_resource_runtime_failure(database, resource, error);
                failures.push((resource_key(resource), error));
            }
        }
    }

    loop {
        let runtime = if let Some(runtime) = ready.pop_front() {
            runtime
        } else if let Some(runtime) = pending.next().await {
            runtime
        } else {
            break;
        };
        let key = runtime.key();
        let result = {
            let finalization =
                finish_resource_track(paths, database, reconciliation.catalog, runtime);
            tokio::pin!(finalization);
            loop {
                tokio::select! {
                    result = &mut finalization => break result,
                    Some(runtime) = pending.next() => ready.push_back(runtime),
                }
            }
        };
        if let Err(error) = result {
            let resource = state::ProjectManagedResourceInput {
                resource_name: key.0.clone(),
                track: key.1.clone(),
            };
            let error = record_resource_runtime_failure(database, &resource, error);
            failures.push((key, error));
        }
    }

    failures.sort_by(|left, right| left.0.cmp(&right.0));
    if !failures.is_empty() {
        return Err(combined_project_resource_error(
            failures
                .into_iter()
                .map(|((resource_name, track), error)| {
                    ManagedResourceProjectFailure::new(resource_name, track, error)
                })
                .collect(),
        ));
    }

    Ok(())
}

struct PreparedResourceRuntime {
    context: ManagedResourceRuntimeContext,
    allocations: Vec<ResourceAllocationRecord>,
    readiness: PendingManagedResourceReadiness,
}

struct CompletedResourceRuntime {
    context: ManagedResourceRuntimeContext,
    allocations: Vec<ResourceAllocationRecord>,
    readiness: Result<(), DaemonError>,
}

impl PreparedResourceRuntime {
    async fn wait(self) -> CompletedResourceRuntime {
        let Self {
            context,
            allocations,
            readiness,
        } = self;
        let readiness = readiness.wait().await;

        CompletedResourceRuntime {
            context,
            allocations,
            readiness,
        }
    }
}

impl CompletedResourceRuntime {
    fn key(&self) -> ProjectTrackKey {
        (
            self.context.resource_name.clone(),
            self.context.track.clone(),
        )
    }
}

async fn prepare_resource_track(
    paths: &PvPaths,
    database: &mut Database,
    reconciliation: &mut ResourceTrackReconciliationContext<'_>,
    resource: &state::ProjectManagedResourceInput,
    allocations: &[ResourceAllocationRecord],
) -> Result<Option<PreparedResourceRuntime>, DaemonError> {
    let Some(adapter) = reconciliation.catalog.adapter(&resource.resource_name) else {
        if unsupported_resource_has_seeded_env_context(database, resource)? {
            return Ok(None);
        }

        return Err(DaemonError::UnsupportedManagedResourceRuntime {
            resource: resource.resource_name.clone(),
        });
    };
    // The Resources phase installs every artifact, so a missing one here is a failure.
    let Some(track_record) = installed_track(database, &resource.resource_name, &resource.track)?
    else {
        return Err(DaemonError::ManagedResourceArtifactMissing {
            resource: resource.resource_name.clone(),
            track: resource.track.clone(),
        });
    };
    let Some(artifact_path) = track_record.current_artifact_path else {
        return Err(DaemonError::ManagedResourceArtifactMissing {
            resource: resource.resource_name.clone(),
            track: resource.track.clone(),
        });
    };
    let mut attempt = 0;

    loop {
        attempt += 1;
        let ports =
            assign_named_ports(database, adapter, &resource.resource_name, &resource.track)?;
        if ports_occupied_without_recorded_runtime(
            paths,
            reconciliation.supervisor,
            resource,
            &ports,
            adapter.stop_signal(),
        )
        .await?
            && attempt < RESOURCE_START_ATTEMPTS
        {
            cleanup_resource_runtime_files(paths, resource)?;
            release_resource_track_ports(database, &resource.resource_name, &resource.track)?;

            continue;
        }
        let context = ManagedResourceRuntimeContext {
            resource_name: resource.resource_name.clone(),
            track: resource.track.clone(),
            artifact_path: artifact_path.clone(),
            data_dir: paths.resource_data_dir(&resource.resource_name, &resource.track),
            ports,
            env: track_record.env.clone(),
        };
        let env = adapter.resource_env(&context)?;
        let context = ManagedResourceRuntimeContext { env, ..context };
        database.record_managed_resource_track_env_context(
            &resource.resource_name,
            &resource.track,
            &context.env,
        )?;
        let spec = adapter.build_process_spec(paths, &context)?;
        let readiness = adapter.readiness(&context)?;
        match start_or_adopt_runtime(
            reconciliation.supervisor,
            spec,
            adapter.stop_signal(),
            readiness,
            adapter.prepare_runtime(paths, &context),
        )
        .await
        {
            Ok(readiness) => {
                return Ok(Some(PreparedResourceRuntime {
                    context,
                    allocations: allocations.to_vec(),
                    readiness,
                }));
            }
            Err(DaemonError::NonPvManagedResourceRuntimeListener { .. })
                if attempt < RESOURCE_START_ATTEMPTS =>
            {
                cleanup_resource_runtime_files(paths, resource)?;
                release_resource_track_ports(database, &resource.resource_name, &resource.track)?;
            }
            Err(error) => {
                return Err(runtime_start_error(
                    paths,
                    &resource.resource_name,
                    &resource.track,
                    error,
                ));
            }
        }
    }
}

async fn finish_resource_track(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &ManagedResourceRuntimeCatalog,
    completed: CompletedResourceRuntime,
) -> Result<(), DaemonError> {
    completed.readiness.map_err(|error| {
        runtime_start_error(
            paths,
            &completed.context.resource_name,
            &completed.context.track,
            error,
        )
    })?;
    let Some(adapter) = catalog.adapter(&completed.context.resource_name) else {
        return Err(DaemonError::UnsupportedManagedResourceRuntime {
            resource: completed.context.resource_name,
        });
    };
    if let Err(error) = adapter
        .reconcile_allocations(
            paths,
            database,
            &completed.context,
            &completed.context.env,
            &completed.allocations,
        )
        .await
    {
        return Err(record_allocation_reconciliation_failure(
            database,
            &completed.allocations,
            error,
        ));
    }
    database.record_runtime_observed_snapshot(
        RuntimeSubject::Resource {
            name: completed.context.resource_name,
            track: completed.context.track,
        },
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;

    Ok(())
}

fn runtime_start_error(
    paths: &PvPaths,
    resource: &str,
    track: &str,
    error: DaemonError,
) -> DaemonError {
    if resource == "postgres" {
        DaemonError::PostgresRuntimeStartFailed {
            config: resources::postgres_user_config(paths, track),
            log: paths.resource_log(resource, track),
            source: Box::new(error),
        }
    } else {
        error
    }
}

fn record_resource_runtime_failure(
    database: &mut Database,
    resource: &state::ProjectManagedResourceInput,
    reconciliation: DaemonError,
) -> DaemonError {
    let message = reconciliation.to_string();
    match database.record_runtime_observed_snapshot(
        runtime_subject(resource),
        RuntimeObservedStatus::Failed,
        Some(&message),
    ) {
        Ok(_observed) => reconciliation,
        Err(recording) => DaemonError::ManagedResourceRuntimeFailureRecordingFailed {
            resource_name: resource.resource_name.clone(),
            track: resource.track.clone(),
            reconciliation: Box::new(reconciliation),
            recording: Box::new(recording.into()),
        },
    }
}

fn runtime_subject(resource: &state::ProjectManagedResourceInput) -> RuntimeSubject {
    RuntimeSubject::Resource {
        name: resource.resource_name.clone(),
        track: resource.track.clone(),
    }
}

fn resource_key(resource: &state::ProjectManagedResourceInput) -> ProjectTrackKey {
    (resource.resource_name.clone(), resource.track.clone())
}

fn unsupported_resource_has_seeded_env_context(
    database: &Database,
    resource: &state::ProjectManagedResourceInput,
) -> Result<bool, DaemonError> {
    let has_context = database
        .managed_resource_tracks()?
        .into_iter()
        .any(|track| {
            track.resource_name == resource.resource_name
                && track.track == resource.track
                && !track.env.is_empty()
        });

    Ok(has_context)
}

fn combined_project_resource_error(
    mut failures: Vec<ManagedResourceProjectFailure>,
) -> DaemonError {
    if failures.len() == 1 {
        return failures.remove(0).into_error();
    }

    DaemonError::ManagedResourceProjectFailures { failures }
}

pub(crate) fn installed_track(
    database: &Database,
    resource_name: &str,
    track: &str,
) -> Result<Option<ManagedResourceTrackRecord>, DaemonError> {
    let Some(record) = database
        .managed_resource_tracks()?
        .into_iter()
        .find(|record| record.resource_name == resource_name && record.track == track)
    else {
        return Ok(None);
    };

    if record.desired_state == ManagedResourceDesiredState::Removed {
        return Err(DaemonError::ManagedResourceTrackRemoved {
            resource: resource_name.to_string(),
            track: track.to_string(),
        });
    }
    if record.current_artifact_path.is_none() {
        return Ok(None);
    }

    Ok(Some(record))
}

/// Requires both sides of an installed PHP pair. The Resources phase owns every install, so an
/// apply that follows one only reports a pair it did not provide.
pub(crate) fn ensure_installed_php_pair(
    database: &Database,
    track: &str,
) -> Result<(), DaemonError> {
    for resource_name in ["php", "frankenphp"] {
        if installed_track(database, resource_name, track)?.is_none() {
            return Err(DaemonError::ManagedResourceArtifactMissing {
                resource: resource_name.to_owned(),
                track: track.to_owned(),
            });
        }
    }

    Ok(())
}

fn assign_named_ports(
    database: &mut Database,
    adapter: &dyn ManagedResourceRuntimeAdapter,
    resource_name: &str,
    track: &str,
) -> Result<BTreeMap<String, u16>, DaemonError> {
    let result = assign_named_ports_inner(database, adapter, resource_name, track);

    if result.is_err() {
        release_resource_track_ports(database, resource_name, track)?;
    }

    result
}

fn assign_named_ports_inner(
    database: &mut Database,
    adapter: &dyn ManagedResourceRuntimeAdapter,
    resource_name: &str,
    track: &str,
) -> Result<BTreeMap<String, u16>, DaemonError> {
    let mut assignments = BTreeMap::new();

    for port_spec in adapter.port_specs() {
        if port_spec.name == RESERVED_RESOURCE_PORT_NAME {
            return Err(DaemonError::ManagedResourcePortNameReserved {
                resource: resource_name.to_string(),
                track: track.to_string(),
                port: port_spec.name.to_string(),
            });
        }

        let assignment = database.assign_port(
            PortRequest::resource_port(
                resource_name,
                track,
                port_spec.name,
                port_spec.preferred_port,
                RUNTIME_PORT_FALLBACK_START,
                RUNTIME_PORT_FALLBACK_END,
            ),
            loopback_tcp_port_available,
        )?;

        assignments.insert(port_spec.name.to_string(), assignment.port);
    }

    Ok(assignments)
}

async fn ports_occupied_without_recorded_runtime(
    paths: &PvPaths,
    supervisor: &ProcessSupervisor,
    resource: &state::ProjectManagedResourceInput,
    ports: &BTreeMap<String, u16>,
    stop_signal: StopSignal,
) -> Result<bool, DaemonError> {
    if ports
        .values()
        .all(|port| loopback_tcp_port_available(*port))
    {
        return Ok(false);
    }
    let metadata_path = paths.resource_runtime_metadata(&resource.resource_name, &resource.track);
    if supervisor.subject_runtime_is_live(&metadata_path)? {
        return Ok(false);
    }
    // The listener may belong to a runtime whose monitor died. Recover it before treating the
    // port as foreign and discarding PV's records.
    supervisor
        .stop_subject(&metadata_path, stop_signal, RESOURCE_STOP_GRACE_PERIOD)
        .await?;

    Ok(ports
        .values()
        .any(|port| !loopback_tcp_port_available(*port)))
}

async fn start_or_adopt_runtime(
    supervisor: &ProcessSupervisor,
    spec: ProcessSpec,
    stop_signal: StopSignal,
    readiness: ManagedResourceReadiness,
    prepare: impl Future<Output = Result<(), DaemonError>>,
) -> Result<PendingManagedResourceReadiness, DaemonError> {
    if supervisor.adopt(&spec)?.is_some() {
        return Ok(PendingManagedResourceReadiness {
            spec,
            stop_signal,
            readiness,
            process: None,
        });
    }
    // Whatever monitor the subject still has, including one a cancelled start left with no record.
    if supervisor
        .stop_subject(&spec.metadata_path, stop_signal, RESOURCE_STOP_GRACE_PERIOD)
        .await?
    {
        delete_optional_file(&spec.metadata_path)?;
    } else if let ManagedResourceReadiness::TcpHttp(check) = &readiness
        && crate::supervisor::probe_readiness_once(check).await.is_ok()
    {
        return Err(DaemonError::NonPvManagedResourceRuntimeListener { name: spec.name });
    }

    prepare.await?;
    let process = supervisor.start(spec.clone()).await?;

    Ok(PendingManagedResourceReadiness {
        spec,
        stop_signal,
        readiness,
        process: Some(process),
    })
}

struct PendingManagedResourceReadiness {
    spec: ProcessSpec,
    stop_signal: StopSignal,
    readiness: ManagedResourceReadiness,
    process: Option<ManagedProcess>,
}

impl PendingManagedResourceReadiness {
    async fn wait(mut self) -> Result<(), DaemonError> {
        let readiness_wait = wait_for_managed_resource_readiness(&self.readiness);
        let Some(mut process) = self.process.take() else {
            return readiness_wait.await;
        };
        if let Err(error) = wait_for_started_runtime_readiness(
            &mut process,
            &self.spec.name,
            readiness_wait,
            RESOURCE_PROCESS_EXIT_POLL_INTERVAL,
        )
        .await
        {
            process
                .stop_with(self.stop_signal, RESOURCE_STOP_GRACE_PERIOD)
                .await?;
            cleanup_started_runtime_files(&self.spec)?;

            return Err(error);
        }
        clock::poll(RESOURCE_PROCESS_EXIT_POLL_INTERVAL).await;
        if process.has_exited()? {
            // Releases the monitor, which logs the exit it holds.
            process
                .stop_with(self.stop_signal, RESOURCE_STOP_GRACE_PERIOD)
                .await?;
            cleanup_started_runtime_files(&self.spec)?;

            return Err(runtime_exited_before_readiness_error(&self.spec.name));
        }

        Ok(())
    }
}

async fn wait_for_managed_resource_readiness(
    readiness: &ManagedResourceReadiness,
) -> Result<(), DaemonError> {
    match readiness {
        ManagedResourceReadiness::TcpHttp(check) => {
            wait_for_readiness(check.clone(), &RESOURCE_READINESS_TIMEOUT).await
        }
        ManagedResourceReadiness::Async(check) => wait_for_async_readiness(check).await,
    }
}

async fn wait_for_async_readiness(
    readiness: &AsyncManagedResourceReadiness,
) -> Result<(), DaemonError> {
    let deadline = Deadline::after(&RESOURCE_READINESS_TIMEOUT);

    // Check at least once, even when the budget passed before the first check could start.
    let last_error = loop {
        let error = match deadline
            .timeout(&RESOURCE_READINESS_TIMEOUT, (readiness.check)())
            .await
        {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => error.to_string(),
            Err(elapsed) => break elapsed.to_string(),
        };
        clock::poll(ASYNC_READINESS_POLL_INTERVAL).await;
        if deadline.is_expired() {
            break error;
        }
    };

    Err(DaemonError::ReadinessTimedOut {
        check: format!("async:{}", readiness.name),
        timeout_ms: RESOURCE_READINESS_TIMEOUT.duration().as_millis(),
        last_error: Some(last_error),
    })
}

fn cleanup_started_runtime_files(spec: &ProcessSpec) -> Result<(), DaemonError> {
    delete_optional_file(&spec.metadata_path)?;
    delete_optional_file(&spec.config_path)?;

    Ok(())
}

fn desired_allocations(
    database: &Database,
    project: &ProjectRecord,
    plan: &crate::project_env::ProjectResourcePlan,
    resource: &state::ProjectManagedResourceInput,
) -> Result<Vec<ResourceAllocationRecord>, DaemonError> {
    let Some(allocation_plan) = plan.allocations.get(&resource.resource_name) else {
        return Ok(Vec::new());
    };
    let desired_names = allocation_plan
        .allocations
        .iter()
        .map(|allocation| allocation.allocation_name.as_str())
        .collect::<BTreeSet<_>>();
    let allocations = database
        .resource_allocations(&project.id, &resource.resource_name)?
        .into_iter()
        .filter(|allocation| {
            allocation.track == resource.track
                && desired_names.contains(allocation.allocation_name.as_str())
        })
        .collect();

    Ok(allocations)
}

async fn stop_undemanded_catalog_runtimes(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &ManagedResourceRuntimeCatalog,
    supervisor: &ProcessSupervisor,
    demanded_tracks: &BTreeSet<DemandedResourceTrack>,
) -> Result<(), DaemonError> {
    let tracks = database.managed_resource_tracks()?;

    for track in tracks {
        let Some(adapter) = catalog.adapter(&track.resource_name) else {
            continue;
        };
        let prune_postgres_config = track.resource_name == "postgres"
            && track.desired_state == ManagedResourceDesiredState::Removed
            && track.removal_prune;
        if (track.usage_count > 0
            || demanded_tracks.contains(&DemandedResourceTrack::new(
                track.resource_name.clone(),
                track.track.clone(),
            )))
            && !prune_postgres_config
        {
            continue;
        }

        if track.resource_name == "postgres"
            && track.desired_state == ManagedResourceDesiredState::Installed
            && track.current_artifact_path.is_some()
        {
            resources::ensure_postgres_user_config(paths, &track.track)?;
        }
        stop_resource_runtime(paths, database, supervisor, &track, adapter.stop_signal()).await?;
        if prune_postgres_config {
            state::fs::remove_file_if_exists(&resources::postgres_user_config(
                paths,
                &track.track,
            ))?;
        }
    }

    Ok(())
}

async fn stop_resource_runtime(
    paths: &PvPaths,
    database: &mut Database,
    supervisor: &ProcessSupervisor,
    track: &ManagedResourceTrackRecord,
    stop_signal: StopSignal,
) -> Result<(), DaemonError> {
    supervisor
        .stop_subject(
            &paths.resource_runtime_metadata(&track.resource_name, &track.track),
            stop_signal,
            RESOURCE_STOP_GRACE_PERIOD,
        )
        .await?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::Resource {
            name: track.resource_name.clone(),
            track: track.track.clone(),
        },
        RuntimeObservedStatus::Stopped,
        Some("Managed Resource runtime stopped; no Projects require this track"),
    )?;
    cleanup_resource_runtime(paths, database, track)?;

    Ok(())
}

fn cleanup_resource_runtime(
    paths: &PvPaths,
    database: &mut Database,
    track: &ManagedResourceTrackRecord,
) -> Result<(), DaemonError> {
    cleanup_resource_runtime_files_for_track(paths, &track.resource_name, &track.track)?;
    release_resource_track_ports(database, &track.resource_name, &track.track)?;

    Ok(())
}

fn cleanup_resource_runtime_files(
    paths: &PvPaths,
    resource: &state::ProjectManagedResourceInput,
) -> Result<(), DaemonError> {
    cleanup_resource_runtime_files_for_track(paths, &resource.resource_name, &resource.track)
}

fn cleanup_resource_runtime_files_for_track(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
) -> Result<(), DaemonError> {
    delete_optional_file(&paths.resource_runtime_metadata(resource_name, track))?;
    delete_optional_file(&paths.resource_runtime_config(resource_name, track))?;

    Ok(())
}

fn release_resource_track_ports(
    database: &mut Database,
    resource_name: &str,
    track: &str,
) -> Result<(), DaemonError> {
    let port_owners = database
        .assigned_ports()?
        .into_iter()
        .filter_map(|assignment| match assignment.owner {
            PortOwner::Resource {
                name,
                track: owner_track,
                port,
            } if name == resource_name && owner_track == track => Some(PortOwner::Resource {
                name,
                track: owner_track,
                port,
            }),
            _ => None,
        })
        .collect::<Vec<_>>();

    for owner in port_owners {
        database.release_port(owner)?;
    }

    Ok(())
}

fn delete_optional_file(path: &Utf8Path) -> Result<(), DaemonError> {
    match state::fs::delete_file(path) {
        Ok(()) => Ok(()),
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[doc(hidden)]
pub(crate) fn fake_runtime_catalog(
    manifest_url: &str,
) -> Result<ManagedResourceRuntimeCatalog, DaemonError> {
    Ok(ManagedResourceRuntimeCatalog::with_adapter(
        ManagedResourceInstallOptions {
            manifest_url: manifest_url.to_string(),
            target_platform: resources::TargetPlatform::current()?,
        },
        fake::FakeMailpitRuntimeAdapter::new()?,
    ))
}

#[cfg(test)]
#[doc(hidden)]
pub(crate) fn fake_runtime_catalog_with_manifest_client(
    manifest_url: &str,
    client: impl resources::ResourceHttpClient + Send + Sync + 'static,
) -> Result<ManagedResourceRuntimeCatalog, DaemonError> {
    let mut catalog = fake_runtime_catalog(manifest_url)?;
    catalog.http_client = Some(Arc::new(client));

    Ok(catalog)
}

#[cfg(test)]
#[doc(hidden)]
pub(crate) fn fake_unready_runtime_catalog(
    manifest_url: &str,
) -> Result<ManagedResourceRuntimeCatalog, DaemonError> {
    Ok(ManagedResourceRuntimeCatalog::with_adapter(
        ManagedResourceInstallOptions {
            manifest_url: manifest_url.to_string(),
            target_platform: resources::TargetPlatform::current()?,
        },
        fake::FakeMailpitRuntimeAdapter::unready()?,
    ))
}

#[cfg(test)]
#[doc(hidden)]
pub(crate) fn rustfs_runtime_catalog(
    manifest_url: &str,
) -> Result<ManagedResourceRuntimeCatalog, DaemonError> {
    Ok(ManagedResourceRuntimeCatalog::with_adapter(
        ManagedResourceInstallOptions {
            manifest_url: manifest_url.to_string(),
            target_platform: resources::TargetPlatform::current()?,
        },
        rustfs::RustfsRuntimeAdapter,
    ))
}

#[cfg(test)]
#[doc(hidden)]
pub(crate) fn postgres_runtime_catalog(
    manifest_url: &str,
) -> Result<ManagedResourceRuntimeCatalog, DaemonError> {
    Ok(ManagedResourceRuntimeCatalog::with_adapter(
        ManagedResourceInstallOptions {
            manifest_url: manifest_url.to_string(),
            target_platform: resources::TargetPlatform::current()?,
        },
        postgres::PostgresRuntimeAdapter::new(resources::TargetPlatform::current()?),
    ))
}
