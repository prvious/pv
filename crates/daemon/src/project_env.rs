use std::collections::{BTreeMap, BTreeSet};

use camino::Utf8Path;
use config::{
    AllocationEnvContext, ProjectConfig, ProjectConfigFile, ProjectEnvContext, RenderedProjectEnv,
    ResourceEnvContext,
};
use resources::{
    ArtifactManifest, ArtifactManifestCache, ConcreteTrackName, PhpExtensionResolution,
    ResourceName, TrackSelector, ensure_php_runtime_overlay, generated_allocation_name,
    read_php_extension_metadata, resolve_persisted_php_extension_modules,
    resolve_php_extension_catalogs,
};
use state::{
    Database, LinkProjectInput, ManagedResourceDesiredState, ManagedResourceTrackRecord,
    ProjectEnvObservedStatus, ProjectEnvObservedWarningInput, ProjectManagedResourceRecord,
    ProjectMode, ProjectPhpRuntimeInput, ProjectReconciliationStateInput, ProjectRecord, PvPaths,
    ResourceAllocationInput, ResourceAllocationRecord, ResourceAllocationStatus, ResourceTrack,
    StateError,
};

use crate::DaemonError;

use crate::hooks::DaemonHooks;
use crate::managed_resources::RuntimeCatalog;
use crate::structured_log;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProjectEnvReconciliationSummary {
    pub(crate) message: &'static str,
    /// Requests for optional PHP extensions also trigger the system-wide repair pass.
    pub(crate) requested_php_extensions: bool,
    /// Only the Record Requirements pass returns tracks for the Resources phase to install.
    pub(crate) recorded_tracks: BTreeSet<ResourceTrack>,
}

struct ProjectEnvRender {
    message: &'static str,
    warnings: Vec<ProjectEnvObservedWarningInput>,
    summary: &'static str,
}

impl ProjectEnvRender {
    fn status(&self) -> ProjectEnvObservedStatus {
        if self.warnings.is_empty() {
            ProjectEnvObservedStatus::Rendered
        } else {
            ProjectEnvObservedStatus::Warning
        }
    }
}

/// Which half of a Project Apply to run.
///
/// An apply runs [`ProjectApplyStage::RecordRequirements`], then the Resources phase, then
/// [`ProjectApplyStage::CompleteStagedApply`]. Neither stage installs, so artifact work can only
/// ever be timed and attributed to Resources even when the Project config gains a resource after
/// requirements were recorded.
#[derive(Clone, Copy)]
pub(crate) enum ProjectApplyStage<'a> {
    /// Validate the config and record what the Project needs. This may read cached manifest
    /// metadata to resolve a default or `latest` track, but downloads and installs nothing.
    RecordRequirements,
    /// Reconcile the Project's resources and render its environment, requiring every artifact
    /// to be installed already. A missing artifact fails with
    /// [`DaemonError::ManagedResourceArtifactMissing`] before any manifest read or install.
    CompleteStagedApply(Option<&'a DaemonHooks>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProjectResourcePlan {
    pub(crate) resources: Vec<ResourceTrack>,
    pub(crate) allocations: BTreeMap<String, Vec<ResourceAllocationInput>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProjectDemand {
    pub(crate) resource_tracks: BTreeSet<ResourceTrack>,
    resource_selections: BTreeMap<String, ProjectResourceTrackDemand>,
    pub(crate) php_track: Option<ProjectPhpTrackDemand>,
    /// A failed discovery keeps the last applied tracks alive, but cannot promise the
    /// Resources phase installed the PHP pair the current config will select.
    pub(crate) used_persisted_state: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProjectResourceTrackDemand {
    version_selector: Option<String>,
    track: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProjectPhpTrackDemand {
    php_configured: bool,
    selector: String,
    track: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedPhpRuntime {
    pub(crate) selection: ProjectPhpRuntimeInput,
    pub(crate) runtime_key: String,
    pub(crate) missing_from_serving_build: BTreeSet<String>,
}

pub(crate) async fn reconcile_project_env_with_runtime_catalog(
    paths: &PvPaths,
    project_id: &str,
    catalog: &RuntimeCatalog,
    discovered_demand: Option<&ProjectDemand>,
    demanded_tracks: &BTreeSet<ResourceTrack>,
    stage: ProjectApplyStage<'_>,
) -> Result<ProjectEnvReconciliationSummary, DaemonError> {
    let mut database = Database::open(paths)?;
    let result: Result<ProjectEnvReconciliationSummary, DaemonError> = async {
        let project = database.require_project(project_id)?;
        reconcile_loaded_project(
            paths,
            &mut database,
            &project,
            catalog,
            discovered_demand,
            demanded_tracks,
            stage,
        )
        .await
    }
    .await;
    match result {
        Ok(outcome) => Ok(outcome),
        // No project row exists, so there is no env to attribute a failure to;
        // propagate bare as reviewed instead of recording against nothing.
        Err(reconciliation @ DaemonError::State(StateError::ProjectNotFound { .. })) => {
            Err(reconciliation)
        }
        Err(reconciliation) => {
            let message = reconciliation.to_string();
            if let Err(recording) = record_project_env_failure(&mut database, project_id, &message)
            {
                return Err(DaemonError::ProjectEnvFailureRecordingFailed {
                    project_id: project_id.to_owned(),
                    reconciliation: Box::new(reconciliation),
                    recording: Box::new(recording),
                });
            }

            Err(reconciliation)
        }
    }
}

pub(crate) fn validate_project_config_for_gateway(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    config_file: &ProjectConfigFile,
) -> Result<(), DaemonError> {
    let _plan = validate_project_config_and_plan(paths, database, project, config_file, None)?;

    Ok(())
}

pub(crate) fn discover_project_demand(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
) -> Result<ProjectDemand, DaemonError> {
    // On a config error, preserve last-applied demand until Project Apply can report it.
    current_project_demand(paths, database, project)
        .or_else(|_| persisted_project_demand(database, project))
}

fn current_project_demand(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
) -> Result<ProjectDemand, DaemonError> {
    let file = ProjectConfigFile::read_from_root(&project.path)?;
    let candidate = project_with_config_mode(project, &file.config);
    let (plan, php_track) = plan_project(paths, database, &candidate, &file, None)?;
    let resource_tracks =
        recorded_demand_tracks(&plan, php_track.as_ref().map(|php| php.track.as_str()));
    let resource_selections = plan
        .resources
        .into_iter()
        .map(|resource| {
            let version_selector = file
                .config
                .resources
                .get(&resource.resource_name)
                .and_then(|config| config.track.clone());
            (
                resource.resource_name,
                ProjectResourceTrackDemand {
                    version_selector,
                    track: resource.track,
                },
            )
        })
        .collect();
    Ok(ProjectDemand {
        resource_tracks,
        resource_selections,
        php_track,
        used_persisted_state: false,
    })
}

fn plan_project(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    file: &ProjectConfigFile,
    discovery: Option<&ProjectDemand>,
) -> Result<(ProjectResourcePlan, Option<ProjectPhpTrackDemand>), DaemonError> {
    let plan = validate_project_config_and_plan(paths, database, project, file, discovery)?;
    let php = maybe_resolve_project_php_track(
        paths,
        database,
        project,
        &file.config,
        discovery.and_then(|demand| demand.php_track.as_ref()),
    )?;
    Ok((plan, php))
}

fn persisted_project_demand(
    database: &Database,
    project: &ProjectRecord,
) -> Result<ProjectDemand, DaemonError> {
    let mut resource_tracks = database
        .project_managed_resources(&project.id)?
        .into_iter()
        .map(|resource| ResourceTrack::new(resource.resource_name, resource.track))
        .collect::<BTreeSet<_>>();
    if let Some(track) = &project.php_runtime.track {
        resource_tracks.insert(ResourceTrack::new("php", track.clone()));
        resource_tracks.insert(ResourceTrack::new("frankenphp", track.clone()));
    }

    Ok(ProjectDemand {
        resource_tracks,
        resource_selections: BTreeMap::new(),
        php_track: None,
        used_persisted_state: true,
    })
}

async fn reconcile_loaded_project(
    paths: &PvPaths,
    database: &mut Database,
    project: &ProjectRecord,
    catalog: &RuntimeCatalog,
    discovered_demand: Option<&ProjectDemand>,
    demanded_tracks: &BTreeSet<ResourceTrack>,
    stage: ProjectApplyStage<'_>,
) -> Result<ProjectEnvReconciliationSummary, DaemonError> {
    let config_file = ProjectConfigFile::read_from_root(&project.path).inspect_err(|_| {
        maintain_existing_project_tls_after_config_error(paths, project, false);
    })?;
    let candidate_project = project_with_config_mode(project, &config_file.config);
    let serves_http = candidate_project.mode == ProjectMode::Served;
    let preflight = (|| {
        let (plan, php) = plan_project(
            paths,
            database,
            &candidate_project,
            &config_file,
            discovered_demand,
        )?;
        // Only successful system discovery includes the PHP pair in the Resources phase.
        if discovered_demand.is_some_and(|demand| !demand.used_persisted_state)
            && let Some(php) = &php
        {
            crate::managed_resources::ensure_installed_php_pair(database, &php.track).map_err(
                |source| DaemonError::ProjectResourceInstallation {
                    source: Box::new(source),
                },
            )?;
        }
        let runtime = php
            .map(|php| {
                resolve_project_php_runtime_for_track(database, &config_file.config, php.track)
            })
            .transpose()?;
        Ok::<_, DaemonError>((plan, runtime))
    })();
    let (plan, resolved_php_runtime) = preflight.inspect_err(|_| {
        maintain_existing_project_tls_after_config_error(
            paths,
            project,
            config_file.config.uses_tls_placeholders(),
        );
    })?;
    let tls_maintenance_result = if serves_http && config_file.config.uses_tls_placeholders() {
        ensure_project_tls_files(paths, &candidate_project)
    } else {
        Ok(())
    };
    let has_env_mappings = config_file.config.has_env_mappings();
    let requested_php_extensions = config_file
        .config
        .php
        .as_ref()
        .is_some_and(|php| !php.requested_extensions().is_empty());
    let pre_render_result = async {
        if let Some(runtime) = &resolved_php_runtime {
            record_project_php_runtime_resource_requirements(database, &runtime.selection.track)?;
        }
        // Record Requirements resolves what the Project needs and returns it; it does not replace
        // usage, because the Resources phase has not installed the artifacts yet.
        if matches!(stage, ProjectApplyStage::CompleteStagedApply(_)) {
            // Fail before replacing usage when an artifact the Resources phase should have
            // installed is missing, so the runtime this apply would replace stays demanded.
            ensure_planned_artifacts_installed(database, &plan, catalog).map_err(|error| {
                DaemonError::ProjectResourceInstallation {
                    source: Box::new(error),
                }
            })?;
            // The shims run standalone PHP, so their overlay names the standalone build's modules.
            if let Some(runtime) = &resolved_php_runtime
                && !runtime.selection.loaded_extensions.is_empty()
                && let Some(release) = installed_php_release(
                    &database.managed_resource_tracks()?,
                    "php",
                    &runtime.selection.track,
                )
            {
                let modules = resolve_persisted_php_extension_modules(
                    release,
                    &runtime.selection.loaded_extensions,
                )?;
                ensure_php_runtime_overlay(paths, &runtime.runtime_key, release, &modules)?;
            }
            apply_project_resource_plan(database, &candidate_project.id, &plan)?;

            crate::managed_resources::reconcile_project_resources(
                paths,
                database,
                &candidate_project,
                &plan,
                catalog,
                demanded_tracks,
            )
            .await?;
        }

        Ok::<_, DaemonError>(())
    }
    .await;
    if let Err(error) = pre_render_result {
        if let Err(tls_error) = tls_maintenance_result {
            structured_log::project_tls_maintenance_failed(
                paths,
                &candidate_project.id,
                &tls_error.to_string(),
            );
        }
        return Err(error);
    }
    tls_maintenance_result?;

    let ProjectApplyStage::CompleteStagedApply(hooks) = stage else {
        let php_track = resolved_php_runtime
            .as_ref()
            .map(|runtime| runtime.selection.track.as_str());
        return Ok(ProjectEnvReconciliationSummary {
            message: "project requirements recorded",
            requested_php_extensions,
            recorded_tracks: recorded_demand_tracks(&plan, php_track),
        });
    };
    let runtime_warnings = resolved_php_runtime
        .as_ref()
        .map(|runtime| {
            ignored_php_extension_warnings(
                &runtime.selection.ignored_extensions,
                &runtime.missing_from_serving_build,
            )
        })
        .unwrap_or_default();

    let context = has_env_mappings
        .then(|| {
            project_env_context_for_plan(
                paths,
                database,
                &candidate_project,
                &config_file.config,
                &plan,
            )
        })
        .transpose()?;
    let rendered = render_project_env(
        &candidate_project,
        &config_file,
        context.as_ref(),
        runtime_warnings,
    )?;
    let setup_job = finalize_project_reconciliation_state(
        paths,
        database,
        project,
        &config_file,
        resolved_php_runtime.map(|runtime| runtime.selection),
        &rendered,
    )?;
    if let Some(job_id) = setup_job
        && let Some(hooks) = hooks
    {
        hooks.queue_setup(&project.id, &job_id, &config_file.config.hooks)?;
    }

    Ok(ProjectEnvReconciliationSummary {
        message: rendered.summary,
        requested_php_extensions,
        recorded_tracks: BTreeSet::new(),
    })
}

/// The resource tracks a Record Requirements pass resolves from the current config:
/// declared backing resources plus the PHP pair when the Project configures PHP.
fn recorded_demand_tracks(
    plan: &ProjectResourcePlan,
    php_track: Option<&str>,
) -> BTreeSet<ResourceTrack> {
    let mut tracks = plan.resources.iter().cloned().collect::<BTreeSet<_>>();
    if let Some(track) = php_track {
        tracks.insert(ResourceTrack::new("php", track));
        tracks.insert(ResourceTrack::new("frankenphp", track));
    }

    tracks
}

fn maintain_existing_project_tls_after_config_error(
    paths: &PvPaths,
    project: &ProjectRecord,
    required_by_config: bool,
) {
    if project.mode == ProjectMode::Served
        && (required_by_config || matches!(project_tls_artifact_exists(paths, project), Ok(true)))
        && let Err(error) = ensure_project_tls_files(paths, project)
    {
        structured_log::project_tls_maintenance_failed(paths, &project.id, &error.to_string());
    }
}

fn ensure_project_tls_files(paths: &PvPaths, project: &ProjectRecord) -> Result<(), DaemonError> {
    let primary_hostname = served_project_hostname(project)?;
    let ca_certificate_pem = state::fs::read_to_string(&paths.ca_certificate())?;
    let ca_private_key_pem = state::fs::read_to_string(&paths.ca_private_key())?;

    if project_tls_files_are_current(paths, project, &ca_certificate_pem)? {
        return Ok(());
    }

    let certificate_path = paths.project_tls_certificate(&project.id);
    let private_key_path = paths.project_tls_private_key(&project.id);

    let generated = platform::generate_project_certificate(
        primary_hostname,
        &ca_certificate_pem,
        &ca_private_key_pem,
    )?;
    let certificate_chain_pem = format!("{}{}", generated.certificate_pem, ca_certificate_pem);

    state::fs::write_sensitive_file(&certificate_path, &certificate_chain_pem)?;
    state::fs::write_sensitive_file(&private_key_path, &generated.private_key_pem)?;

    Ok(())
}

pub(crate) fn project_tls_files_are_current(
    paths: &PvPaths,
    project: &ProjectRecord,
    ca_certificate_pem: &str,
) -> Result<bool, DaemonError> {
    let primary_hostname = served_project_hostname(project)?;
    let certificate_pem =
        state::fs::read_optional_to_string(&paths.project_tls_certificate(&project.id))?;
    let private_key_pem =
        state::fs::read_optional_to_string(&paths.project_tls_private_key(&project.id))?;

    Ok(match (certificate_pem, private_key_pem) {
        (Some(certificate_pem), Some(private_key_pem)) => platform::project_certificate_matches(
            &certificate_pem,
            &private_key_pem,
            primary_hostname,
            ca_certificate_pem,
        ),
        _ => false,
    })
}

pub(crate) fn project_tls_artifact_exists(
    paths: &PvPaths,
    project: &ProjectRecord,
) -> Result<bool, DaemonError> {
    Ok(
        state::fs::path_entry_exists(&paths.project_tls_certificate(&project.id))?
            || state::fs::path_entry_exists(&paths.project_tls_private_key(&project.id))?,
    )
}

fn maybe_resolve_project_php_track(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    config: &ProjectConfig,
    discovered: Option<&ProjectPhpTrackDemand>,
) -> Result<Option<ProjectPhpTrackDemand>, DaemonError> {
    let global = database.global_php_default_track()?;
    let php = config.php.as_ref();
    if php.is_none() && !config.serves_php() {
        return Ok(None);
    }
    let selector = php
        .and_then(config::PhpConfig::version_selector)
        .or(global.as_deref())
        .unwrap_or("latest");
    // A manifest refresh between phases must not change the selected track. An
    // implicit selection is eligible only while the Project still serves PHP.
    if let Some(pin) = discovered
        && pin.php_configured == php.is_some()
        && pin.selector == selector
    {
        return Ok(Some(pin.clone()));
    }

    if php.is_none()
        && project.php_runtime.track.is_none()
        && !paths.downloads().join("manifest.json").exists()
        && global.is_none()
    {
        return Ok(None);
    }

    Ok(Some(ProjectPhpTrackDemand {
        php_configured: php.is_some(),
        selector: selector.to_owned(),
        track: selected_project_php_track(paths, global.as_deref(), project, php)?,
    }))
}

pub(crate) fn resolve_project_php_runtime(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    config: &ProjectConfig,
) -> Result<ResolvedPhpRuntime, DaemonError> {
    let global_version_selector = database.global_php_default_track()?;
    let track = selected_project_php_track(
        paths,
        global_version_selector.as_deref(),
        project,
        config.php.as_ref(),
    )?;

    resolve_project_php_runtime_for_track(database, config, track)
}

/// Resource scopes may only refresh an already applied configuration. Check both
/// identities against one read so a concurrent edit cannot mix two configurations.
pub(crate) fn check_applied_dependencies(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    recorded: &[ProjectManagedResourceRecord],
) -> Result<(), DaemonError> {
    let drift = || {
        DaemonError::ProjectEnvDependenciesNotApplied {
        project_id: project.id.clone(),
        reason: "serving mode, resource tracks, or allocation identities differ from their last applied state".to_owned(),
    }
    };
    let config = ProjectConfigFile::read_from_root(&project.path)
        .map_err(|_| drift())?
        .config;
    if config.active_proxy_port() != project.proxy_port || recorded.len() != config.resources.len()
    {
        return Err(drift());
    }
    for demand in recorded {
        let name = ResourceName::new(demand.resource_name.clone()).map_err(|_| drift())?;
        let resource = config
            .resources
            .get(&demand.resource_name)
            .ok_or_else(drift)?;
        let resolved = resolved_project_resource_track(
            paths,
            &name,
            resource.track.as_deref(),
            Some(&demand.track),
        )
        .map_err(|_| drift())?;
        if resolved != demand.track {
            return Err(drift());
        }
    }
    if !php_identity_matches_config(paths, database, project, &config).unwrap_or(false) {
        return Err(DaemonError::ProjectEnvDependenciesNotApplied {
            project_id: project.id.clone(),
            reason: "PHP track or extensions differ from their last applied state".to_owned(),
        });
    }
    Ok(())
}

fn php_identity_matches_config(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    config: &ProjectConfig,
) -> Result<bool, DaemonError> {
    let php_track = maybe_resolve_project_php_track(paths, database, project, config, None)?
        .map(|php| php.track);
    let applied = &project.php_runtime;
    let Some(track) = php_track else {
        return Ok(*applied == Default::default());
    };
    if project.mode == ProjectMode::Served
        && installed_php_release(&database.managed_resource_tracks()?, "php", &track).is_none()
    {
        return Ok(false);
    }
    let selected = resolve_project_php_runtime_for_track(database, config, track)?.selection;
    Ok(applied.track.as_deref() == Some(selected.track.as_str())
        && applied.requested_extensions == selected.requested_extensions
        && applied.loaded_extensions == selected.loaded_extensions
        && applied.ignored_extensions == selected.ignored_extensions)
}

fn selected_project_php_track(
    paths: &PvPaths,
    global_version_selector: Option<&str>,
    project: &ProjectRecord,
    php: Option<&config::PhpConfig>,
) -> Result<String, DaemonError> {
    let selector = php.and_then(config::PhpConfig::version_selector);
    let stored_selector = if selector.is_some()
        || (!paths.downloads().join("manifest.json").exists() && global_version_selector.is_none())
    {
        project.php_runtime.track.as_deref()
    } else {
        None
    };
    let resolved =
        resolve_project_php_track(paths, selector, stored_selector, global_version_selector);
    if let Err(error) = &resolved
        && selector.is_none()
        && global_version_selector.is_none()
        && let Some(previous_track) = project.php_runtime.track.as_deref()
    {
        structured_log::artifact_manifest_warning(
            paths,
            &format!(
                "could not resolve the default PHP track for {} ({error}); keeping PHP {previous_track}",
                project.slug
            ),
        );
        return Ok(ConcreteTrackName::new(previous_track)?.as_str().to_owned());
    }
    resolved
}

fn resolve_project_php_runtime_for_track(
    database: &Database,
    config: &ProjectConfig,
    track: String,
) -> Result<ResolvedPhpRuntime, DaemonError> {
    let resolution = resolve_project_php_extensions(database, config, &track)?;
    let loaded_extensions = resolution
        .loaded
        .iter()
        .map(|module| module.name.clone())
        .collect::<Vec<_>>();
    let runtime_key = state::php_runtime_key(&track, &loaded_extensions)?;

    Ok(ResolvedPhpRuntime {
        selection: ProjectPhpRuntimeInput {
            track,
            requested_extensions: resolution.requested,
            loaded_extensions,
            ignored_extensions: resolution.ignored,
        },
        runtime_key,
        missing_from_serving_build: resolution.missing_from_serving_build,
    })
}

/// Resolves optional extensions for the Project's CLI and, when enabled, PHP worker.
pub fn resolve_project_php_extensions(
    database: &Database,
    config: &ProjectConfig,
    track: &str,
) -> Result<PhpExtensionResolution, DaemonError> {
    let requested = config
        .php
        .as_ref()
        .map(config::PhpConfig::requested_extensions)
        .unwrap_or_default();
    if requested.is_empty() {
        return Ok(PhpExtensionResolution::default());
    }
    let tracks = database.managed_resource_tracks()?;
    let read_catalog = |resource_name| -> Result<_, DaemonError> {
        Ok(installed_php_release(&tracks, resource_name, track)
            .map(|release| read_php_extension_metadata(release, resource_name))
            .transpose()?
            .unwrap_or_default())
    };
    let standalone = read_catalog("php")?;
    let serving = config
        .serves_php()
        .then(|| read_catalog("frankenphp"))
        .transpose()?;

    Ok(resolve_php_extension_catalogs(
        requested, standalone, serving,
    ))
}

/// Fails when a planned backing resource with a runtime adapter has no installed
/// artifact. The staged apply runs this before replacing usage, so a runtime the
/// apply would replace stays demanded when its artifact is missing. Tracks without
/// an adapter have nothing to install and are left to the apply itself.
fn ensure_planned_artifacts_installed(
    database: &Database,
    plan: &ProjectResourcePlan,
    catalog: &RuntimeCatalog,
) -> Result<(), DaemonError> {
    for resource in &plan.resources {
        if !catalog.has_adapter(&resource.resource_name) {
            continue;
        }
        if crate::managed_resources::installed_track(
            database,
            &resource.resource_name,
            &resource.track,
        )?
        .is_none()
        {
            return Err(DaemonError::ManagedResourceArtifactMissing {
                resource: resource.resource_name.clone(),
                track: resource.track.clone(),
            });
        }
    }

    Ok(())
}

fn installed_php_release<'a>(
    tracks: &'a [ManagedResourceTrackRecord],
    resource_name: &str,
    track: &str,
) -> Option<&'a Utf8Path> {
    tracks.iter().find_map(|record| {
        if record.resource_name == resource_name
            && record.track == track
            && record.desired_state == ManagedResourceDesiredState::Installed
            && record.installed_version.is_some()
        {
            return record.current_artifact_path.as_deref();
        }

        None
    })
}

fn record_project_php_runtime_resource_requirements(
    database: &mut Database,
    track: &str,
) -> Result<(), DaemonError> {
    // Avoid touching stable removal timestamps when intent is already visible. The sticky batch
    // below handles removal committed after this pre-check.
    let pair = ["php", "frankenphp"];
    for resource_name in pair {
        crate::managed_resources::installed_track(database, resource_name, track)?;
    }

    let inputs = pair.map(|resource_name| ResourceTrack::new(resource_name, track));
    let records = database.record_managed_resource_tracks_desired(&inputs)?;
    if let Some(record) = records
        .into_iter()
        .find(|record| record.desired_state == ManagedResourceDesiredState::Removed)
    {
        return Err(DaemonError::ManagedResourceTrackRemoved {
            resource: record.resource_name,
            track: record.track,
        });
    }

    Ok(())
}

fn validate_project_config_and_plan(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    config_file: &ProjectConfigFile,
    discovered_demand: Option<&ProjectDemand>,
) -> Result<ProjectResourcePlan, DaemonError> {
    if project.mode == ProjectMode::Served && config_file.config.serve {
        database
            .validate_project_primary_hostname(&project.id, served_project_hostname(project)?)?;
        if let Some(port) = config_file.config.active_proxy_port() {
            database.validate_project_proxy_port(&project.id, port)?;
        }
    }
    config::validate_project_env_shape(&config_file.config)?;

    let plan = project_resource_plan(
        paths,
        database,
        project,
        &config_file.config,
        discovered_demand,
    )?;
    if config_file.exists {
        let existing_content = read_optional_project_env_file(project, &config_file.config)?;
        config::validate_managed_env_block(existing_content.as_deref())?;
    }

    Ok(plan)
}

fn finalize_project_reconciliation_state(
    paths: &PvPaths,
    database: &mut Database,
    project: &ProjectRecord,
    config_file: &ProjectConfigFile,
    php_runtime: Option<ProjectPhpRuntimeInput>,
    rendered: &ProjectEnvRender,
) -> Result<Option<String>, DaemonError> {
    let project = database.require_project(&project.id)?;
    let mode = project_mode_for_config(&config_file.config);
    let primary_hostname = project
        .primary_hostname
        .clone()
        .unwrap_or_else(|| format!("{}.test", project.slug));
    let (_project, setup_job) =
        database.finalize_project_reconciliation(ProjectReconciliationStateInput {
            setup_hook_log: (!config_file.config.hooks.setup.is_empty())
                .then(|| paths.project_hook_log(&project.id)),
            project_id: project.id.clone(),
            link: LinkProjectInput {
                path: project.path.clone(),
                original_path: project.original_path.clone(),
                primary_hostname,
                config_path: config_file.path.clone(),
                desired_php_track: None,
            },
            mode,
            proxy_port: config_file.config.active_proxy_port(),
            php_runtime,
            env_status: rendered.status(),
            env_message: Some(rendered.message.to_string()),
            env_warnings: rendered.warnings.clone(),
        })?;

    Ok(setup_job)
}

fn project_with_config_mode(project: &ProjectRecord, config: &ProjectConfig) -> ProjectRecord {
    let mut candidate = project.clone();
    candidate.mode = project_mode_for_config(config);
    if candidate.mode == ProjectMode::Served && candidate.primary_hostname.is_none() {
        candidate.primary_hostname = Some(format!("{}.test", candidate.slug));
    }

    candidate
}

fn project_mode_for_config(config: &ProjectConfig) -> ProjectMode {
    if config.serve {
        ProjectMode::Served
    } else {
        ProjectMode::ResourceOnly
    }
}

fn project_resource_plan(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    config: &ProjectConfig,
    discovered_demand: Option<&ProjectDemand>,
) -> Result<ProjectResourcePlan, DaemonError> {
    let mut resources = Vec::new();
    let mut allocation_plans = BTreeMap::new();
    let existing_resource_tracks = database
        .project_managed_resources(&project.id)?
        .into_iter()
        .map(|resource| (resource.resource_name, resource.track))
        .collect::<BTreeMap<_, _>>();

    for (resource, resource_config) in &config.resources {
        let resource_name = ResourceName::new(resource.clone())?;
        let existing_track = existing_resource_tracks.get(resource);
        let discovered_track = discovered_demand
            .and_then(|demand| demand.resource_selections.get(resource))
            .filter(|selection| {
                selection.version_selector.as_deref().unwrap_or("latest")
                    == resource_config.track.as_deref().unwrap_or("latest")
            });
        let track = if let Some(selection) = discovered_track {
            selection.track.clone()
        } else {
            resolved_project_resource_track(
                paths,
                &resource_name,
                resource_config.track.as_deref(),
                existing_track.map(String::as_str),
            )?
        };

        resources.push(ResourceTrack::new(resource.clone(), track.clone()));

        let existing_allocations = database
            .resource_allocations(&project.id, resource)?
            .into_iter()
            .map(|allocation| (allocation.allocation_name.clone(), allocation))
            .collect::<BTreeMap<_, _>>();
        let mut allocations = Vec::new();
        for allocation in resource_config.allocations.keys() {
            let generated_name =
                allocation_generated_name(resource, project, allocation, &existing_allocations)?;

            allocations.push(ResourceAllocationInput::new(
                allocation.clone(),
                generated_name,
            ));
        }

        allocation_plans.insert(resource.clone(), allocations);
    }

    Ok(ProjectResourcePlan {
        resources,
        allocations: allocation_plans,
    })
}

fn allocation_generated_name(
    resource: &str,
    project: &ProjectRecord,
    allocation: &str,
    existing_allocations: &BTreeMap<String, ResourceAllocationRecord>,
) -> Result<String, DaemonError> {
    if let Some(existing) = existing_allocations.get(allocation) {
        return Ok(existing.generated_name.clone());
    }

    Ok(generated_allocation_name(
        resource,
        &project.slug,
        allocation,
    )?)
}

fn resolved_project_resource_track(
    paths: &PvPaths,
    resource_name: &ResourceName,
    selector: Option<&str>,
    existing_track: Option<&str>,
) -> Result<String, DaemonError> {
    let selector = selector
        .map(|selector| TrackSelector::parse(selector.to_string()))
        .transpose()?
        .unwrap_or(TrackSelector::Latest);
    let track = match selector {
        TrackSelector::Latest => match existing_track {
            Some(track) => track.to_string(),
            None => load_cached_artifact_manifest(paths)?
                .resolve_track(resource_name, TrackSelector::Latest)?
                .as_str()
                .to_string(),
        },
        TrackSelector::Track(track) => track.as_str().to_string(),
    };
    let concrete_track = ConcreteTrackName::new(track)?;

    Ok(concrete_track.as_str().to_string())
}

pub(crate) fn resolve_project_php_track(
    paths: &PvPaths,
    config_selector: Option<&str>,
    stored_selector: Option<&str>,
    global_selector: Option<&str>,
) -> Result<String, DaemonError> {
    let selector = config_selector.map(TrackSelector::parse).transpose()?;
    let track = match selector {
        Some(TrackSelector::Latest) => match stored_selector {
            Some(track) => track.to_string(),
            None => default_project_php_track(paths)?,
        },
        Some(TrackSelector::Track(track)) => track.as_str().to_owned(),
        None => match stored_selector {
            Some(track) => track.to_string(),
            None => match global_selector {
                Some(track) => track.to_string(),
                None => default_project_php_track(paths)?,
            },
        },
    };
    let track = ConcreteTrackName::new(track)?;

    Ok(track.as_str().to_owned())
}

fn load_cached_artifact_manifest(paths: &PvPaths) -> Result<ArtifactManifest, DaemonError> {
    let manifest = ArtifactManifestCache::new(paths.downloads()).load_cached()?;
    for warning in manifest.warnings() {
        structured_log::artifact_manifest_warning(paths, warning);
    }
    Ok(manifest)
}

fn default_project_php_track(paths: &PvPaths) -> Result<String, DaemonError> {
    let manifest = load_cached_artifact_manifest(paths)?;
    let php = ResourceName::new("php")?;
    let track = manifest.resolve_track(&php, TrackSelector::Latest)?;

    Ok(track.as_str().to_owned())
}

fn apply_project_resource_plan(
    database: &mut Database,
    project_id: &str,
    plan: &ProjectResourcePlan,
) -> Result<(), DaemonError> {
    let existing_resources = database.project_managed_resources(project_id)?;

    database.replace_project_managed_resources(project_id, &plan.resources)?;

    for resource in &plan.resources {
        let Some(allocation_plan) = plan.allocations.get(&resource.resource_name) else {
            continue;
        };

        database.replace_project_resource_allocations(
            project_id,
            &resource.resource_name,
            &resource.track,
            allocation_plan,
        )?;
    }

    for existing in existing_resources {
        if plan
            .allocations
            .contains_key(existing.resource_name.as_str())
        {
            continue;
        }

        database.replace_project_resource_allocations(
            project_id,
            &existing.resource_name,
            &existing.track,
            &[],
        )?;
    }

    Ok(())
}

fn render_project_env(
    project: &ProjectRecord,
    config_file: &ProjectConfigFile,
    context: Option<&ProjectEnvContext>,
    warnings: Vec<ProjectEnvObservedWarningInput>,
) -> Result<ProjectEnvRender, DaemonError> {
    if !config_file.config.has_env_mappings() {
        // Removing the last mapping still clears PV's block and restores the lines PV commented.
        let cleared = if config_file.exists {
            let env_file_path =
                config::resolve_project_env_file_path(&project.path, &config_file.config)?;
            config::write_project_env_file(&env_file_path, &RenderedProjectEnv::default())?.changed
        } else {
            false
        };
        let (message, summary) = match (cleared, warnings.is_empty()) {
            (false, true) => (
                "no Project env mappings configured",
                "Project env unchanged; no mappings configured",
            ),
            (true, true) => (
                "no Project env mappings configured",
                "Project env block cleared; no mappings configured",
            ),
            (false, false) => (
                "Project runtime has warnings",
                "Project env unchanged with warnings",
            ),
            (true, false) => (
                "Project runtime has warnings",
                "Project env block cleared with warnings",
            ),
        };

        return Ok(ProjectEnvRender {
            message,
            warnings,
            summary,
        });
    }

    let context = context.ok_or_else(|| DaemonError::UnexpectedProtocolResponse {
        reason: format!(
            "missing env context while rendering Project `{}`",
            project.id
        ),
    })?;
    let rendered = config::render_project_env(&config_file.config, context)?;
    let env_file_path = config::resolve_project_env_file_path(&project.path, &config_file.config)?;
    config::write_project_env_file(&env_file_path, &rendered)?;
    let (message, summary) = if warnings.is_empty() {
        ("rendered Project env", "Project env rendered")
    } else {
        (
            "rendered Project env with warnings",
            "Project env rendered with warnings",
        )
    };

    Ok(ProjectEnvRender {
        message,
        warnings,
        summary,
    })
}

fn project_env_context_for_plan(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    config: &ProjectConfig,
    plan: &ProjectResourcePlan,
) -> Result<ProjectEnvContext, DaemonError> {
    let mut resources = BTreeMap::new();

    for resource in &plan.resources {
        let allocations = planned_allocation_contexts(
            database,
            &project.id,
            &resource.resource_name,
            &resource.track,
            plan.allocations
                .get(&resource.resource_name)
                .map(Vec::as_slice),
        )?;
        let track = database.managed_resource_track(&resource.resource_name, &resource.track)?;
        if track.env.is_empty() {
            return Err(config::ConfigError::MissingResourceEnvContext {
                resource: resource.resource_name.clone(),
            }
            .into());
        }

        resources.insert(
            resource.resource_name.clone(),
            ResourceEnvContext {
                track: resource.track.clone(),
                values: track.env,
                allocations,
            },
        );
    }

    let serves_http = project.mode == ProjectMode::Served && config.serve;
    Ok(ProjectEnvContext {
        primary_hostname: if serves_http {
            served_project_hostname(project)?.to_string()
        } else {
            String::new()
        },
        tls_ca_path: if serves_http {
            paths.ca_certificate().to_string()
        } else {
            String::new()
        },
        tls_cert_path: if serves_http {
            paths.project_tls_certificate(&project.id).to_string()
        } else {
            String::new()
        },
        tls_key_path: if serves_http {
            paths.project_tls_private_key(&project.id).to_string()
        } else {
            String::new()
        },
        resources,
    })
}

fn planned_allocation_contexts(
    database: &Database,
    project_id: &str,
    resource_name: &str,
    track: &str,
    allocation_plan: Option<&[ResourceAllocationInput]>,
) -> Result<BTreeMap<String, AllocationEnvContext>, DaemonError> {
    let Some(allocation_plan) = allocation_plan else {
        return Ok(BTreeMap::new());
    };
    let existing_allocations = database
        .resource_allocations(project_id, resource_name)?
        .into_iter()
        .map(|allocation| (allocation.allocation_name.clone(), allocation))
        .collect::<BTreeMap<_, _>>();
    let mut allocations = BTreeMap::new();

    for allocation in allocation_plan {
        let Some(existing) = existing_allocations.get(&allocation.allocation_name) else {
            return Err(config::ConfigError::MissingAllocationEnvContext {
                resource: resource_name.to_string(),
                allocation: allocation.allocation_name.clone(),
            }
            .into());
        };
        if existing.track != track || existing.status != ResourceAllocationStatus::Ready {
            return Err(config::ConfigError::MissingAllocationEnvContext {
                resource: resource_name.to_string(),
                allocation: allocation.allocation_name.clone(),
            }
            .into());
        }
        allocations.insert(
            allocation.allocation_name.clone(),
            AllocationEnvContext {
                generated_name: existing.generated_name.clone(),
                values: existing.env.clone(),
            },
        );
    }

    Ok(allocations)
}

fn read_optional_project_env_file(
    project: &ProjectRecord,
    config: &ProjectConfig,
) -> Result<Option<String>, DaemonError> {
    let path = config::resolve_project_env_file_path(&project.path, config)?;
    Ok(state::fs::read_optional_to_string(&path)?)
}

pub(crate) fn served_project_hostname(project: &ProjectRecord) -> Result<&str, DaemonError> {
    project
        .primary_hostname
        .as_deref()
        .ok_or_else(|| StateError::ProjectNotServed {
            project_id: project.id.clone(),
        })
        .map_err(Into::into)
}

fn ignored_php_extension_warnings(
    ignored_extensions: &[String],
    missing_from_serving_build: &BTreeSet<String>,
) -> Vec<ProjectEnvObservedWarningInput> {
    ignored_extensions
        .iter()
        .map(|extension| ProjectEnvObservedWarningInput {
            kind: "ignored_php_extension".to_string(),
            message: if missing_from_serving_build.contains(extension) {
                format!(
                    "ignored unsupported PHP extension `{extension}` because the serving PHP build does not provide it"
                )
            } else {
                format!("ignored unsupported PHP extension `{extension}`")
            },
        })
        .collect()
}

pub(crate) fn record_project_env_failure(
    database: &mut Database,
    project_id: &str,
    message: &str,
) -> Result<(), DaemonError> {
    database.record_project_env_observed_snapshot(
        project_id,
        ProjectEnvObservedStatus::Failed,
        Some(message),
        &[],
    )?;

    Ok(())
}
