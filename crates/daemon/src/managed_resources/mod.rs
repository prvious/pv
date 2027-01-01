mod mailpit;
mod mysql;
#[cfg(test)]
mod mysql_tests;
mod postgres;
mod redis;
mod removal;
#[cfg(test)]
mod runtime_contracts;
mod rustfs;
mod sql;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use mailpit::MailpitRuntimeAdapter;
pub(crate) use removal::remove_uninstalled_tracks;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use futures_util::{StreamExt, stream::FuturesUnordered};
use platform::clock::{self, Limit};
use platform::loopback_tcp_port_available;
use protocol::ManagedResourceUpdateCheck as ProtocolUpdateCheck;
use resources::{
    ManagedResourceCommandError, ManagedResourceCommands, ManagedResourceTrack,
    ManagedResourceUpdate, ManifestPolicy, ResolvedInstall, ResourceAdapter, TrackName,
};
use sqlx::postgres::PgPool;
use state::{
    Database, EnvContextValues, JobDiagnosticSubject, ManagedResourceDesiredState,
    ManagedResourceTrackRecord, PendingCleanupRecord, PortAssignment, PortRequest, ProjectRecord,
    PvPaths, RUNTIME_PORTS, ResourceAllocationRecord, ResourceAllocationStatus, ResourceTrack,
    RuntimeObservedStatus, RuntimeSubject,
};
use tokio::sync::RwLock;

use crate::jobs::{DaemonDownloadProgress, ForegroundJobProgress, JobSuccess};
use crate::project_env::{PlannedResource, planned_allocations, record_project_env_failure};
use crate::reconciliation::UpdateScope;
use crate::supervisor::{
    RUNTIME_READINESS_CONCURRENCY_LIMIT, runtime_exited_before_readiness_error,
    wait_for_started_runtime_readiness,
};
use crate::worktrees::returning_worktrees;
use crate::{DaemonError, ProcessSpec, ReadinessCheck, Result, supervisor};

const RESOURCE_HOST: &str = "127.0.0.1";
/// Give a newly started database time to replay its logs before we stop it for failing readiness.
pub(crate) const RESOURCE_STARTUP_TIMEOUT: Limit =
    Limit::new("resource startup", Duration::from_secs(120));
/// Adoption and checks of an already running resource use the shorter budget.
pub(crate) const RESOURCE_READINESS_TIMEOUT: Limit =
    Limit::new("resource readiness", Duration::from_secs(15));
const RESOURCE_STOP_GRACE_PERIOD: Duration = Duration::from_secs(10);
const RESOURCE_PROCESS_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const RESOURCE_START_ATTEMPTS: usize = 10;
const UNDEMANDED_RUNTIME: &str = "Managed Resource runtime stopped; no Projects require this track";
const RESERVED_RESOURCE_PORT_NAME: &str = "default";
/// How many allocation objects one job deletes, so unlinking many Projects at once can't hold up
/// other jobs. The next health scan requests a job for the rest.
const CLEANUPS_PER_JOB: usize = 50;
/// Nothing listens on loopback port 9, so a test daemon's manifest fetch fails at once. The
/// compiled default is a `.test` host, which a Mac with PV installed resolves to its own Gateway.
pub(crate) const OFFLINE_MANIFEST_URL: &str = "https://127.0.0.1:9/manifest.json";

#[derive(Clone, Debug)]
pub(crate) struct ManagedResourceRuntimeContext {
    pub resource_name: String,
    pub track: String,
    pub artifact_path: Utf8PathBuf,
    pub data_dir: Utf8PathBuf,
    pub ports: BTreeMap<String, u16>,
    pub env: EnvContextValues,
    postgres_admin: Option<PgPool>,
}

impl ManagedResourceRuntimeContext {
    fn from_track(paths: &PvPaths, record: &ManagedResourceTrackRecord) -> Option<Self> {
        Some(Self {
            artifact_path: record.current_artifact_path.clone()?,
            data_dir: paths.resource_data_dir(&record.resource_name, &record.track),
            resource_name: record.resource_name.clone(),
            track: record.track.clone(),
            ports: BTreeMap::new(),
            env: record.env.clone(),
            postgres_admin: None,
        })
    }

    fn prepare_admin(&mut self) -> Result<()> {
        // Only this attempt's readiness and allocations share a login. The pool
        // connects on first use, after PV has started or adopted the listener.
        if self.resource_name == "postgres" {
            self.postgres_admin = Some(sql::postgres_admin(self.required_port("postgres")?));
        }
        Ok(())
    }

    fn required_port(&self, name: &str) -> Result<u16> {
        self.ports
            .get(name)
            .copied()
            .ok_or_else(|| DaemonError::ManagedResourcePortMissing {
                resource: self.resource_name.clone(),
                track: self.track.clone(),
                port: name.to_owned(),
            })
    }

    fn executable(&self) -> Result<Utf8PathBuf> {
        let descriptor = resources::registry::resolve_canonical(&self.resource_name)?;
        Ok(self.artifact_path.join(descriptor.executable))
    }

    fn json_process_spec(
        &self,
        paths: &PvPaths,
        settings: impl IntoIterator<Item = (&'static str, serde_json::Value)>,
        arguments: Vec<String>,
    ) -> Result<ProcessSpec> {
        let mut config = BTreeMap::from([
            ("resource", self.resource_name.as_str().into()),
            ("track", self.track.as_str().into()),
            ("data_dir", self.data_dir.as_str().into()),
        ]);
        config.extend(settings);
        let config_path = paths.resource_runtime_config(&self.resource_name, &self.track);
        write_runtime_config(&config_path, &serde_json::to_string_pretty(&config)?)?;
        self.process_spec(paths, config_path, arguments)
    }

    fn process_spec(
        &self,
        paths: &PvPaths,
        config_path: Utf8PathBuf,
        arguments: Vec<String>,
    ) -> Result<ProcessSpec> {
        Ok(ProcessSpec {
            name: format!("{}-{}", self.resource_name, self.track),
            command: self.executable()?,
            arguments,
            private_environment: BTreeMap::new(),
            config_path,
            config_fingerprint: None,
            log_path: paths.resource_log(&self.resource_name, &self.track),
            metadata_path: paths.resource_runtime_metadata(&self.resource_name, &self.track),
            resource_name: self.resource_name.clone(),
            track: self.track.clone(),
        })
    }
}

// Every Project sharing a running track can prepare the same files in one reconciliation.
fn write_runtime_config(path: &Utf8Path, content: &str) -> state::Result<()> {
    if !state::fs::sensitive_file_matches(path, content) {
        state::fs::write_sensitive_file(path, content)?;
    }
    Ok(())
}

#[async_trait]
pub(crate) trait ManagedResourceRuntimeAdapter: Send + Sync {
    fn resource_name(&self) -> &'static str;

    /// Named ports and their preferred numbers, in order of assignment.
    fn port_specs(&self) -> &[(&str, u16)];

    async fn prepare_runtime(
        &self,
        _paths: &PvPaths,
        _context: &ManagedResourceRuntimeContext,
    ) -> Result<()> {
        Ok(())
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec>;

    fn readiness(&self, context: &ManagedResourceRuntimeContext) -> Result<ReadinessCheck>;

    fn resource_env(&self, context: &ManagedResourceRuntimeContext) -> Result<EnvContextValues>;

    async fn reconcile_allocations(
        &self,
        _paths: &PvPaths,
        _database: &mut Database,
        _context: &ManagedResourceRuntimeContext,
        _allocations: &[ResourceAllocationRecord],
    ) -> Result<()> {
        Ok(())
    }

    /// Deletes the object behind one Resource allocation: a database and its test copies, the keys
    /// under a prefix, or a bucket and its contents. Keeps whatever belongs to one of
    /// `other_names`, the other objects recorded on the track. Deleting an object that is already
    /// gone succeeds.
    async fn delete_allocation(
        &self,
        _context: &ManagedResourceRuntimeContext,
        _generated_name: &str,
        _other_names: &[String],
    ) -> Result<()> {
        let resource = self.resource_name().to_string();

        Err(resources::ResourcesError::UnsupportedResourceAllocation { resource }.into())
    }
}

pub struct RuntimeCatalog {
    adapters: BTreeMap<&'static str, Box<dyn ManagedResourceRuntimeAdapter>>,
    // Initializers can run together, but the server must drain them, and the deletion of
    // uninstalled tracks, before cancelling jobs.
    pub(crate) initializers: RwLock<()>,
    manifest_url: Option<String>,
    pub(crate) target_platform: resources::TargetPlatform,
    http_client: Arc<dyn resources::ResourceHttpClient + Send + Sync>,
}

#[derive(Debug)]
pub(crate) struct ManagedResourceUpdateReport {
    pub installed_count: usize,
    pub update: ManagedResourceUpdate,
    pub failure: Option<DaemonError>,
}

impl RuntimeCatalog {
    pub(crate) fn production() -> Result<Self> {
        let catalog = Self::with_client(None, resources::UreqResourceHttpClient::default())?;
        Ok(catalog
            .with_adapter(MailpitRuntimeAdapter)
            .with_adapter(redis::RedisRuntimeAdapter::DEFAULT)
            .with_adapter(rustfs::RustfsRuntimeAdapter::DEFAULT)
            .with_adapter(sql::SqlEngine::Mysql)
            .with_adapter(sql::SqlEngine::Postgres))
    }

    /// An empty catalog whose artifact manifest is offline.
    pub fn without_adapters() -> Result<Self> {
        Self::for_manifest(OFFLINE_MANIFEST_URL)
    }

    pub(crate) fn for_manifest(manifest_url: impl Into<String>) -> Result<Self> {
        Self::new(manifest_url, resources::UreqResourceHttpClient::default())
    }

    /// An empty catalog using the supplied manifest and HTTP client.
    pub fn new(
        manifest_url: impl Into<String>,
        client: impl resources::ResourceHttpClient + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::with_client(Some(manifest_url.into()), client)
    }

    fn with_client(
        manifest_url: Option<String>,
        client: impl resources::ResourceHttpClient + Send + Sync + 'static,
    ) -> Result<Self> {
        Ok(Self {
            adapters: BTreeMap::new(),
            initializers: RwLock::new(()),
            manifest_url,
            target_platform: resources::TargetPlatform::current()?,
            http_client: Arc::new(client),
        })
    }

    pub(crate) fn with_adapter(
        mut self,
        adapter: impl ManagedResourceRuntimeAdapter + 'static,
    ) -> Self {
        self.adapters
            .insert(adapter.resource_name(), Box::new(adapter));
        self
    }

    fn commands(&self, paths: PvPaths) -> Result<ManagedResourceCommands> {
        // A channel switch need not replace the running daemon.
        match &self.manifest_url {
            Some(url) => Ok(ManagedResourceCommands::new(
                paths,
                url,
                self.target_platform,
            )),
            None => Ok(ManagedResourceCommands::for_machine(
                paths,
                self.target_platform,
            )?),
        }
    }

    fn adapter(&self, resource_name: &str) -> Option<&dyn ManagedResourceRuntimeAdapter> {
        self.adapters.get(resource_name).map(Box::as_ref)
    }

    async fn prepare_runtime(
        &self,
        paths: &PvPaths,
        adapter: &dyn ManagedResourceRuntimeAdapter,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<()> {
        let _initializing = self.initializers.read().await;
        adapter.prepare_runtime(paths, context).await
    }

    fn require_adapter(&self, resource_name: &str) -> Result<&dyn ManagedResourceRuntimeAdapter> {
        self.adapter(resource_name)
            .ok_or_else(|| DaemonError::UnsupportedManagedResourceRuntime {
                resource: resource_name.to_owned(),
            })
    }

    /// Whether this catalog contains a runtime adapter for the Managed Resource.
    pub(crate) fn has_adapter(&self, resource_name: &str) -> bool {
        self.adapters.contains_key(resource_name)
    }

    pub(crate) fn persisted_health_probe(
        &self,
        paths: &PvPaths,
        track: &ManagedResourceTrackRecord,
        assignments: &[PortAssignment],
    ) -> Result<Option<ReadinessCheck>> {
        let Some(adapter) = self.adapter(&track.resource_name) else {
            return Ok(None);
        };
        let Some(mut context) = ManagedResourceRuntimeContext::from_track(paths, track) else {
            return Ok(None);
        };
        context.ports =
            PortAssignment::resource_ports(assignments, &track.resource_name, &track.track);
        if adapter
            .port_specs()
            .iter()
            .any(|(name, _)| !context.ports.contains_key(*name))
        {
            return Ok(None);
        }
        adapter.readiness(&context).map(Some)
    }

    fn artifact_adapter(&self, name: &str) -> Result<ResourceAdapter> {
        self.require_adapter(name)?;
        Ok(ResourceAdapter::for_target(name, self.target_platform)?)
    }
}

/// Reconciles one resource track for an explicit set of dependent Projects, installing
/// a missing artifact first when the catalog provides a runtime adapter. Returns
/// whether an install ran alongside any per-Project allocation failures.
pub(crate) async fn reconcile_persisted_resource_track(
    paths: &PvPaths,
    database: &mut Database,
    resource: &ResourceTrack,
    catalog: &RuntimeCatalog,
    projects: &[ProjectRecord],
    progress: DaemonDownloadProgress,
) -> Result<(bool, BTreeMap<String, DaemonError>)> {
    let (resource_name, track) = resource.key();
    if projects.is_empty() {
        let records = database.managed_resource_tracks()?;
        if let Some(track_record) = ManagedResourceTrackRecord::find(&records, resource_name, track)
        {
            if track_record.usage_count > 0 {
                return Err(DaemonError::unexpected(format!(
                    "resource {resource_name} track {track} has usage without dependent Projects"
                )));
            }
            if catalog.has_adapter(resource_name) {
                stop_resource_runtime(paths, database, track_record, UNDEMANDED_RUNTIME).await?;
            }
        }

        return Ok((false, BTreeMap::new()));
    }

    let mut project_failures = BTreeMap::new();
    let result = async {
        let installed =
            install_missing_resource_tracks(paths, catalog, [resource], progress).await?;
        let Some(context) = reconcile_resource_track(paths, database, catalog, resource).await?
        else {
            return Ok(installed);
        };

        let adapter = catalog.require_adapter(resource_name)?;
        for project in projects {
            let mut allocations = database.resource_allocations(&project.id, resource_name)?;
            allocations.retain(|allocation| {
                allocation.track == track && allocation.status != ResourceAllocationStatus::Inactive
            });
            match apply_allocations(paths, database, adapter, &context, &allocations).await {
                Ok(()) => {}
                Err(error @ DaemonError::ProjectAllocationFailureRecordingFailed { .. }) => {
                    return Err(error);
                }
                Err(error) => {
                    project_failures.insert(project.id.clone(), error);
                }
            }
        }
        Ok(installed)
    }
    .await;

    let reconciliation = match result {
        Ok(installed) => return Ok((installed, project_failures)),
        Err(error) => error,
    };
    for project in projects {
        // A failure to invalidate one Project stops the pass. Keep any earlier
        // Project failures and leave the other observations alone.
        let error = project_failures.get(&project.id).unwrap_or(&reconciliation);
        if let DaemonError::ProjectAllocationFailureRecordingFailed { project_id, .. } = error
            && project_id != &project.id
        {
            continue;
        }
        if let Err(recording) =
            record_project_env_failure(database, &project.id, &error.to_string())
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

async fn apply_allocations(
    paths: &PvPaths,
    database: &mut Database,
    adapter: &dyn ManagedResourceRuntimeAdapter,
    context: &ManagedResourceRuntimeContext,
    allocations: &[ResourceAllocationRecord],
) -> Result<()> {
    let Err(error) = adapter
        .reconcile_allocations(paths, database, context, allocations)
        .await
    else {
        return Ok(());
    };
    if let Some(allocation) = allocations.first()
        && let Err(recording) = database.invalidate_project_resource_allocation_readiness(
            &allocation.project_id,
            &allocation.resource_name,
            &allocation.track,
        )
    {
        return Err(DaemonError::ProjectAllocationFailureRecordingFailed {
            project_id: allocation.project_id.clone(),
            allocation: Box::new(error),
            recording: Box::new(recording.into()),
        });
    }
    Err(error)
}

pub(crate) fn require_resource_restart_eligible(
    paths: &PvPaths,
    database: &Database,
    resource: &ResourceTrack,
) -> Result<ManagedResourceRuntimeContext> {
    let (resource_name, track) = resource.key();
    let records = database.managed_resource_tracks()?;
    let context = ManagedResourceTrackRecord::installed(&records, resource_name, track)
        .and_then(|record| ManagedResourceRuntimeContext::from_track(paths, record))
        .ok_or_else(|| ManagedResourceCommandError::TrackNotInstalled {
            resource: resource_name.to_owned(),
            track: track.to_owned(),
        })?;
    let metadata_path = paths.resource_runtime_metadata(resource_name, track);
    if supervisor::adopt_recorded(paths, &metadata_path)?.is_none() {
        return Err(DaemonError::ManagedResourceNotRunning {
            resource: resource_name.to_owned(),
            track: track.to_owned(),
        });
    }
    Ok(context)
}

pub(crate) async fn restart_running_resource(
    paths: &PvPaths,
    resource: &ResourceTrack,
    catalog: &RuntimeCatalog,
    progress: ForegroundJobProgress,
) -> Result<JobSuccess> {
    let (resource_name, track) = resource.key();
    let adapter = catalog.require_adapter(resource_name)?;
    let mut database = Database::open(paths)?;
    let runtime_subject = runtime_subject(resource);
    let skipped = |state| {
        Ok(JobSuccess::skipped_resource_restart(
            resource_name,
            track,
            state,
        ))
    };
    let mut context = match require_resource_restart_eligible(paths, &database, resource) {
        Ok(context) => context,
        Err(DaemonError::ManagedResourceCommand(
            ManagedResourceCommandError::TrackNotInstalled { .. },
        )) => return skipped("installed"),
        Err(DaemonError::ManagedResourceNotRunning { .. })
            if runtime_subject.status_in(&database.runtime_observed_states()?)
                == Some(RuntimeObservedStatus::Stopped) =>
        {
            return skipped("running");
        }
        Err(error) => return Err(error),
    };
    context.ports = assign_named_ports(&mut database, adapter, resource_name, track)?;
    let spec = adapter.build_process_spec(paths, &context)?;
    let readiness = adapter.readiness(&context)?;
    catalog.prepare_runtime(paths, adapter, &context).await?;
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
    let result = async {
        supervisor::stop_subject(paths, &spec.metadata_path).await?;
        progress
            .log(format!(
                "Starting {resource_name} track {track} and waiting for readiness"
            ))
            .await;
        async {
            // The restart prepared the config before stopping so Postgres could validate it.
            let ready = start_or_adopt_runtime(paths, spec, readiness, async { Ok(()) }).await?;
            ready.await
        }
        .await
        .map_err(|error| runtime_start_error(paths, resource_name, track, error))
    }
    .await;
    result.map_err(|error| record_resource_runtime_failure(&mut database, resource, error))?;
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
    Ok(JobSuccess {
        summary,
        coverage: vec![JobDiagnosticSubject::Resource(resource.clone())],
    })
}

pub(crate) fn update_check(
    paths: PvPaths,
    catalog: &RuntimeCatalog,
) -> Result<ProtocolUpdateCheck> {
    state::UpdateLock::require_no_update_in_progress(&paths)?;

    let check = catalog
        .commands(paths.clone())?
        .check_updates(catalog.http_client.as_ref())?;
    for warning in &check.manifest_warnings {
        crate::structured_log::artifact_manifest_warning(&paths, warning);
    }
    Ok(ProtocolUpdateCheck {
        managed_resources: check.tracks,
    })
}

pub(crate) async fn update_installed_with_progress(
    scope: UpdateScope,
    paths: PvPaths,
    catalog: &RuntimeCatalog,
    progress: DaemonDownloadProgress,
) -> Result<ManagedResourceUpdateReport> {
    let commands = catalog.commands(paths)?;
    let client = Arc::clone(&catalog.http_client);
    let adapters = match scope {
        UpdateScope::System => update_artifact_adapters(catalog)?,
        UpdateScope::Php => Vec::new(),
    };
    tokio::task::spawn_blocking(move || {
        let installed = commands.list(None)?;
        let installed_count = installed.len();
        if scope == UpdateScope::Php
            && !installed
                .iter()
                .any(|track| matches!(track.resource_name.as_str(), "php" | "frankenphp"))
        {
            return Ok(ManagedResourceUpdateReport {
                installed_count: 0,
                update: ManagedResourceUpdate::default(),
                failure: None,
            });
        }
        let snapshot =
            progress.manifest_snapshot(ManifestPolicy::LatestOnly, &commands, client.as_ref())?;
        let update_result = match scope {
            UpdateScope::System => {
                commands.update_all_installed(&adapters, snapshot, client.as_ref(), &progress)
            }
            UpdateScope::Php => commands.update_php_pairs(snapshot, client.as_ref(), &progress),
        };
        let (update, failure) = match update_result {
            Ok(update) => (update, None),
            Err(ManagedResourceCommandError::PartialUpdate { source, update }) => {
                (update, Some((*source).into()))
            }
            Err(error) => return Err(error.into()),
        };

        Ok(ManagedResourceUpdateReport {
            installed_count,
            update,
            failure,
        })
    })
    .await?
}

fn update_artifact_adapters(catalog: &RuntimeCatalog) -> Result<Vec<ResourceAdapter>> {
    catalog
        .adapters
        .keys()
        .copied()
        .chain(["caddy"])
        .map(|name| Ok(ResourceAdapter::for_target(name, catalog.target_platform)?))
        .collect()
}

pub(crate) async fn reconcile_system_resources(
    paths: &PvPaths,
    catalog: &RuntimeCatalog,
    demanded_tracks: &BTreeSet<ResourceTrack>,
    progress: DaemonDownloadProgress,
) -> Result<()> {
    let mut database = Database::open(paths)?;
    database.request_managed_resource_install("caddy", "2")?;

    let demand = track_keys(demanded_tracks);
    stop_undemanded_catalog_runtimes(paths, &mut database, catalog, &demand).await?;

    let plan = InstallScope::System.plan(&database, catalog, demand)?;
    plan.apply(paths, catalog, progress).await?;
    Ok(())
}

/// Whether [`reconcile_system_resources`] would have something to install.
pub(crate) fn system_installs_are_missing(
    paths: &PvPaths,
    catalog: &RuntimeCatalog,
    demanded_tracks: &BTreeSet<ResourceTrack>,
) -> Result<bool> {
    let database = Database::open(paths)?;
    let plan = InstallScope::System.plan(&database, catalog, track_keys(demanded_tracks))?;
    Ok(!plan.installs.is_empty())
}

pub(crate) fn verify_system_resource_installations(
    paths: &PvPaths,
    database: &Database,
    catalog: &RuntimeCatalog,
    demanded_tracks: &BTreeSet<ResourceTrack>,
    progress: &DaemonDownloadProgress,
) -> Result<()> {
    let mut demand = track_keys(demanded_tracks);
    demand.insert(("caddy", "2"));
    let plan = InstallScope::System.plan(database, catalog, demand)?;
    let mut failures = Vec::new();
    for install in plan.installs {
        let label = install.label();
        let cause = progress.install_failure(&label);
        let cause = cause.as_deref().unwrap_or("installation is still pending");
        failures.push(format!("{label}: {cause}"));
    }
    for (label, error) in plan.failures {
        failures.push(format!("{label}: {error}"));
    }
    if !failures.is_empty() {
        return Err(DaemonError::ManagedResourceDefaultInstallFailures { failures });
    }

    let commands = catalog.commands(paths.clone())?;
    for installed in ManagedResourceTrack::load(database, None)? {
        commands.validate_installed_track(&installed)?;
    }
    Ok(())
}

/// Whether a worktree takes the object back once PV links it, however long its prepare hook runs.
/// Only `pv cleanup:run` still deletes the object then.
fn worktree_may_return(
    cleanup: &PendingCleanupRecord,
    returning: &BTreeSet<(Option<String>, String)>,
) -> bool {
    !cleanup.requested()
        && cleanup
            .worktree
            .as_ref()
            .is_some_and(|(worktree_id, source_slug)| {
                [Some(worktree_id.clone()), None]
                    .into_iter()
                    .any(|id| returning.contains(&(id, source_slug.clone())))
            })
}

/// The due cleanups, if the running daemon still has to try one of them. One that failed waits for a
/// later system reconciliation, so an object PV can't delete doesn't make it reconcile again and
/// again. It's still in the list, because its failure can have kept a job from reaching the others.
pub(crate) fn cleanups_to_request(database: &Database) -> Result<Vec<PendingCleanupRecord>> {
    let delay = database.cleanup_delay()?;
    let now = clock::system_time().into();
    let mut cleanups = database.pending_cleanups()?;
    cleanups.retain(|cleanup| cleanup.is_due(delay, now));
    // This reads every linked repository, so only do it for a cleanup PV may still try.
    if cleanups
        .iter()
        .any(|cleanup| cleanup.last_error.is_none() && cleanup.worktree.is_some())
    {
        let returning = returning_worktrees(database)?;
        cleanups.retain(|cleanup| !worktree_may_return(cleanup, &returning));
    }
    if cleanups.iter().all(|cleanup| cleanup.last_error.is_some()) {
        cleanups.clear();
    }
    Ok(cleanups)
}

/// Deletes the allocation objects in `pending_cleanups` whose period has passed, at most
/// [`CLEANUPS_PER_JOB`] of them. Runs after the Gateway has reloaded without their Projects' routes.
/// An installed track that isn't running is started for this and stopped again if no Project uses
/// it. A failure stays on its row, and a later system reconciliation tries again.
pub(crate) async fn clean_up_removed_allocations(
    paths: &PvPaths,
    catalog: &RuntimeCatalog,
) -> Result<()> {
    let mut database = Database::open(paths)?;
    database.forget_reclaimed_cleanups()?;
    let delay = database.cleanup_delay()?;
    let now = clock::system_time().into();
    let tracks = database.managed_resource_tracks()?;
    let returning = returning_worktrees(&database)?;
    let mut due = Vec::new();
    for cleanup in database.pending_cleanups()? {
        let (resource, track) = (&cleanup.resource_name, &cleanup.track);
        // Uninstalling a track with --prune deletes its data directory, and every object with it.
        // A directory PV can't inspect may still hold them.
        let data_dir = paths.resource_data_dir(resource, track);
        if matches!(state::fs::path_entry_exists(&data_dir), Ok(false)) {
            database.complete_cleanup(&cleanup)?;
            continue;
        }
        if !cleanup.is_due(delay, now) || worktree_may_return(&cleanup, &returning) {
            continue;
        }
        if ManagedResourceTrackRecord::find(&tracks, resource, track)
            .is_some_and(ManagedResourceTrackRecord::has_desired_artifact)
        {
            if !cleanup.failed_recently(now) {
                due.push(cleanup);
            }
            continue;
        }
        let error = DaemonError::CleanupTrackNotInstalled {
            resource: resource.clone(),
            track: track.clone(),
        };
        // Installing the track fixes this one, so it must not wait after that.
        database.record_cleanup_failure(&cleanup, &error.to_string(), None)?;
    }
    if due.is_empty() {
        return Ok(());
    }

    due.truncate(CLEANUPS_PER_JOB);
    let mut cleanups_by_track = BTreeMap::<ResourceTrack, Vec<PendingCleanupRecord>>::new();
    for cleanup in due {
        cleanups_by_track
            .entry(ResourceTrack::new(
                cleanup.resource_name.clone(),
                cleanup.track.clone(),
            ))
            .or_default()
            .push(cleanup);
    }
    for (resource, cleanups) in cleanups_by_track {
        if let Err(error) =
            clean_up_track(paths, &mut database, catalog, &resource, &cleanups).await
        {
            let tried_at = Some(clock::system_time().into());
            for cleanup in &cleanups {
                database.record_cleanup_failure(cleanup, &error.to_string(), tried_at)?;
            }
        }
    }

    stop_undemanded_catalog_runtimes(paths, &mut database, catalog, &BTreeSet::new()).await
}

async fn clean_up_track(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &RuntimeCatalog,
    resource: &ResourceTrack,
    cleanups: &[PendingCleanupRecord],
) -> Result<()> {
    let Some(adapter) = catalog.adapter(&resource.resource_name) else {
        return Err(resources::ResourcesError::UnsupportedResourceAllocation {
            resource: resource.resource_name.clone(),
        }
        .into());
    };

    let context = reconcile_resource_track(paths, database, catalog, resource)
        .await?
        .expect("only resources without a runtime adapter skip preparation");

    for cleanup in cleanups {
        // Starting the track and earlier deletions take time, so check again.
        let Some(cleanup) = database.begin_cleanup(cleanup, clock::system_time().into())? else {
            continue;
        };
        // Read for each cleanup: the previous one may have just given up its name.
        let other_names = database.other_recorded_names(&cleanup)?;
        match adapter
            .delete_allocation(&context, &cleanup.generated_name, &other_names)
            .await
        {
            Ok(()) => {
                crate::structured_log::allocation_deleted(
                    paths,
                    &cleanup.resource_name,
                    &cleanup.track,
                    &cleanup.generated_name,
                );
                database.complete_cleanup(&cleanup)?;
            }
            Err(error) => {
                let tried_at = Some(clock::system_time().into());
                database.record_cleanup_failure(&cleanup, &error.to_string(), tried_at)?;
                // One client can block every drop on its server, and other jobs wait for each. The
                // next health scan requests a job for the objects PV hasn't tried yet.
                break;
            }
        }
    }

    Ok(())
}

pub(crate) async fn stop_undemanded_system_resource_runtimes(
    paths: &PvPaths,
    catalog: &RuntimeCatalog,
) -> Result<()> {
    // Post-apply usage supersedes conservative discovery demand while Projects with invalid config
    // retain their last-valid usage protection.
    let mut database = Database::open(paths)?;

    stop_undemanded_catalog_runtimes(paths, &mut database, catalog, &BTreeSet::new()).await
}

enum PlannedInstall {
    PhpPair(String),
    Artifact(ResourceAdapter, String),
}

impl PlannedInstall {
    fn label(&self) -> String {
        match self {
            Self::PhpPair(track) => format!("php/frankenphp {track}"),
            Self::Artifact(adapter, track) => format!("{} {track}", adapter.resource_name()),
        }
    }

    fn resolve<'a>(
        &'a self,
        commands: &ManagedResourceCommands,
        manifest: &'a resources::ArtifactManifest,
    ) -> Result<ResolvedInstall<'a>> {
        Ok(match self {
            Self::PhpPair(track) => {
                commands.resolve_install_php_pair(&TrackName::new(track)?, manifest)?
            }
            Self::Artifact(adapter, track) => {
                commands.resolve_install_artifact(adapter, &TrackName::new(track)?, manifest)?
            }
        })
    }
}

struct InstallPlan {
    installs: Vec<PlannedInstall>,
    failures: Vec<(String, DaemonError)>,
}

/// Installs the missing artifacts of the named Managed Resource tracks, and reports whether any
/// install ran. Unlike the system pass this records no defaults and stops no runtimes.
/// Tracks with no runtime adapter have no artifact to install and are skipped.
pub(crate) async fn install_missing_resource_tracks<'a>(
    paths: &PvPaths,
    catalog: &RuntimeCatalog,
    tracks: impl IntoIterator<Item = &'a ResourceTrack>,
    progress: DaemonDownloadProgress,
) -> Result<bool> {
    let tracks = track_keys(
        tracks
            .into_iter()
            .filter(|track| catalog.has_adapter(&track.resource_name)),
    );
    if tracks.is_empty() {
        return Ok(false);
    }

    let plan = InstallScope::Requested.plan(&Database::open(paths)?, catalog, tracks)?;
    plan.apply(paths, catalog, progress).await
}

fn track_keys<'a>(
    tracks: impl IntoIterator<Item = &'a ResourceTrack>,
) -> BTreeSet<(&'a str, &'a str)> {
    tracks.into_iter().map(ResourceTrack::key).collect()
}

enum InstallScope {
    System,
    Requested,
}

impl InstallScope {
    fn plan(
        self,
        database: &Database,
        catalog: &RuntimeCatalog,
        demand: BTreeSet<(&str, &str)>,
    ) -> Result<InstallPlan> {
        let records = database.managed_resource_tracks()?;
        let mut required = demand;
        // Removing either half blocks the pair. Report the first removal in database order.
        let family = |name| if name == "frankenphp" { "php" } else { name };
        let mut removed = BTreeMap::new();
        for record in &records {
            let key @ (name, track) = record.key();
            if record.has_desired_artifact() {
                required.remove(&key);
            } else if record.desired_state == ManagedResourceDesiredState::Removed {
                removed.entry((family(name), track)).or_insert(name);
            } else if matches!(self, Self::System) {
                required.insert(key);
            }
        }
        let mut installs = Vec::new();
        let mut php_pair_tracks = BTreeSet::new();
        let mut composer = None;
        let mut runtimes = Vec::new();
        let mut failures = Vec::new();

        for (resource_name, track) in required {
            if let Some(&removed) = removed.get(&(family(resource_name), track)) {
                let label = format!("{removed} {track}");
                if !failures.iter().any(|(existing, _)| existing == &label) {
                    failures.push((
                        label,
                        DaemonError::ManagedResourceTrackRemoved {
                            resource: removed.to_owned(),
                            track: track.to_owned(),
                        },
                    ));
                }
                continue;
            }
            let runtime = |adapter| PlannedInstall::Artifact(adapter, track.to_owned());
            match resource_name {
                "caddy" => installs.push(runtime(resources::caddy_adapter()?)),
                "php" | "frankenphp" => {
                    php_pair_tracks.insert(track.to_owned());
                }
                "composer" if track == resources::COMPOSER_TRACK => {
                    composer = Some(runtime(resources::composer_adapter()?));
                }
                "composer" => failures.push((
                    format!("composer {track}"),
                    DaemonError::unexpected(format!(
                        "Composer setup default expected track `2`, got `{track}`"
                    )),
                )),
                _ => match catalog.artifact_adapter(resource_name) {
                    Ok(adapter) => runtimes.push(runtime(adapter)),
                    Err(error) => failures.push((format!("{resource_name} {track}"), error)),
                },
            }
        }

        // Setup commits Caddy, then PHP pairs in track order, then Composer and the runtimes.
        installs.extend(php_pair_tracks.into_iter().map(PlannedInstall::PhpPair));
        installs.extend(composer);
        installs.extend(runtimes);
        Ok(InstallPlan { installs, failures })
    }
}

impl InstallPlan {
    async fn apply(
        self,
        paths: &PvPaths,
        catalog: &RuntimeCatalog,
        progress: DaemonDownloadProgress,
    ) -> Result<bool> {
        if self.installs.is_empty() && self.failures.is_empty() {
            return Ok(false);
        }
        let commands = catalog.commands(paths.clone())?;
        let client = catalog.http_client.clone();
        tokio::task::spawn_blocking(move || {
            self.apply_blocking(commands, client.as_ref(), progress)
        })
        .await??;
        Ok(true)
    }

    fn apply_blocking(
        mut self,
        commands: ManagedResourceCommands,
        client: &(dyn resources::ResourceHttpClient + Sync),
        progress: DaemonDownloadProgress,
    ) -> Result<()> {
        if self.installs.is_empty() {
            return self.finish();
        }
        for install in &self.installs {
            progress.set_install_failure(install.label(), None);
        }
        let manifest_snapshot =
            match progress.manifest_snapshot(ManifestPolicy::AllowCached, &commands, client) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    for install in &self.installs {
                        progress.set_install_failure(install.label(), Some(error.to_string()));
                    }
                    self.failures.push(("artifact manifest".to_owned(), error));
                    return self.finish();
                }
            };
        // Keep resolution failures in their slots. A later track may fail before
        // an earlier one finishes downloading, but reports follow the plan.
        let resolved = self
            .installs
            .iter()
            .map(|install| {
                let label = install.label();
                let result = install
                    .resolve(&commands, manifest_snapshot)
                    .inspect_err(|error| {
                        progress.set_install_failure(label.clone(), Some(error.to_string()));
                    });
                (label, result)
            })
            .collect::<Vec<_>>();
        let batch = commands.prefetch_installs(
            resolved
                .iter()
                .filter_map(|(_, result)| result.as_ref().ok()),
            client,
            &progress,
        );
        for (label, result) in resolved {
            let install = match result {
                Ok(install) => install,
                Err(error) => {
                    self.failures.push((label, error));
                    continue;
                }
            };
            if let Err(errors) = batch.install(install, &progress) {
                let mut causes = Vec::new();
                for failure in errors {
                    let error = DaemonError::from(*failure.error);
                    causes.push(if failure.label == label {
                        error.to_string()
                    } else {
                        format!("{}: {error}", failure.label)
                    });
                    self.failures.push((failure.label, error));
                }
                progress.set_install_failure(label, Some(causes.join("; ")));
            }
        }
        self.finish()
    }

    fn finish(mut self) -> Result<()> {
        match self.failures.len() {
            0 => Ok(()),
            1 => Err(self.failures.remove(0).1),
            _ => Err(DaemonError::ManagedResourceDefaultInstallFailures {
                failures: self
                    .failures
                    .into_iter()
                    .map(|(label, error)| format!("{label}: {error}"))
                    .collect(),
            }),
        }
    }
}

// Allocation work in this job must use the artifact, ports and credentials that just
// passed readiness. Only a resource without a runtime adapter can skip preparation.
async fn reconcile_resource_track(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &RuntimeCatalog,
    resource: &ResourceTrack,
) -> Result<Option<ManagedResourceRuntimeContext>> {
    let Some(readiness) = prepare_resource_track(paths, database, catalog, resource, Vec::new())
        .await
        .map_err(|error| record_resource_runtime_failure(database, resource, error))?
    else {
        return Ok(None);
    };
    finish_resource_track(paths, database, catalog, readiness.await)
        .await
        .map(Some)
        .map_err(|error| record_resource_runtime_failure(database, resource, error))
}

pub(crate) async fn reconcile_project_resources(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &RuntimeCatalog,
    project: &ProjectRecord,
    plan: &[PlannedResource],
    demand: &BTreeSet<ResourceTrack>,
) -> Result<()> {
    let required = track_keys(demand.iter().chain(plan.iter().map(|(track, _)| track)));
    stop_undemanded_catalog_runtimes(paths, database, catalog, &required).await?;

    let mut pending = FuturesUnordered::new();
    let mut ready = VecDeque::new();
    let mut failures = Vec::new();
    for entry @ (resource, _) in plan {
        if pending.len() == RUNTIME_READINESS_CONCURRENCY_LIMIT
            && let Some(runtime) = pending.next().await
        {
            ready.push_back(runtime);
        }
        let allocations = match planned_allocations(database, project, entry) {
            Ok(allocations) => allocations,
            Err(error) => {
                failures.push((resource.clone(), error));
                continue;
            }
        };
        let preparation = prepare_resource_track(paths, database, catalog, resource, allocations);
        let result = poll_readiness_during(&mut pending, &mut ready, preparation).await;
        match result {
            Ok(Some(readiness)) => pending.push(readiness),
            Ok(None) => {}
            Err(error) => {
                let error = record_resource_runtime_failure(database, resource, error);
                failures.push((resource.clone(), error));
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
        let resource = ResourceTrack::new(&runtime.context.resource_name, &runtime.context.track);
        let finalization = finish_resource_track(paths, database, catalog, runtime);
        let result = poll_readiness_during(&mut pending, &mut ready, finalization).await;
        if let Err(error) = result {
            let error = record_resource_runtime_failure(database, &resource, error);
            failures.push((resource, error));
        }
    }

    match failures.len() {
        0 => Ok(()),
        1 => Err(failures.remove(0).1),
        _ => {
            failures.sort_by(|left, right| left.0.cmp(&right.0));
            Err(DaemonError::ManagedResourceProjectFailures { failures })
        }
    }
}

// Keep other runtimes' probes moving while preparation or finalization holds the database.
async fn poll_readiness_during<T>(
    pending: &mut FuturesUnordered<impl Future<Output = CompletedResourceRuntime>>,
    ready: &mut VecDeque<CompletedResourceRuntime>,
    work: impl Future<Output = T>,
) -> T {
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            Some(runtime) = pending.next(), if !pending.is_empty() => ready.push_back(runtime),
        }
    }
}

struct CompletedResourceRuntime {
    context: ManagedResourceRuntimeContext,
    allocations: Vec<ResourceAllocationRecord>,
    readiness: Result<()>,
}

async fn prepare_resource_track<'a>(
    paths: &'a PvPaths,
    database: &mut Database,
    catalog: &'a RuntimeCatalog,
    resource: &ResourceTrack,
    allocations: Vec<ResourceAllocationRecord>,
) -> Result<Option<impl Future<Output = CompletedResourceRuntime> + use<'a>>> {
    let ResourceTrack {
        resource_name,
        track,
    } = resource;
    let records = database.managed_resource_tracks()?;
    let Some(adapter) = catalog.adapter(resource_name) else {
        if ManagedResourceTrackRecord::find(&records, resource_name, track)
            .is_some_and(|record| !record.env.is_empty())
        {
            return Ok(None);
        }

        return Err(DaemonError::UnsupportedManagedResourceRuntime {
            resource: resource_name.clone(),
        });
    };
    // The Resources phase installs every artifact, so a missing one here is a failure.
    let record = artifact_track(&records, resource_name, track)?;
    let mut attempt = 0;

    loop {
        attempt += 1;
        let Some(mut context) =
            record.and_then(|record| ManagedResourceRuntimeContext::from_track(paths, record))
        else {
            return Err(DaemonError::ManagedResourceArtifactMissing {
                resource: resource_name.clone(),
                track: track.clone(),
            });
        };
        context.ports = assign_named_ports(database, adapter, resource_name, track)?;
        if ports_occupied_without_recorded_runtime(paths, resource, &context.ports).await?
            && attempt < RESOURCE_START_ATTEMPTS
        {
            cleanup_resource_runtime(paths, database, resource_name, track)?;
            continue;
        }
        context.prepare_admin()?;
        context.env = adapter.resource_env(&context)?;
        database.record_managed_resource_track_env_context(resource_name, track, &context.env)?;
        let spec = adapter.build_process_spec(paths, &context)?;
        let readiness = adapter.readiness(&context)?;
        let prepare = {
            let context = context.clone();
            async move { catalog.prepare_runtime(paths, adapter, &context).await }
        };
        match start_or_adopt_runtime(paths, spec, readiness, prepare).await {
            Ok(readiness) => {
                return Ok(Some(async move {
                    CompletedResourceRuntime {
                        context,
                        allocations,
                        readiness: readiness.await,
                    }
                }));
            }
            Err(DaemonError::NonPvManagedResourceRuntimeListener { .. })
                if attempt < RESOURCE_START_ATTEMPTS =>
            {
                cleanup_resource_runtime(paths, database, resource_name, track)?;
            }
            Err(error) => return Err(runtime_start_error(paths, resource_name, track, error)),
        }
    }
}

async fn finish_resource_track(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &RuntimeCatalog,
    completed: CompletedResourceRuntime,
) -> Result<ManagedResourceRuntimeContext> {
    let CompletedResourceRuntime {
        context,
        allocations,
        readiness,
    } = completed;
    readiness.map_err(|error| {
        runtime_start_error(paths, &context.resource_name, &context.track, error)
    })?;
    let adapter = catalog.require_adapter(&context.resource_name)?;
    apply_allocations(paths, database, adapter, &context, &allocations).await?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource(&context.resource_name, &context.track),
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;
    Ok(context)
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
    resource: &ResourceTrack,
    reconciliation: DaemonError,
) -> DaemonError {
    let message = reconciliation.to_string();
    match database.record_runtime_observed_snapshot(
        runtime_subject(resource),
        RuntimeObservedStatus::Failed,
        Some(&message),
    ) {
        Ok(()) => reconciliation,
        Err(recording) => DaemonError::ManagedResourceRuntimeFailureRecordingFailed {
            resource_name: resource.resource_name.clone(),
            track: resource.track.clone(),
            reconciliation: Box::new(reconciliation),
            recording: Box::new(recording.into()),
        },
    }
}

fn runtime_subject(resource: &ResourceTrack) -> RuntimeSubject {
    RuntimeSubject::resource(resource.resource_name.clone(), resource.track.clone())
}

/// A missing release can be installed. Explicit removal must survive project demand.
pub(crate) fn artifact_track<'a>(
    records: &'a [ManagedResourceTrackRecord],
    resource_name: &str,
    track: &str,
) -> Result<Option<&'a ManagedResourceTrackRecord>> {
    let record = ManagedResourceTrackRecord::find(records, resource_name, track);
    if record.is_some_and(|record| record.desired_state == ManagedResourceDesiredState::Removed) {
        return Err(DaemonError::ManagedResourceTrackRemoved {
            resource: resource_name.to_owned(),
            track: track.to_owned(),
        });
    }
    Ok(record.filter(|record| record.current_artifact_path.is_some()))
}

fn assign_named_ports(
    database: &mut Database,
    adapter: &dyn ManagedResourceRuntimeAdapter,
    resource_name: &str,
    track: &str,
) -> Result<BTreeMap<String, u16>> {
    let assignments = adapter
        .port_specs()
        .iter()
        .map(|&(name, preferred_port)| {
            if name == RESERVED_RESOURCE_PORT_NAME {
                return Err(DaemonError::ManagedResourcePortNameReserved {
                    resource: resource_name.to_string(),
                    track: track.to_string(),
                    port: name.to_string(),
                });
            }

            let assignment = database.assign_port(
                PortRequest::resource(resource_name, track, name, preferred_port)
                    .with_fallback(RUNTIME_PORTS),
                loopback_tcp_port_available,
            )?;

            Ok((name.to_string(), assignment.port))
        })
        .collect::<Result<_>>();
    if assignments.is_err() {
        release_resource_track_ports(database, resource_name, track)?;
    }
    assignments
}

async fn ports_occupied_without_recorded_runtime(
    paths: &PvPaths,
    resource: &ResourceTrack,
    ports: &BTreeMap<String, u16>,
) -> Result<bool> {
    if ports
        .values()
        .all(|port| loopback_tcp_port_available(*port))
    {
        return Ok(false);
    }
    let metadata_path = paths.resource_runtime_metadata(&resource.resource_name, &resource.track);
    if supervisor::subject_runtime_is_live(paths, &metadata_path)? {
        return Ok(false);
    }
    // The listener may belong to a runtime whose monitor died. Recover it before treating the
    // port as foreign and discarding PV's records.
    supervisor::stop_subject(paths, &metadata_path).await?;

    Ok(ports
        .values()
        .any(|port| !loopback_tcp_port_available(*port)))
}

// Check ownership and port conflicts before returning so the caller can retry port
// assignment. Initialization, launch and readiness then share one bounded slot.
async fn start_or_adopt_runtime<'a>(
    paths: &'a PvPaths,
    spec: ProcessSpec,
    readiness: ReadinessCheck,
    prepare: impl Future<Output = Result<()>> + 'a,
) -> Result<impl Future<Output = Result<()>> + 'a> {
    let adopted = supervisor::verify_ownership(paths, &spec)?.is_some();
    if !adopted {
        // Whatever monitor the subject still has, including one a cancelled start left with no record.
        if supervisor::stop_subject(paths, &spec.metadata_path).await? {
            state::fs::remove_file_if_exists(&spec.metadata_path)?;
        } else if !matches!(&readiness, ReadinessCheck::Admin(_))
            // A listener PV hasn't started or adopted must never receive an admin probe.
            && readiness.probe_once().await.is_ok()
        {
            return Err(DaemonError::NonPvManagedResourceRuntimeListener { name: spec.name });
        }
    }

    // Keep the launch and readiness state off the foreground job's stack.
    Ok(Box::pin(async move {
        if adopted {
            return readiness.wait(&RESOURCE_READINESS_TIMEOUT).await;
        }
        prepare.await?;
        let process = supervisor::start(paths, &spec).await?;
        let error = match wait_for_started_runtime_readiness(
            &process,
            &spec.name,
            readiness.wait(&RESOURCE_STARTUP_TIMEOUT),
            RESOURCE_PROCESS_EXIT_POLL_INTERVAL,
        )
        .await
        {
            Err(error) => error,
            Ok(()) => {
                clock::poll(RESOURCE_PROCESS_EXIT_POLL_INTERVAL).await;
                if !process.has_exited()? {
                    return Ok(());
                }
                runtime_exited_before_readiness_error(&spec.name)
            }
        };
        // Release the monitor even when the process has already exited.
        process.stop(RESOURCE_STOP_GRACE_PERIOD).await?;
        state::fs::remove_file_if_exists(&spec.metadata_path)?;
        state::fs::remove_file_if_exists(&spec.config_path)?;
        Err(error)
    }))
}

async fn stop_undemanded_catalog_runtimes(
    paths: &PvPaths,
    database: &mut Database,
    catalog: &RuntimeCatalog,
    demanded: &BTreeSet<(&str, &str)>,
) -> Result<()> {
    for track in database.managed_resource_tracks()? {
        if !catalog.has_adapter(&track.resource_name) {
            continue;
        }
        if track.usage_count > 0 || demanded.contains(&track.key()) {
            continue;
        }

        if track.resource_name == "postgres" && track.has_desired_artifact() {
            resources::ensure_postgres_user_config(paths, &track.track)?;
        }
        stop_resource_runtime(paths, database, &track, UNDEMANDED_RUNTIME).await?;
    }

    Ok(())
}

async fn stop_resource_runtime(
    paths: &PvPaths,
    database: &mut Database,
    track: &ManagedResourceTrackRecord,
    reason: &str,
) -> Result<()> {
    supervisor::stop_subject(
        paths,
        &paths.resource_runtime_metadata(&track.resource_name, &track.track),
    )
    .await?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource(track.resource_name.clone(), track.track.clone()),
        RuntimeObservedStatus::Stopped,
        Some(reason),
    )?;
    cleanup_resource_runtime(paths, database, &track.resource_name, &track.track)
}

fn cleanup_resource_runtime(
    paths: &PvPaths,
    database: &mut Database,
    resource_name: &str,
    track: &str,
) -> Result<()> {
    state::fs::remove_file_if_exists(&paths.resource_runtime_metadata(resource_name, track))?;
    state::fs::remove_file_if_exists(&paths.resource_runtime_config(resource_name, track))?;
    if resource_name == "mysql" {
        remove_mysql_run_files(paths, track)?;
    }
    release_resource_track_ports(database, resource_name, track)
}

/// Removes what a stopped MySQL track leaves beside its record. The server removes its own socket
/// and lock only when it shuts down cleanly.
pub(crate) fn remove_mysql_run_files(paths: &PvPaths, track: &str) -> Result<()> {
    for path in mysql::run_files(paths, track) {
        state::fs::remove_file_if_exists(&path)?;
    }
    Ok(())
}

fn release_resource_track_ports(
    database: &mut Database,
    resource_name: &str,
    track: &str,
) -> Result<()> {
    for assignment in database.assigned_ports()? {
        if assignment
            .resource_port_name(resource_name, track)
            .is_some()
        {
            database.release_port(assignment.owner)?;
        }
    }
    Ok(())
}
