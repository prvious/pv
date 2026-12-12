use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use camino::{Utf8Path, Utf8PathBuf};
use state::{
    Database, ManagedResourceDesiredState, ManagedResourceTrackInstallInput,
    ManagedResourceTrackRecord, ManagedResourceTrackRemovalInput, PvPaths, StateError,
};
use thiserror::Error;

use crate::fs;
use crate::http::ResourceHttpClient;
use crate::install::validate_artifact_matches_request;
use crate::registry;
use crate::runtime::{composer_adapter, frankenphp_adapter, php_adapter};
use crate::{
    ArtifactDownload, ArtifactDownloader, ArtifactInstall, ArtifactInstaller, ArtifactManifest,
    ArtifactManifestCache, ArtifactManifestRefresh, ArtifactManifestSource, ArtifactVersion,
    DownloadProgress, ManifestArtifact, ManifestArtifactMetadata, ManifestSelection,
    NoDownloadProgress, ResourceAdapter, ResourceName, ResourceOperation, ResourceOperationEvent,
    ResourceOperationOutcome, ResourcesError, TargetPlatform, TrackName, TrackSelector,
};

pub type ManagedResourceCommandResult<T> = std::result::Result<T, ManagedResourceCommandError>;

#[derive(Debug, Error)]
pub enum ManagedResourceCommandError {
    #[error(transparent)]
    Resources(#[from] ResourcesError),

    #[error(transparent)]
    State(#[from] StateError),

    #[error("Managed Resource `{resource}` track `{track}` is not installed")]
    TrackNotInstalled { resource: String, track: String },

    #[error(
        "Managed Resource `{resource}` track `{track}` is used by {usage_count} linked project(s); use --force to remove it anyway"
    )]
    TrackInUse {
        resource: String,
        track: String,
        usage_count: i64,
    },

    #[error(
        "Managed Resource operation failed with `{original_error}`, and rollback also failed: {rollback_error}"
    )]
    RollbackFailed {
        original_error: Box<ManagedResourceCommandError>,
        rollback_error: ResourcesError,
    },

    #[error("{source}")]
    PartialUpdate {
        #[source]
        source: Box<ManagedResourceCommandError>,
        update: ManagedResourceUpdate,
    },

    #[error("Managed Resource updates failed: {}", format_update_failures(.failures))]
    UpdateFailures {
        failures: Vec<ManagedResourceUpdateFailure>,
    },
}

#[derive(Clone, Debug)]
pub struct ManagedResourceCommands {
    paths: PvPaths,
    manifest_url: String,
    target_platform: TargetPlatform,
}

struct ArtifactInstallContext<'context, Client, Progress>
where
    Client: ResourceHttpClient + ?Sized,
    Progress: DownloadProgress,
{
    manifest_source: &'context ArtifactManifestSource,
    client: &'context Client,
    progress: &'context Progress,
}

impl<Client, Progress> Clone for ArtifactInstallContext<'_, Client, Progress>
where
    Client: ResourceHttpClient + ?Sized,
    Progress: DownloadProgress,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<Client, Progress> Copy for ArtifactInstallContext<'_, Client, Progress>
where
    Client: ResourceHttpClient + ?Sized,
    Progress: DownloadProgress,
{
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceInstall {
    resource_name: ResourceName,
    track: TrackName,
    artifact_version: ArtifactVersion,
    current_artifact_path: Utf8PathBuf,
    manifest_source: ArtifactManifestSource,
    revoked_latest: Option<ManagedResourceRevokedLatest>,
    downloaded_from_cache: bool,
    download_path: Option<Utf8PathBuf>,
    artifact_install: ArtifactInstall,
}

#[derive(Clone, Debug)]
pub struct ManagedResourceInstallArtifact {
    artifact: ManifestArtifact,
    revoked_latest: Option<ManagedResourceRevokedLatest>,
    download_required: bool,
    manifest_source: ArtifactManifestSource,
    target_platform: TargetPlatform,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceRevokedLatest {
    artifact_version: ArtifactVersion,
    reason: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ManagedResourceUpdate {
    installs: Vec<ManagedResourceInstall>,
    blocked_tracks: Vec<String>,
}

#[derive(Clone)]
enum PrefetchedUpdate<'adapter> {
    PhpPair {
        php: ManagedResourceInstallArtifact,
        frankenphp: Box<ManagedResourceInstallArtifact>,
    },
    Artifact {
        adapter: &'adapter dyn ResourceAdapter,
        resolved: ManagedResourceInstallArtifact,
    },
}

impl PrefetchedUpdate<'_> {
    fn label(&self) -> String {
        match self {
            Self::PhpPair { php, .. } => format!("php/frankenphp {}", php.artifact().track()),
            Self::Artifact { resolved, .. } => format!(
                "{} {}",
                resolved.artifact().resource_name(),
                resolved.artifact().track()
            ),
        }
    }
}

#[derive(Debug)]
pub struct ManagedResourceUpdateFailure {
    label: String,
    error: Box<ManagedResourceCommandError>,
}

impl ManagedResourceUpdateFailure {
    fn new(label: String, error: ManagedResourceCommandError) -> Self {
        Self {
            label,
            error: Box::new(error),
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn error(&self) -> &ManagedResourceCommandError {
        &self.error
    }
}

type ArtifactDownloadKey = (String, String, String);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceUpdateCheck {
    tracks: Vec<ManagedResourceUpdateCheckTrack>,
    manifest_warnings: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceUpdateCheckTrack {
    status: ManagedResourceUpdateStatus,
    resource_name: ResourceName,
    track: TrackName,
    current_artifact_version: ArtifactVersion,
    current_artifact_path: Utf8PathBuf,
    latest_artifact_version: Option<ArtifactVersion>,
    current_revocation: Option<ManagedResourceUpdateRevocation>,
    latest_revocation: Option<ManagedResourceUpdateRevocation>,
    blocked_by: Option<ManagedResourceUpdateBlocker>,
    reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedResourceUpdateStatus {
    Current,
    UpdateAvailable,
    Blocked,
    Failed,
    Revoked,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceUpdateRevocation {
    artifact_version: ArtifactVersion,
    reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceUpdateBlocker {
    minimum_pv_version: String,
    current_pv_version: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhpPairInstall {
    php: ManagedResourceInstall,
    frankenphp: ManagedResourceInstall,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposerWithPhpPairInstall {
    php_pair: PhpPairInstall,
    composer: ManagedResourceInstall,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhpPairUpdate {
    installs: Vec<ManagedResourceInstall>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhpPairRemovalIntent {
    php: ManagedResourceRemovalIntent,
    frankenphp: ManagedResourceRemovalIntent,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceRemovalIntent {
    resource_name: ResourceName,
    track: TrackName,
    prune: bool,
    force: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ManagedResourceUninstallOptions {
    prune: bool,
    force: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceTrack {
    resource_name: ResourceName,
    track: TrackName,
    installed_version: ArtifactVersion,
    current_artifact_path: Utf8PathBuf,
    usage_count: i64,
}

impl ManagedResourceCommands {
    pub fn new(
        paths: PvPaths,
        manifest_url: impl Into<String>,
        target_platform: TargetPlatform,
    ) -> Self {
        Self {
            paths,
            manifest_url: manifest_url.into(),
            target_platform,
        }
    }

    fn refresh_manifest(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
        latest_only: bool,
    ) -> ManagedResourceCommandResult<ArtifactManifestRefresh> {
        self.refresh_manifest_result(client, progress, latest_only)
            .map_err(Into::into)
    }

    fn refresh_manifest_result(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
        latest_only: bool,
    ) -> crate::Result<ArtifactManifestRefresh> {
        let started_at = start_resource_operation(progress, ResourceOperation::Manifest);
        let cache = ArtifactManifestCache::new(self.paths.downloads());
        let result = if latest_only {
            cache.refresh_latest(&self.manifest_url, client)
        } else {
            cache.refresh(&self.manifest_url, client)
        };
        if let Ok(refresh) = &result {
            for warning in refresh.manifest().warnings() {
                progress.manifest_warning(warning);
            }
        }
        let outcome = match &result {
            Ok(refresh) => match refresh.source() {
                ArtifactManifestSource::Latest => ResourceOperationOutcome::Succeeded,
                ArtifactManifestSource::Cached { reason } => {
                    ResourceOperationOutcome::Fallback { reason }
                }
            },
            Err(_error) => ResourceOperationOutcome::Failed,
        };
        report_resource_operation(progress, ResourceOperation::Manifest, started_at, outcome);

        result
    }

    pub fn manifest_snapshot_with_progress(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> crate::Result<ArtifactManifestRefresh> {
        self.refresh_manifest_result(client, progress, false)
    }

    pub fn latest_manifest_snapshot_with_progress(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> crate::Result<ArtifactManifestRefresh> {
        self.refresh_manifest_result(client, progress, true)
    }

    pub fn resolve_install_artifact(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        track: TrackName,
        refresh: &ArtifactManifestRefresh,
    ) -> ManagedResourceCommandResult<ManagedResourceInstallArtifact> {
        registry::resolve_canonical(adapter.resource_name().as_str())?;
        let selection = refresh.manifest().select_latest(
            adapter.resource_name(),
            &track,
            self.target_platform,
        )?;
        self.resolve_selected_artifact(adapter, selection, refresh.source())
    }

    pub fn resolve_install_php_pair(
        &self,
        track: &TrackName,
        refresh: &ArtifactManifestRefresh,
    ) -> ManagedResourceCommandResult<(
        ManagedResourceInstallArtifact,
        ManagedResourceInstallArtifact,
    )> {
        let (php, frankenphp) = refresh
            .manifest()
            .select_php_pair(track, self.target_platform)?;
        Ok((
            self.resolve_selected_artifact(&php_adapter()?, php, refresh.source())?,
            self.resolve_selected_artifact(&frankenphp_adapter()?, frankenphp, refresh.source())?,
        ))
    }

    fn resolve_selected_artifact(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        selection: ManifestSelection<'_>,
        manifest_source: &ArtifactManifestSource,
    ) -> ManagedResourceCommandResult<ManagedResourceInstallArtifact> {
        let artifact = selection.artifact();
        let download_required = !ArtifactInstaller::new(self.paths.resources())
            .has_valid_existing_release(adapter, artifact.track(), artifact)?;

        Ok(ManagedResourceInstallArtifact {
            artifact: selection.artifact().clone(),
            revoked_latest: selection
                .revoked_latest()
                .map(revoked_fallback_from_artifact),
            download_required,
            manifest_source: manifest_source.clone(),
            target_platform: self.target_platform,
        })
    }

    pub fn install_resolved_artifact_with_progress(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        resolved: ManagedResourceInstallArtifact,
        download: Option<&ArtifactDownload>,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        validate_prefetched_install(self, adapter, &resolved, download)?;
        let mut install =
            self.install_prefetched_artifact(adapter, resolved, download, progress)?;
        let mut database = match Database::open(&self.paths) {
            Ok(database) => database,
            Err(error) => return Err(self.rollback_after_error(&[&install], error.into())),
        };
        if let Err(error) = database.record_managed_resource_track_installed(
            adapter.resource_name().as_str(),
            install.track.as_str(),
            install.artifact_version.as_str(),
            &install.current_artifact_path,
        ) {
            return Err(self.rollback_after_error(&[&install], error.into()));
        }
        install.remove_download();

        Ok(install)
    }

    pub fn install_resolved_php_pair_with_progress(
        &self,
        php_resolved: ManagedResourceInstallArtifact,
        php_download: Option<&ArtifactDownload>,
        frankenphp_resolved: ManagedResourceInstallArtifact,
        frankenphp_download: Option<&ArtifactDownload>,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        let php_adapter = php_adapter()?;
        let frankenphp_adapter = frankenphp_adapter()?;
        validate_prefetched_install(self, &php_adapter, &php_resolved, php_download)?;
        validate_prefetched_install(
            self,
            &frankenphp_adapter,
            &frankenphp_resolved,
            frankenphp_download,
        )?;
        if php_resolved.artifact.track() != frankenphp_resolved.artifact.track() {
            return Err(ResourcesError::InvalidArtifactLayout {
                resource: frankenphp_adapter.resource_name().as_str().to_string(),
                reason: format!(
                    "PHP pair tracks differ: php uses `{}`, frankenphp uses `{}`",
                    php_resolved.artifact.track(),
                    frankenphp_resolved.artifact.track()
                ),
            }
            .into());
        }
        if php_resolved.artifact.php_patch()? != frankenphp_resolved.artifact.php_patch()? {
            return Err(ResourcesError::NoInstallablePhpPair {
                track: php_resolved.artifact.track().to_string(),
                platform: self.target_platform.to_string(),
            }
            .into());
        }
        let php =
            self.install_prefetched_artifact(&php_adapter, php_resolved, php_download, progress)?;
        let frankenphp = match self.install_prefetched_artifact(
            &frankenphp_adapter,
            frankenphp_resolved,
            frankenphp_download,
            progress,
        ) {
            Ok(install) => install,
            Err(error) => return Err(self.rollback_after_error(&[&php], error)),
        };
        let mut install = PhpPairInstall { php, frankenphp };
        if let Err(error) = self.record_php_pair_install(&mut install) {
            return Err(self.rollback_php_pair_after_error(&install, error));
        }

        Ok(install)
    }

    pub fn install(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        selector: TrackSelector,
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        self.install_with_progress(adapter, selector, client, &NoDownloadProgress)
    }

    pub fn install_with_progress(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        selector: TrackSelector,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        registry::resolve_canonical(adapter.resource_name().as_str())?;

        let refresh = self.refresh_manifest(client, progress, false)?;
        let manifest = refresh.manifest();
        let track = manifest
            .resolve_track(adapter.resource_name(), selector)?
            .clone();

        self.install_track(adapter, track, manifest, refresh.source(), client, progress)
    }

    pub fn install_php_pair(
        &self,
        selector: TrackSelector,
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        self.install_php_pair_with_progress(selector, client, &NoDownloadProgress)
    }

    pub fn install_php_pair_with_progress(
        &self,
        selector: TrackSelector,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        registry::resolve_canonical(php.resource_name().as_str())?;
        registry::resolve_canonical(frankenphp.resource_name().as_str())?;

        let refresh = self.refresh_manifest(client, progress, false)?;
        let manifest = refresh.manifest();
        let track = manifest
            .resolve_track(php.resource_name(), selector)?
            .clone();
        let selections = manifest.select_php_pair(&track, self.target_platform)?;

        let context = ArtifactInstallContext {
            manifest_source: refresh.source(),
            client,
            progress,
        };
        let mut install =
            self.prepare_php_pair_install_with_progress(&php, &frankenphp, selections, context)?;
        if let Err(error) = self.record_php_pair_install(&mut install) {
            return Err(self.rollback_php_pair_after_error(&install, error));
        }

        Ok(install)
    }

    fn install_track(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        track: TrackName,
        manifest: &ArtifactManifest,
        manifest_source: &ArtifactManifestSource,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        let selection =
            manifest.select_latest(adapter.resource_name(), &track, self.target_platform)?;
        let revoked_latest = selection
            .revoked_latest()
            .map(revoked_fallback_from_artifact);
        let mut database = Database::open(&self.paths)?;
        database.record_managed_resource_track_desired(
            adapter.resource_name().as_str(),
            track.as_str(),
            ManagedResourceDesiredState::Installed,
        )?;

        let artifact = selection.artifact().clone();
        let context = ArtifactInstallContext {
            manifest_source,
            client,
            progress,
        };
        let mut install =
            self.install_selected_artifact(adapter, track, artifact, revoked_latest, context)?;
        if let Err(error) = database.record_managed_resource_track_installed(
            adapter.resource_name().as_str(),
            install.track.as_str(),
            install.artifact_version.as_str(),
            &install.current_artifact_path,
        ) {
            return Err(self.rollback_after_error(&[&install], error.into()));
        }
        install.remove_download();

        Ok(install)
    }

    fn prepare_selected_install<Client, Progress>(
        &self,
        adapter: &impl ResourceAdapter,
        selection: ManifestSelection<'_>,
        context: ArtifactInstallContext<'_, Client, Progress>,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall>
    where
        Client: ResourceHttpClient + ?Sized,
        Progress: DownloadProgress,
    {
        let artifact = selection.artifact();
        let revoked_latest = selection
            .revoked_latest()
            .map(revoked_fallback_from_artifact);
        self.install_selected_artifact(
            adapter,
            artifact.track().clone(),
            artifact.clone(),
            revoked_latest,
            context,
        )
    }

    fn install_selected_artifact<Client, Progress>(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        track: TrackName,
        artifact: ManifestArtifact,
        revoked_latest: Option<ManagedResourceRevokedLatest>,
        context: ArtifactInstallContext<'_, Client, Progress>,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall>
    where
        Client: ResourceHttpClient + ?Sized,
        Progress: DownloadProgress,
    {
        if adapter.resource_name().as_str() == "postgres" {
            crate::ensure_postgres_user_config(&self.paths, track.as_str())?;
        }
        let installer = ArtifactInstaller::new(self.paths.resources());
        let existing_started_at =
            start_resource_operation(context.progress, ResourceOperation::Install(&artifact));
        let existing_install = installer.install_existing_release(adapter, &track, &artifact);
        let (install, downloaded_from_cache, download_path) = match existing_install {
            Ok(Some(existing_install)) => {
                report_resource_operation(
                    context.progress,
                    ResourceOperation::Install(&artifact),
                    existing_started_at,
                    ResourceOperationOutcome::Succeeded,
                );
                (existing_install, false, None)
            }
            Ok(None) => {
                report_resource_operation(
                    context.progress,
                    ResourceOperation::Install(&artifact),
                    existing_started_at,
                    ResourceOperationOutcome::Skipped,
                );
                let download = ArtifactDownloader::new(self.paths.downloads())
                    .download_with_progress(&artifact, context.client, context.progress)?;
                let install_started_at = start_resource_operation(
                    context.progress,
                    ResourceOperation::Install(&artifact),
                );
                let install =
                    installer.install(adapter, &track, &artifact, download.install_path());
                report_resource_operation(
                    context.progress,
                    ResourceOperation::Install(&artifact),
                    install_started_at,
                    ResourceOperationOutcome::from_succeeded(install.is_ok()),
                );

                (
                    install?,
                    download.is_from_cache(),
                    Some(download.path().to_path_buf()),
                )
            }
            Err(error) => {
                report_resource_operation(
                    context.progress,
                    ResourceOperation::Install(&artifact),
                    existing_started_at,
                    ResourceOperationOutcome::Failed,
                );

                return Err(error.into());
            }
        };

        let current_artifact_path = install.release_path().to_path_buf();

        Ok(ManagedResourceInstall {
            resource_name: adapter.resource_name().clone(),
            track,
            artifact_version: artifact.artifact_version().clone(),
            current_artifact_path,
            manifest_source: context.manifest_source.clone(),
            revoked_latest,
            downloaded_from_cache,
            download_path,
            artifact_install: install,
        })
    }

    fn install_prefetched_artifact(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        resolved: ManagedResourceInstallArtifact,
        download: Option<&ArtifactDownload>,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        let ManagedResourceInstallArtifact {
            artifact,
            revoked_latest,
            manifest_source,
            download_required,
            ..
        } = resolved;
        let track = artifact.track().clone();
        if adapter.resource_name().as_str() == "postgres" {
            crate::ensure_postgres_user_config(&self.paths, track.as_str())?;
        }
        let started_at = start_resource_operation(progress, ResourceOperation::Install(&artifact));
        let installer = ArtifactInstaller::new(self.paths.resources());
        let install = match installer.install_existing_release(adapter, &track, &artifact) {
            Ok(Some(install)) => Ok((install, false)),
            Ok(None) => download
                .ok_or_else(|| ResourcesError::MissingArtifactDownload {
                    resource: artifact.resource_name().as_str().to_string(),
                    artifact_version: artifact.artifact_version().as_str().to_string(),
                })
                .and_then(|download| {
                    installer
                        .install(adapter, &track, &artifact, download.install_path())
                        .map(|install| (install, download.is_from_cache()))
                }),
            Err(error) => Err(error),
        };
        report_resource_operation(
            progress,
            ResourceOperation::Install(&artifact),
            started_at,
            ResourceOperationOutcome::from_succeeded(install.is_ok()),
        );
        let (install, downloaded_from_cache) = install?;
        let current_artifact_path = install.release_path().to_path_buf();

        Ok(ManagedResourceInstall {
            resource_name: adapter.resource_name().clone(),
            track,
            artifact_version: artifact.artifact_version().clone(),
            current_artifact_path,
            manifest_source,
            revoked_latest,
            downloaded_from_cache,
            download_path: download
                .filter(|_| download_required)
                .map(|download| download.path().to_path_buf()),
            artifact_install: install,
        })
    }

    fn prepare_php_pair_install_with_progress<Client, Progress>(
        &self,
        php: &impl ResourceAdapter,
        frankenphp: &impl ResourceAdapter,
        (php_selection, frankenphp_selection): (ManifestSelection<'_>, ManifestSelection<'_>),
        context: ArtifactInstallContext<'_, Client, Progress>,
    ) -> ManagedResourceCommandResult<PhpPairInstall>
    where
        Client: ResourceHttpClient + ?Sized,
        Progress: DownloadProgress,
    {
        let php = self.prepare_selected_install(php, php_selection, context)?;
        let frankenphp =
            match self.prepare_selected_install(frankenphp, frankenphp_selection, context) {
                Ok(install) => install,
                Err(error) => return Err(self.rollback_after_error(&[&php], error)),
            };

        Ok(PhpPairInstall { php, frankenphp })
    }

    fn rollback_php_pair_install(
        &self,
        install: &PhpPairInstall,
    ) -> ManagedResourceCommandResult<()> {
        self.rollback_prepared_installs(&[install.frankenphp(), install.php()])
    }

    fn rollback_prepared_installs(
        &self,
        installs: &[&ManagedResourceInstall],
    ) -> ManagedResourceCommandResult<()> {
        let installer = ArtifactInstaller::new(self.paths.resources());
        let mut first_error = None;

        for install in installs {
            if let Err(error) = installer.rollback(&install.artifact_install)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }

        if let Some(error) = first_error {
            return Err(error.into());
        }

        Ok(())
    }

    fn rollback_after_error(
        &self,
        installs: &[&ManagedResourceInstall],
        original_error: ManagedResourceCommandError,
    ) -> ManagedResourceCommandError {
        match self.rollback_prepared_installs(installs) {
            Ok(()) => original_error,
            Err(ManagedResourceCommandError::Resources(rollback_error)) => {
                ManagedResourceCommandError::RollbackFailed {
                    original_error: Box::new(original_error),
                    rollback_error,
                }
            }
            Err(error) => error,
        }
    }

    fn rollback_php_pair_after_error(
        &self,
        install: &PhpPairInstall,
        original_error: ManagedResourceCommandError,
    ) -> ManagedResourceCommandError {
        match self.rollback_php_pair_install(install) {
            Ok(()) => original_error,
            Err(ManagedResourceCommandError::Resources(rollback_error)) => {
                ManagedResourceCommandError::RollbackFailed {
                    original_error: Box::new(original_error),
                    rollback_error,
                }
            }
            Err(error) => error,
        }
    }

    fn ensure_php_pair_defaults(
        &self,
        install: &PhpPairInstall,
    ) -> ManagedResourceCommandResult<()> {
        crate::php_defaults::ensure_php_track_defaults(&self.paths, install.php.track.as_str())?;

        Ok(())
    }

    fn record_php_pair_install(
        &self,
        install: &mut PhpPairInstall,
    ) -> ManagedResourceCommandResult<()> {
        self.ensure_php_pair_defaults(install)?;

        let mut database = Database::open(&self.paths)?;
        database.record_managed_resource_tracks_desired_and_installed(&[
            ManagedResourceTrackInstallInput {
                resource_name: install.php.resource_name.as_str(),
                track: install.php.track.as_str(),
                installed_version: install.php.artifact_version.as_str(),
                current_artifact_path: &install.php.current_artifact_path,
            },
            ManagedResourceTrackInstallInput {
                resource_name: install.frankenphp.resource_name.as_str(),
                track: install.frankenphp.track.as_str(),
                installed_version: install.frankenphp.artifact_version.as_str(),
                current_artifact_path: &install.frankenphp.current_artifact_path,
            },
        ])?;
        install.php.remove_download();
        install.frankenphp.remove_download();

        Ok(())
    }

    fn record_composer_with_php_pair_install(
        &self,
        php_pair: &mut PhpPairInstall,
        composer: &mut ManagedResourceInstall,
    ) -> ManagedResourceCommandResult<()> {
        self.ensure_php_pair_defaults(php_pair)?;

        let mut database = Database::open(&self.paths)?;
        database.record_managed_resource_tracks_desired_and_installed(&[
            ManagedResourceTrackInstallInput {
                resource_name: php_pair.php.resource_name.as_str(),
                track: php_pair.php.track.as_str(),
                installed_version: php_pair.php.artifact_version.as_str(),
                current_artifact_path: &php_pair.php.current_artifact_path,
            },
            ManagedResourceTrackInstallInput {
                resource_name: php_pair.frankenphp.resource_name.as_str(),
                track: php_pair.frankenphp.track.as_str(),
                installed_version: php_pair.frankenphp.artifact_version.as_str(),
                current_artifact_path: &php_pair.frankenphp.current_artifact_path,
            },
            ManagedResourceTrackInstallInput {
                resource_name: composer.resource_name.as_str(),
                track: composer.track.as_str(),
                installed_version: composer.artifact_version.as_str(),
                current_artifact_path: &composer.current_artifact_path,
            },
        ])?;
        php_pair.php.remove_download();
        php_pair.frankenphp.remove_download();
        composer.remove_download();

        Ok(())
    }

    pub fn update(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        self.update_with_progress(adapter, client, &NoDownloadProgress)
    }

    pub fn update_with_progress(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        registry::resolve_canonical(adapter.resource_name().as_str())?;

        let installed_tracks = self.list(Some(adapter.resource_name()))?;
        let mut installs = Vec::new();
        if installed_tracks.is_empty() {
            return Ok(ManagedResourceUpdate::default());
        }
        for record in &installed_tracks {
            self.validate_installed_track(record)?;
        }

        let refresh = self.refresh_manifest(client, progress, true)?;

        for record in installed_tracks {
            installs.push(self.install_track(
                adapter,
                record.track,
                refresh.manifest(),
                refresh.source(),
                client,
                progress,
            )?);
        }

        Ok(ManagedResourceUpdate {
            installs,
            ..Default::default()
        })
    }

    pub fn update_php_pairs(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> ManagedResourceCommandResult<PhpPairUpdate> {
        self.update_php_pairs_with_progress(client, &NoDownloadProgress)
    }

    pub fn update_php_pairs_with_progress(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<PhpPairUpdate> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        let mut tracks = BTreeSet::new();

        for record in self.list(Some(php.resource_name()))? {
            self.validate_installed_track(&record)?;
            tracks.insert(record.track().clone());
        }
        for record in self.list(Some(frankenphp.resource_name()))? {
            self.validate_installed_track(&record)?;
            tracks.insert(record.track().clone());
        }

        let mut installs = Vec::new();
        if tracks.is_empty() {
            return Ok(PhpPairUpdate { installs });
        }

        let refresh = self.refresh_manifest(client, progress, true)?;

        let selections = tracks
            .iter()
            .map(|track| {
                refresh
                    .manifest()
                    .select_php_pair(track, self.target_platform)
            })
            .collect::<crate::Result<Vec<_>>>()?;

        for selections in selections {
            let context = ArtifactInstallContext {
                manifest_source: refresh.source(),
                client,
                progress,
            };
            let mut install = self.prepare_php_pair_install_with_progress(
                &php,
                &frankenphp,
                selections,
                context,
            )?;
            if let Err(error) = self.record_php_pair_install(&mut install) {
                return Err(self.rollback_php_pair_after_error(&install, error));
            }
            installs.push(install.php);
            installs.push(install.frankenphp);
        }

        Ok(PhpPairUpdate { installs })
    }

    pub fn install_composer(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        self.install_with_progress(
            &composer_adapter()?,
            TrackSelector::Track(composer_track()?),
            client,
            &NoDownloadProgress,
        )
    }

    pub fn install_composer_with_progress(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        self.install_with_progress(
            &composer_adapter()?,
            TrackSelector::Track(composer_track()?),
            client,
            progress,
        )
    }

    pub fn install_composer_with_php_pair(
        &self,
        php_selector: TrackSelector,
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> ManagedResourceCommandResult<ComposerWithPhpPairInstall> {
        self.install_composer_with_php_pair_and_progress(php_selector, client, &NoDownloadProgress)
    }

    pub fn install_composer_with_php_pair_and_progress(
        &self,
        php_selector: TrackSelector,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ComposerWithPhpPairInstall> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        let composer = composer_adapter()?;
        registry::resolve_canonical(php.resource_name().as_str())?;
        registry::resolve_canonical(frankenphp.resource_name().as_str())?;
        registry::resolve_canonical(composer.resource_name().as_str())?;

        let refresh = self.refresh_manifest(client, progress, false)?;
        let manifest = refresh.manifest();
        let php_track = manifest
            .resolve_track(php.resource_name(), php_selector)?
            .clone();
        let composer_track = composer_track()?;
        let php_selections = manifest.select_php_pair(&php_track, self.target_platform)?;
        let composer_selection = manifest.select_latest(
            composer.resource_name(),
            &composer_track,
            self.target_platform,
        )?;

        let context = ArtifactInstallContext {
            manifest_source: refresh.source(),
            client,
            progress,
        };
        let mut php_pair = self.prepare_php_pair_install_with_progress(
            &php,
            &frankenphp,
            php_selections,
            context,
        )?;
        let mut composer =
            match self.prepare_selected_install(&composer, composer_selection, context) {
                Ok(install) => install,
                Err(error) => return Err(self.rollback_php_pair_after_error(&php_pair, error)),
            };
        if let Err(error) = self.record_composer_with_php_pair_install(&mut php_pair, &mut composer)
        {
            let error = self.rollback_after_error(&[&composer], error);

            return Err(self.rollback_php_pair_after_error(&php_pair, error));
        }

        Ok(ComposerWithPhpPairInstall { php_pair, composer })
    }

    pub fn update_composer(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        self.update_composer_with_progress(client, &NoDownloadProgress)
    }

    pub fn update_composer_with_progress(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        let composer = composer_adapter()?;
        let track = composer_track()?;
        let installed_tracks = self.list(Some(composer.resource_name()))?;
        let mut installs = Vec::new();
        let Some(installed) = installed_tracks
            .iter()
            .find(|record| record.track() == &track)
        else {
            return Ok(ManagedResourceUpdate::default());
        };
        self.validate_installed_track(installed)?;

        let refresh = self.refresh_manifest(client, progress, true)?;
        installs.push(self.install_track(
            &composer,
            track,
            refresh.manifest(),
            refresh.source(),
            client,
            progress,
        )?);

        Ok(ManagedResourceUpdate {
            installs,
            ..Default::default()
        })
    }

    pub fn update_all_installed_from_manifest_prefetched_with_progress(
        &self,
        resource_adapters: &[&dyn ResourceAdapter],
        refresh: &ArtifactManifestRefresh,
        client: &(impl ResourceHttpClient + Sync + ?Sized),
        progress: &(impl DownloadProgress + Sync),
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        validate_resource_adapters(resource_adapters)?;
        let manifest = refresh.manifest();
        let installed_tracks = self.list(None)?;
        let mut plan = Vec::new();
        let mut update = ManagedResourceUpdate::default();
        let mut planning_error = None;
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        let mut php_tracks = BTreeSet::new();
        collect_installed_tracks(&installed_tracks, php.resource_name(), &mut php_tracks);
        collect_installed_tracks(
            &installed_tracks,
            frankenphp.resource_name(),
            &mut php_tracks,
        );

        let php_updates = php_tracks.into_iter().map(|track| {
            let label = format!("php/frankenphp {track}");
            let result = (|| {
                let php_installed =
                    find_installed_track(&installed_tracks, php.resource_name(), &track);
                let frankenphp_installed =
                    find_installed_track(&installed_tracks, frankenphp.resource_name(), &track);
                for installed in [php_installed, frankenphp_installed].into_iter().flatten() {
                    self.validate_installed_track(installed)?;
                }
                let (php_selection, frankenphp_selection) =
                    manifest.select_php_pair(&track, self.target_platform)?;
                let php_needs_update = self.selected_artifact_needs_update(
                    php_selection.artifact(),
                    php_installed,
                    manifest,
                )?;
                let frankenphp_needs_update = self.selected_artifact_needs_update(
                    frankenphp_selection.artifact(),
                    frankenphp_installed,
                    manifest,
                )?;
                if !php_needs_update && !frankenphp_needs_update {
                    return Ok(None);
                }
                let php = self.resolve_selected_artifact(&php, php_selection, refresh.source())?;
                let frankenphp = self.resolve_selected_artifact(
                    &frankenphp,
                    frankenphp_selection,
                    refresh.source(),
                )?;

                Ok(Some(PrefetchedUpdate::PhpPair {
                    php,
                    frankenphp: Box::new(frankenphp),
                }))
            })();
            (label, result)
        });

        let composer = composer_adapter()?;
        let composer_track = composer_track()?;
        let composer_track = &composer_track;
        let composer_name = composer.resource_name();
        let artifact_updates = std::iter::once(&composer as &dyn ResourceAdapter)
            .chain(resource_adapters.iter().copied())
            .flat_map(|adapter| {
                installed_tracks.iter().filter_map(move |installed| {
                    let resource = installed.resource_name();
                    let track = installed.track();
                    (resource == adapter.resource_name()
                        && (resource != composer_name || track == composer_track))
                        .then_some((adapter, installed))
                })
            })
            .map(|(adapter, installed)| {
                let track = installed.track();
                let label = format!("{} {track}", adapter.resource_name());
                let result = (|| {
                    self.validate_installed_track(installed)?;
                    if !self.track_needs_update(adapter, track, Some(installed), manifest)? {
                        return Ok(None);
                    }
                    let resolved =
                        self.resolve_install_artifact(adapter, track.clone(), refresh)?;

                    Ok(Some(PrefetchedUpdate::Artifact { adapter, resolved }))
                })();

                (label, result)
            });

        for (label, result) in php_updates.chain(artifact_updates) {
            match result {
                Ok(Some(planned)) => plan.push(planned),
                Ok(None) => {}
                Err(error) => {
                    if let Some(reason) =
                        self.blocked_update_reason(&error, manifest, &installed_tracks)
                    {
                        update
                            .blocked_tracks
                            .push(format!("{label}: blocked ({reason})"));
                    } else {
                        planning_error = Some(ManagedResourceUpdateFailure::new(label, error));
                        break;
                    }
                }
            }
        }

        let artifacts = unique_prefetched_update_artifacts(&plan);
        let artifact_values = artifacts.values().cloned().collect::<Vec<_>>();
        let download_results = ArtifactDownloader::new(self.paths.downloads())
            .download_many_with_progress(&artifact_values, client, progress);
        let downloads = artifacts
            .into_keys()
            .zip(download_results)
            .collect::<BTreeMap<_, _>>();
        for index in 0..plan.len() {
            let current_download_failures = prefetched_update_failures(&downloads, &plan[index]);
            if !current_download_failures.is_empty() {
                let download_failures = current_download_failures
                    .into_iter()
                    .chain(
                        plan[index + 1..]
                            .iter()
                            .flat_map(|update| prefetched_update_failures(&downloads, update)),
                    )
                    .chain(planning_error.take())
                    .collect();
                return Err(partial_update_error(
                    combined_update_error(download_failures),
                    update,
                ));
            }
            let planned = plan[index].clone();
            let update_label = planned.label();
            let result = match planned {
                PrefetchedUpdate::PhpPair { php, frankenphp } => {
                    match (
                        prefetched_update_download(&downloads, &php),
                        prefetched_update_download(&downloads, &frankenphp),
                    ) {
                        (Ok(php_download), Ok(frankenphp_download)) => self
                            .install_resolved_php_pair_with_progress(
                                php,
                                php_download,
                                *frankenphp,
                                frankenphp_download,
                                progress,
                            )
                            .map(|pair| vec![pair.php, pair.frankenphp]),
                        (Err(error), _) | (_, Err(error)) => Err(error),
                    }
                }
                PrefetchedUpdate::Artifact { adapter, resolved } => {
                    match prefetched_update_download(&downloads, &resolved) {
                        Ok(download) => self
                            .install_resolved_artifact_with_progress(
                                adapter, resolved, download, progress,
                            )
                            .map(|install| vec![install]),
                        Err(error) => Err(error),
                    }
                }
            };
            match result {
                Ok(update_installs) => update.installs.extend(update_installs),
                Err(error) => {
                    let failures =
                        std::iter::once(ManagedResourceUpdateFailure::new(update_label, error))
                            .chain(
                                plan[index + 1..].iter().flat_map(|update| {
                                    prefetched_update_failures(&downloads, update)
                                }),
                            )
                            .chain(planning_error.take())
                            .collect();
                    return Err(partial_update_error(
                        combined_update_error(failures),
                        update,
                    ));
                }
            }
        }
        if let Some(error) = planning_error {
            return Err(partial_update_error(
                combined_update_error(vec![error]),
                update,
            ));
        }

        Ok(update)
    }

    fn blocked_update_reason(
        &self,
        error: &ManagedResourceCommandError,
        manifest: &ArtifactManifest,
        installed_tracks: &[ManagedResourceTrack],
    ) -> Option<String> {
        let ManagedResourceCommandError::Resources(error) = error else {
            return None;
        };
        if !metadata_blocks_update(error) {
            return None;
        }
        let revocation = if let ResourcesError::NoInstallableArtifact {
            resource, track, ..
        } = error
        {
            installed_tracks
                .iter()
                .find(|installed| {
                    installed.resource_name().as_str() == resource
                        && installed.track().as_str() == track
                })
                .and_then(|installed| {
                    manifest
                        .select_artifact(
                            installed.resource_name(),
                            installed.track(),
                            installed.installed_version(),
                            self.target_platform,
                        )
                        .ok()
                        .flatten()
                })
                .and_then(update_revocation_from_current_artifact)
        } else {
            None
        };
        Some(blocked_metadata_reason(error, revocation.as_ref()))
    }

    fn track_needs_update(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        track: &TrackName,
        installed: Option<&ManagedResourceTrack>,
        manifest: &ArtifactManifest,
    ) -> ManagedResourceCommandResult<bool> {
        let selection =
            manifest.select_latest(adapter.resource_name(), track, self.target_platform)?;
        self.selected_artifact_needs_update(selection.artifact(), installed, manifest)
    }

    fn selected_artifact_needs_update(
        &self,
        latest_artifact: &ManifestArtifact,
        installed: Option<&ManagedResourceTrack>,
        manifest: &ArtifactManifest,
    ) -> ManagedResourceCommandResult<bool> {
        let Some(installed) = installed else {
            return Ok(true);
        };

        if latest_artifact.artifact_version() != installed.installed_version() {
            return Ok(true);
        }

        let current_artifact = manifest.select_artifact(
            latest_artifact.resource_name(),
            latest_artifact.track(),
            installed.installed_version(),
            self.target_platform,
        )?;

        Ok(current_artifact.is_some_and(|artifact| artifact.revocation_state().is_revoked()))
    }

    /// Validates that a [`ManagedResourceTrack`] has its recorded release and active pointer.
    pub fn validate_installed_track(
        &self,
        installed: &ManagedResourceTrack,
    ) -> ManagedResourceCommandResult<()> {
        ArtifactInstaller::new(self.paths.resources()).validate_installed_release(
            installed.resource_name(),
            installed.track(),
            installed.installed_version(),
            installed.current_artifact_path(),
        )?;

        Ok(())
    }

    pub fn check_updates(
        &self,
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> ManagedResourceCommandResult<ManagedResourceUpdateCheck> {
        let installed_tracks = self.list(None)?;
        let refresh = ArtifactManifestCache::new(self.paths.downloads())
            .refresh_latest(&self.manifest_url, client);
        let refresh = match refresh {
            Ok(refresh) => refresh,
            Err(ResourcesError::RequiresNewerPv {
                minimum_pv_version,
                current_pv_version,
            }) => {
                return Ok(ManagedResourceUpdateCheck {
                    manifest_warnings: Vec::new(),
                    tracks: installed_tracks
                        .into_iter()
                        .map(|track| {
                            ManagedResourceUpdateCheckTrack::blocked(
                                track,
                                ManagedResourceUpdateBlocker {
                                    minimum_pv_version: minimum_pv_version.clone(),
                                    current_pv_version: current_pv_version.clone(),
                                },
                            )
                        })
                        .collect(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut php_pair_failures = BTreeMap::new();
        let validated_tracks = installed_tracks
            .into_iter()
            .map(|track| {
                let validation = self.validate_installed_track(&track);
                if let Err(error) = &validation
                    && is_php_pair_member(track.resource_name())
                {
                    php_pair_failures.insert(
                        track.track().clone(),
                        format!(
                            "paired {} {} failed validation: {error}",
                            track.resource_name(),
                            track.track()
                        ),
                    );
                }
                (track, validation)
            })
            .collect::<Vec<_>>();
        let tracks = validated_tracks
            .into_iter()
            .map(|(track, validation)| match validation {
                Err(error) => ManagedResourceUpdateCheckTrack::without_candidate(
                    track,
                    ManagedResourceUpdateStatus::Failed,
                    error.to_string(),
                    None,
                ),
                Ok(()) => {
                    let pair_failure = if is_php_pair_member(track.resource_name()) {
                        php_pair_failures.remove(track.track())
                    } else {
                        None
                    };
                    check_installed_track_update(
                        track,
                        refresh.manifest(),
                        self.target_platform,
                        pair_failure,
                    )
                }
            })
            .collect();

        Ok(ManagedResourceUpdateCheck {
            tracks,
            manifest_warnings: refresh.manifest().warnings().to_vec(),
        })
    }

    pub fn uninstall(
        &self,
        resource_name: &ResourceName,
        track: &TrackName,
        options: ManagedResourceUninstallOptions,
    ) -> ManagedResourceCommandResult<ManagedResourceRemovalIntent> {
        validate_uninstall_request(resource_name, track)?;
        let mut database = Database::open(&self.paths)?;
        let records = database.managed_resource_tracks()?;
        validate_uninstall_eligibility(&records, resource_name, track, options)?;

        record_removal_intent(&mut database, resource_name, track, options)
    }

    pub fn uninstall_php_pair(
        &self,
        track: &TrackName,
        options: ManagedResourceUninstallOptions,
    ) -> ManagedResourceCommandResult<PhpPairRemovalIntent> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        validate_uninstall_request(php.resource_name(), track)?;
        validate_uninstall_request(frankenphp.resource_name(), track)?;

        let mut database = Database::open(&self.paths)?;
        let records = database.managed_resource_tracks()?;
        validate_uninstall_eligibility(&records, php.resource_name(), track, options)?;
        validate_uninstall_eligibility(&records, frankenphp.resource_name(), track, options)?;

        database.record_managed_resource_tracks_removal_intent(&[
            ManagedResourceTrackRemovalInput {
                resource_name: php.resource_name().as_str(),
                track: track.as_str(),
                prune: options.prune,
                force: options.force,
            },
            ManagedResourceTrackRemovalInput {
                resource_name: frankenphp.resource_name().as_str(),
                track: track.as_str(),
                prune: options.prune,
                force: options.force,
            },
        ])?;
        let php = ManagedResourceRemovalIntent {
            resource_name: php.resource_name().clone(),
            track: track.clone(),
            prune: options.prune,
            force: options.force,
        };
        let frankenphp = ManagedResourceRemovalIntent {
            resource_name: frankenphp.resource_name().clone(),
            track: track.clone(),
            prune: options.prune,
            force: options.force,
        };

        Ok(PhpPairRemovalIntent { php, frankenphp })
    }

    pub fn uninstall_composer(
        &self,
        options: ManagedResourceUninstallOptions,
    ) -> ManagedResourceCommandResult<ManagedResourceRemovalIntent> {
        let composer = composer_adapter()?;
        let track = composer_track()?;

        self.uninstall(composer.resource_name(), &track, options)
    }

    pub fn list(
        &self,
        resource_name: Option<&ResourceName>,
    ) -> ManagedResourceCommandResult<Vec<ManagedResourceTrack>> {
        if let Some(resource_name) = resource_name {
            registry::resolve_canonical(resource_name.as_str())?;
        }

        let database = Database::open(&self.paths)?;
        let records = database.managed_resource_tracks()?;
        let mut filtered = Vec::new();

        for record in records {
            if let Some(resource_name) = resource_name
                && record.resource_name != resource_name.as_str()
            {
                continue;
            }
            let Some(track) = ManagedResourceTrack::from_state_record(record)? else {
                continue;
            };
            filtered.push(track);
        }

        Ok(filtered)
    }
}

fn start_resource_operation(
    progress: &(impl DownloadProgress + ?Sized),
    operation: ResourceOperation<'_>,
) -> Instant {
    progress.operation_started(operation);

    platform::clock::now()
}

fn report_resource_operation(
    progress: &(impl DownloadProgress + ?Sized),
    operation: ResourceOperation<'_>,
    started_at: Instant,
    outcome: ResourceOperationOutcome<'_>,
) {
    progress.operation_finished(ResourceOperationEvent {
        operation,
        elapsed: platform::clock::elapsed(started_at),
        outcome,
    });
}

impl ManagedResourceInstall {
    fn remove_download(&mut self) {
        if let Some(path) = self.download_path.take()
            && let Some(directory) = path.parent()
            && matches!(state::fs::path_is_directory(directory), Ok(true))
            && matches!(state::fs::path_is_file(&path), Ok(true))
        {
            // Installation has committed. Any leftover can be removed by download expiry.
            let _cleanup = fs::remove_file_if_exists(&path);
        }
    }

    pub fn resource_name(&self) -> &ResourceName {
        &self.resource_name
    }

    pub fn track(&self) -> &TrackName {
        &self.track
    }

    pub fn artifact_version(&self) -> &ArtifactVersion {
        &self.artifact_version
    }

    pub fn current_artifact_path(&self) -> &Utf8Path {
        &self.current_artifact_path
    }

    pub fn manifest_source(&self) -> &ArtifactManifestSource {
        &self.manifest_source
    }

    pub fn downloaded_from_cache(&self) -> bool {
        self.downloaded_from_cache
    }

    pub fn revoked_latest(&self) -> Option<&ManagedResourceRevokedLatest> {
        self.revoked_latest.as_ref()
    }
}

impl ManagedResourceInstallArtifact {
    pub fn artifact(&self) -> &ManifestArtifact {
        &self.artifact
    }

    pub fn download_required(&self) -> bool {
        self.download_required
    }

    pub fn target_platform(&self) -> TargetPlatform {
        self.target_platform
    }
}

impl ManagedResourceRevokedLatest {
    pub fn artifact_version(&self) -> &ArtifactVersion {
        &self.artifact_version
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl ManagedResourceUpdate {
    pub fn installs(&self) -> &[ManagedResourceInstall] {
        &self.installs
    }

    pub fn blocked_tracks(&self) -> &[String] {
        &self.blocked_tracks
    }

    pub fn rollback_caddy(&self, paths: &PvPaths) -> ManagedResourceCommandResult<bool> {
        let Some(install) = self
            .installs
            .iter()
            .find(|install| install.resource_name.as_str() == "caddy")
        else {
            return Ok(false);
        };
        let Some(previous_release) = install.artifact_install.previous_release() else {
            return Ok(false);
        };
        let Some(releases_dir) = install.current_artifact_path.parent() else {
            return Err(ResourcesError::InvalidArtifactLayout {
                resource: install.resource_name.as_str().to_string(),
                reason: format!(
                    "installed artifact path `{}` has no release directory",
                    install.current_artifact_path
                ),
            }
            .into());
        };
        let previous_artifact_path = releases_dir.join(previous_release);

        let installer = ArtifactInstaller::new(paths.resources());
        installer.switch_to_previous_release(&install.artifact_install)?;
        let record_previous_release = || -> ManagedResourceCommandResult<()> {
            let mut database = Database::open(paths)?;
            database.record_managed_resource_track_installed(
                install.resource_name.as_str(),
                install.track.as_str(),
                previous_release,
                &previous_artifact_path,
            )?;

            Ok(())
        };
        if let Err(original_error) = record_previous_release() {
            if let Err(rollback_error) =
                installer.switch_to_installed_release(&install.artifact_install)
            {
                return Err(ManagedResourceCommandError::RollbackFailed {
                    original_error: Box::new(original_error),
                    rollback_error,
                });
            }

            return Err(original_error);
        }

        Ok(true)
    }
}

fn partial_update_error(
    error: ManagedResourceCommandError,
    update: ManagedResourceUpdate,
) -> ManagedResourceCommandError {
    if update.installs.is_empty() && update.blocked_tracks.is_empty() {
        return error;
    }

    ManagedResourceCommandError::PartialUpdate {
        source: Box::new(error),
        update,
    }
}

impl ManagedResourceUpdateCheck {
    pub fn manifest_warnings(&self) -> &[String] {
        &self.manifest_warnings
    }

    pub fn tracks(&self) -> &[ManagedResourceUpdateCheckTrack] {
        &self.tracks
    }
}

impl ManagedResourceUpdateCheckTrack {
    fn blocked(track: ManagedResourceTrack, blocked_by: ManagedResourceUpdateBlocker) -> Self {
        Self {
            status: ManagedResourceUpdateStatus::Blocked,
            resource_name: track.resource_name,
            track: track.track,
            current_artifact_version: track.installed_version,
            current_artifact_path: track.current_artifact_path,
            latest_artifact_version: None,
            current_revocation: None,
            latest_revocation: None,
            blocked_by: Some(blocked_by),
            reason: None,
        }
    }

    fn without_candidate(
        track: ManagedResourceTrack,
        status: ManagedResourceUpdateStatus,
        reason: String,
        current_revocation: Option<ManagedResourceUpdateRevocation>,
    ) -> Self {
        Self {
            status,
            resource_name: track.resource_name,
            track: track.track,
            current_artifact_version: track.installed_version,
            current_artifact_path: track.current_artifact_path,
            latest_artifact_version: None,
            current_revocation,
            latest_revocation: None,
            blocked_by: None,
            reason: Some(reason),
        }
    }

    fn blocked_with_reason(
        track: ManagedResourceTrack,
        reason: String,
        current_revocation: Option<ManagedResourceUpdateRevocation>,
    ) -> Self {
        let status = if current_revocation.is_some() {
            ManagedResourceUpdateStatus::Revoked
        } else {
            ManagedResourceUpdateStatus::Blocked
        };
        Self::without_candidate(track, status, reason, current_revocation)
    }

    pub fn status(&self) -> ManagedResourceUpdateStatus {
        self.status
    }

    pub fn resource_name(&self) -> &ResourceName {
        &self.resource_name
    }

    pub fn track(&self) -> &TrackName {
        &self.track
    }

    pub fn current_artifact_version(&self) -> &ArtifactVersion {
        &self.current_artifact_version
    }

    pub fn current_artifact_path(&self) -> &Utf8Path {
        &self.current_artifact_path
    }

    pub fn latest_artifact_version(&self) -> Option<&ArtifactVersion> {
        self.latest_artifact_version.as_ref()
    }

    pub fn current_revocation(&self) -> Option<&ManagedResourceUpdateRevocation> {
        self.current_revocation.as_ref()
    }

    pub fn latest_revocation(&self) -> Option<&ManagedResourceUpdateRevocation> {
        self.latest_revocation.as_ref()
    }

    pub fn blocked_by(&self) -> Option<&ManagedResourceUpdateBlocker> {
        self.blocked_by.as_ref()
    }

    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
}

impl ManagedResourceUpdateRevocation {
    pub fn artifact_version(&self) -> &ArtifactVersion {
        &self.artifact_version
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl ManagedResourceUpdateBlocker {
    pub fn minimum_pv_version(&self) -> &str {
        &self.minimum_pv_version
    }

    pub fn current_pv_version(&self) -> &str {
        &self.current_pv_version
    }
}

impl std::fmt::Display for ManagedResourceUpdateBlocker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "requires PV {}, current PV {}",
            self.minimum_pv_version, self.current_pv_version
        )
    }
}

impl PhpPairInstall {
    pub fn php(&self) -> &ManagedResourceInstall {
        &self.php
    }

    pub fn frankenphp(&self) -> &ManagedResourceInstall {
        &self.frankenphp
    }
}

impl ComposerWithPhpPairInstall {
    pub fn php_pair(&self) -> &PhpPairInstall {
        &self.php_pair
    }

    pub fn composer(&self) -> &ManagedResourceInstall {
        &self.composer
    }
}

impl PhpPairUpdate {
    pub fn installs(&self) -> &[ManagedResourceInstall] {
        &self.installs
    }
}

impl PhpPairRemovalIntent {
    pub fn php(&self) -> &ManagedResourceRemovalIntent {
        &self.php
    }

    pub fn frankenphp(&self) -> &ManagedResourceRemovalIntent {
        &self.frankenphp
    }
}

impl ManagedResourceRemovalIntent {
    pub fn resource_name(&self) -> &ResourceName {
        &self.resource_name
    }

    pub fn track(&self) -> &TrackName {
        &self.track
    }

    pub fn prune(&self) -> bool {
        self.prune
    }

    pub fn force(&self) -> bool {
        self.force
    }
}

impl ManagedResourceUninstallOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn prune(mut self, prune: bool) -> Self {
        self.prune = prune;
        self
    }

    pub fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    pub fn should_prune(self) -> bool {
        self.prune
    }

    pub fn should_force(self) -> bool {
        self.force
    }
}

impl ManagedResourceTrack {
    fn from_state_record(
        record: ManagedResourceTrackRecord,
    ) -> ManagedResourceCommandResult<Option<Self>> {
        if record.desired_state != ManagedResourceDesiredState::Installed {
            return Ok(None);
        }
        let (Some(installed_version), Some(current_artifact_path)) =
            (record.installed_version, record.current_artifact_path)
        else {
            return Ok(None);
        };

        Ok(Some(Self {
            resource_name: ResourceName::new(record.resource_name)?,
            track: TrackName::new(record.track)?,
            installed_version: ArtifactVersion::new(installed_version)?,
            current_artifact_path,
            usage_count: record.usage_count,
        }))
    }

    pub fn resource_name(&self) -> &ResourceName {
        &self.resource_name
    }

    pub fn track(&self) -> &TrackName {
        &self.track
    }

    pub fn installed_version(&self) -> &ArtifactVersion {
        &self.installed_version
    }

    pub fn current_artifact_path(&self) -> &Utf8Path {
        &self.current_artifact_path
    }

    pub fn usage_count(&self) -> i64 {
        self.usage_count
    }
}

fn validate_uninstall_request(
    resource_name: &ResourceName,
    track: &TrackName,
) -> ManagedResourceCommandResult<()> {
    registry::resolve_canonical(resource_name.as_str())?;
    if TrackSelector::is_reserved_alias(track.as_str()) {
        return Err(ResourcesError::ReservedTrackName {
            name: track.as_str().to_string(),
        }
        .into());
    }

    Ok(())
}

fn collect_installed_tracks(
    installed_tracks: &[ManagedResourceTrack],
    resource_name: &ResourceName,
    tracks: &mut BTreeSet<TrackName>,
) {
    for installed in installed_tracks
        .iter()
        .filter(|track| track.resource_name() == resource_name)
    {
        tracks.insert(installed.track().clone());
    }
}

fn find_installed_track<'a>(
    installed_tracks: &'a [ManagedResourceTrack],
    resource_name: &ResourceName,
    track: &TrackName,
) -> Option<&'a ManagedResourceTrack> {
    installed_tracks
        .iter()
        .find(|installed| installed.resource_name() == resource_name && installed.track() == track)
}

fn validate_uninstall_eligibility(
    records: &[ManagedResourceTrackRecord],
    resource_name: &ResourceName,
    track: &TrackName,
    options: ManagedResourceUninstallOptions,
) -> ManagedResourceCommandResult<()> {
    let Some(installed_track) = records
        .iter()
        .find(|record| {
            record.resource_name == resource_name.as_str() && record.track == track.as_str()
        })
        .filter(|record| {
            record.desired_state == ManagedResourceDesiredState::Installed
                && record.installed_version.is_some()
                && record.current_artifact_path.is_some()
        })
    else {
        return Err(ManagedResourceCommandError::TrackNotInstalled {
            resource: resource_name.as_str().to_string(),
            track: track.as_str().to_string(),
        });
    };

    if installed_track.usage_count > 0 && !options.force {
        return Err(ManagedResourceCommandError::TrackInUse {
            resource: resource_name.as_str().to_string(),
            track: track.as_str().to_string(),
            usage_count: installed_track.usage_count,
        });
    }

    Ok(())
}

fn record_removal_intent(
    database: &mut Database,
    resource_name: &ResourceName,
    track: &TrackName,
    options: ManagedResourceUninstallOptions,
) -> ManagedResourceCommandResult<ManagedResourceRemovalIntent> {
    // Uninstall records intent. Daemon reconciliation owns runtime stops,
    // artifact removal, mutable data pruning, and installed metadata cleanup.
    database.record_managed_resource_track_removal_intent(
        resource_name.as_str(),
        track.as_str(),
        options.prune,
        options.force,
    )?;

    Ok(ManagedResourceRemovalIntent {
        resource_name: resource_name.clone(),
        track: track.clone(),
        prune: options.prune,
        force: options.force,
    })
}

fn metadata_blocks_update(error: &ResourcesError) -> bool {
    matches!(
        error,
        ResourcesError::ResourceNotInManifest { .. }
            | ResourcesError::TrackNotFound { .. }
            | ResourcesError::NoInstallableArtifact { .. }
            | ResourcesError::NoInstallablePhpPair { .. }
            | ResourcesError::ArtifactRequiresNewerPv { .. }
    )
}

fn blocked_metadata_reason(
    error: &ResourcesError,
    revocation: Option<&ManagedResourceUpdateRevocation>,
) -> String {
    match revocation {
        Some(revocation) => format!(
            "{error}; installed {} revoked: {}",
            revocation.artifact_version, revocation.reason
        ),
        None => error.to_string(),
    }
}

fn is_php_pair_member(resource: &ResourceName) -> bool {
    matches!(resource.as_str(), "php" | "frankenphp")
}

fn check_installed_track_update(
    track: ManagedResourceTrack,
    manifest: &ArtifactManifest,
    target_platform: TargetPlatform,
    pair_failure: Option<String>,
) -> ManagedResourceUpdateCheckTrack {
    let is_php_pair = is_php_pair_member(track.resource_name());
    let current_artifact = manifest.select_artifact(
        track.resource_name(),
        track.track(),
        track.installed_version(),
        target_platform,
    );
    let current_revocation = match current_artifact {
        Ok(Some(artifact)) => update_revocation_from_current_artifact(artifact),
        Ok(None) => None,
        Err(error) if is_php_pair && metadata_blocks_update(&error) => None,
        Err(error) if metadata_blocks_update(&error) => {
            return ManagedResourceUpdateCheckTrack::without_candidate(
                track,
                ManagedResourceUpdateStatus::Blocked,
                error.to_string(),
                None,
            );
        }
        Err(error) => {
            return ManagedResourceUpdateCheckTrack::without_candidate(
                track,
                ManagedResourceUpdateStatus::Unavailable,
                format!("artifact lookup failed: {error}"),
                None,
            );
        }
    };

    if let Some(reason) = pair_failure {
        return ManagedResourceUpdateCheckTrack::blocked_with_reason(
            track,
            reason,
            current_revocation,
        );
    }

    let selection = match track.resource_name().as_str() {
        "php" => manifest
            .select_php_pair(track.track(), target_platform)
            .map(|(php, _)| php),
        "frankenphp" => manifest
            .select_php_pair(track.track(), target_platform)
            .map(|(_, frankenphp)| frankenphp),
        _ => manifest.select_latest(track.resource_name(), track.track(), target_platform),
    };
    let selection = match selection {
        Ok(selection) => selection,
        Err(ResourcesError::ArtifactRequiresNewerPv {
            minimum_pv_version,
            current_pv_version,
        }) if current_revocation.is_none() => {
            return ManagedResourceUpdateCheckTrack::blocked(
                track,
                ManagedResourceUpdateBlocker {
                    minimum_pv_version,
                    current_pv_version,
                },
            );
        }
        Err(error) if metadata_blocks_update(&error) => {
            return ManagedResourceUpdateCheckTrack::blocked_with_reason(
                track,
                error.to_string(),
                current_revocation,
            );
        }
        Err(error) => {
            if current_revocation.is_some() {
                return ManagedResourceUpdateCheckTrack {
                    status: ManagedResourceUpdateStatus::Revoked,
                    resource_name: track.resource_name,
                    track: track.track,
                    current_artifact_version: track.installed_version,
                    current_artifact_path: track.current_artifact_path,
                    latest_artifact_version: None,
                    current_revocation,
                    latest_revocation: None,
                    blocked_by: None,
                    reason: None,
                };
            }
            return ManagedResourceUpdateCheckTrack::without_candidate(
                track,
                ManagedResourceUpdateStatus::Unavailable,
                error.to_string(),
                None,
            );
        }
    };
    let latest_artifact = selection.artifact();
    let latest_revocation = selection
        .revoked_latest()
        .map(update_revocation_from_artifact);
    let status = if current_revocation.is_some() {
        ManagedResourceUpdateStatus::Revoked
    } else if latest_artifact.artifact_version() != track.installed_version() {
        ManagedResourceUpdateStatus::UpdateAvailable
    } else {
        ManagedResourceUpdateStatus::Current
    };

    ManagedResourceUpdateCheckTrack {
        status,
        resource_name: track.resource_name,
        track: track.track,
        current_artifact_version: track.installed_version,
        current_artifact_path: track.current_artifact_path,
        latest_artifact_version: Some(latest_artifact.artifact_version().clone()),
        current_revocation,
        latest_revocation,
        blocked_by: None,
        reason: None,
    }
}

fn update_revocation_from_current_artifact(
    artifact: &ManifestArtifactMetadata,
) -> Option<ManagedResourceUpdateRevocation> {
    if !artifact.revocation_state().is_revoked() {
        return None;
    }

    Some(ManagedResourceUpdateRevocation {
        artifact_version: artifact.artifact_version().clone(),
        reason: artifact
            .revocation_state()
            .reason()
            .unwrap_or_default()
            .to_string(),
    })
}

fn update_revocation_from_artifact(
    artifact: &ManifestArtifactMetadata,
) -> ManagedResourceUpdateRevocation {
    ManagedResourceUpdateRevocation {
        artifact_version: artifact.artifact_version().clone(),
        reason: artifact
            .revocation_state()
            .reason()
            .unwrap_or_default()
            .to_string(),
    }
}

fn revoked_fallback_from_artifact(
    artifact: &ManifestArtifactMetadata,
) -> ManagedResourceRevokedLatest {
    ManagedResourceRevokedLatest {
        artifact_version: artifact.artifact_version().clone(),
        reason: artifact
            .revocation_state()
            .reason()
            .unwrap_or_default()
            .to_string(),
    }
}

fn validate_resolved_install_artifact(
    commands: &ManagedResourceCommands,
    adapter: &(impl ResourceAdapter + ?Sized),
    resolved: &ManagedResourceInstallArtifact,
) -> ManagedResourceCommandResult<()> {
    registry::resolve_canonical(adapter.resource_name().as_str())?;
    if resolved.target_platform != commands.target_platform {
        return Err(ResourcesError::InvalidArtifactLayout {
            resource: adapter.resource_name().as_str().to_string(),
            reason: format!(
                "artifact was resolved for {}, not {}",
                resolved.target_platform, commands.target_platform
            ),
        }
        .into());
    }
    validate_artifact_matches_request(
        adapter.resource_name(),
        resolved.artifact.track(),
        &resolved.artifact,
    )?;

    Ok(())
}

fn validate_prefetched_install(
    commands: &ManagedResourceCommands,
    adapter: &(impl ResourceAdapter + ?Sized),
    resolved: &ManagedResourceInstallArtifact,
    download: Option<&ArtifactDownload>,
) -> ManagedResourceCommandResult<()> {
    validate_resolved_install_artifact(commands, adapter, resolved)?;
    if !resolved.download_required() {
        return Ok(());
    }
    let download = download.ok_or_else(|| ResourcesError::MissingArtifactDownload {
        resource: resolved.artifact.resource_name().as_str().to_string(),
        artifact_version: resolved.artifact.artifact_version().as_str().to_string(),
    })?;
    download.validate_for(&resolved.artifact)?;

    Ok(())
}

fn validate_resource_adapters(
    resource_adapters: &[&dyn ResourceAdapter],
) -> ManagedResourceCommandResult<()> {
    for adapter in resource_adapters {
        registry::resolve_canonical(adapter.resource_name().as_str())?;
    }

    Ok(())
}

fn unique_prefetched_update_artifacts(
    plan: &[PrefetchedUpdate<'_>],
) -> BTreeMap<ArtifactDownloadKey, ManifestArtifact> {
    let mut artifacts = BTreeMap::new();
    for update in plan {
        match update {
            PrefetchedUpdate::PhpPair { php, frankenphp } => {
                insert_required_update_artifact(&mut artifacts, php);
                insert_required_update_artifact(&mut artifacts, frankenphp);
            }
            PrefetchedUpdate::Artifact { resolved, .. } => {
                insert_required_update_artifact(&mut artifacts, resolved);
            }
        }
    }

    artifacts
}

fn insert_required_update_artifact(
    artifacts: &mut BTreeMap<ArtifactDownloadKey, ManifestArtifact>,
    resolved: &ManagedResourceInstallArtifact,
) {
    if !resolved.download_required() {
        return;
    }
    artifacts
        .entry(artifact_download_key(resolved.artifact()))
        .or_insert_with(|| resolved.artifact().clone());
}

fn artifact_download_key(artifact: &ManifestArtifact) -> ArtifactDownloadKey {
    (
        artifact.resource_name().as_str().to_string(),
        artifact.artifact_version().as_str().to_string(),
        artifact.sha256().as_str().to_string(),
    )
}

fn prefetched_update_download<'download>(
    downloads: &'download BTreeMap<ArtifactDownloadKey, crate::Result<ArtifactDownload>>,
    resolved: &ManagedResourceInstallArtifact,
) -> ManagedResourceCommandResult<Option<&'download ArtifactDownload>> {
    if !resolved.download_required() {
        return Ok(None);
    }
    let artifact = resolved.artifact();
    downloads
        .get(&artifact_download_key(artifact))
        .ok_or_else(|| ResourcesError::MissingArtifactDownload {
            resource: artifact.resource_name().as_str().to_string(),
            artifact_version: artifact.artifact_version().as_str().to_string(),
        })?
        .as_ref()
        .map(Some)
        .map_err(|error| error.clone().into())
}

fn prefetched_update_failures(
    downloads: &BTreeMap<ArtifactDownloadKey, crate::Result<ArtifactDownload>>,
    update: &PrefetchedUpdate<'_>,
) -> Vec<ManagedResourceUpdateFailure> {
    let mut failures = Vec::new();
    match update {
        PrefetchedUpdate::PhpPair { php, frankenphp } => {
            for (resource_name, resolved) in [("php", php), ("frankenphp", frankenphp)] {
                if let Err(error) = prefetched_update_download(downloads, resolved) {
                    failures.push(ManagedResourceUpdateFailure::new(
                        format!("{resource_name} {}", resolved.artifact().track()),
                        error,
                    ));
                }
            }
        }
        PrefetchedUpdate::Artifact { resolved, .. } => {
            if let Err(error) = prefetched_update_download(downloads, resolved) {
                failures.push(ManagedResourceUpdateFailure::new(update.label(), error));
            }
        }
    }

    failures
}

fn combined_update_error(
    mut failures: Vec<ManagedResourceUpdateFailure>,
) -> ManagedResourceCommandError {
    if failures.len() == 1 {
        return *failures.remove(0).error;
    }

    ManagedResourceCommandError::UpdateFailures { failures }
}

fn format_update_failures(failures: &[ManagedResourceUpdateFailure]) -> String {
    failures
        .iter()
        .map(|failure| format!("{}: {}", failure.label, failure.error))
        .collect::<Vec<_>>()
        .join("; ")
}

fn composer_track() -> ManagedResourceCommandResult<TrackName> {
    Ok(TrackName::new("2")?)
}
