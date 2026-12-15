use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use state::{
    Database, ManagedResourceDesiredState, ManagedResourceTrackInstallInput,
    ManagedResourceTrackRecord, PvPaths, ResourceTrack, StateError,
};
use thiserror::Error;

use crate::download::ArtifactDownloadKey;
use crate::http::ResourceHttpClient;
use crate::registry;
use crate::runtime::{composer_adapter, frankenphp_adapter, php_adapter};
use crate::{
    ArtifactDownload, ArtifactDownloader, ArtifactInstall, ArtifactInstaller, ArtifactManifest,
    ArtifactManifestCache, ArtifactManifestRefresh, ArtifactManifestSource, ArtifactVersion,
    DownloadProgress, ManifestArtifact, ManifestArtifactMetadata, ManifestPolicy,
    ManifestSelection, NoDownloadProgress, ResourceAdapter, ResourceName, ResourceOperation,
    ResourceOperationEvent, ResourceOperationOutcome, ResourcesError, TargetPlatform, TrackName,
    TrackSelector,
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
    pub target_platform: TargetPlatform,
}

struct DirectInstall<'a> {
    manifest: ArtifactManifest,
    source: ArtifactManifestSource,
    client: &'a dyn ResourceHttpClient,
    progress: &'a dyn DownloadProgress,
}

enum InstallSource<'a> {
    Direct(&'a dyn ResourceHttpClient),
    Prefetched(Option<&'a ArtifactDownload>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceInstall {
    pub manifest_source: ArtifactManifestSource,
    pub revoked_latest: Option<ManagedResourceUpdateRevocation>,
    pub downloaded_from_cache: bool,
    download_path: Option<Utf8PathBuf>,
    artifact_install: ArtifactInstall,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ManagedResourceUpdate {
    pub installs: Vec<ManagedResourceInstall>,
    pub blocked_tracks: Vec<String>,
}

/// A single selection or an inseparable PHP pair from one manifest and target.
pub struct ResolvedInstall<'a> {
    target_platform: TargetPlatform,
    manifest_source: &'a ArtifactManifestSource,
    kind: InstallKind<'a>,
}

enum InstallKind<'a> {
    Artifact(&'a ResourceAdapter, PlannedArtifact<'a>),
    PhpPair([PlannedArtifact<'a>; 2]),
}

struct PlannedArtifact<'a> {
    selection: ManifestSelection<'a>,
    download_required: bool,
}

impl<'a> ResolvedInstall<'a> {
    fn artifacts(&self) -> &[PlannedArtifact<'a>] {
        match &self.kind {
            InstallKind::Artifact(_, artifact) => std::slice::from_ref(artifact),
            InstallKind::PhpPair(pair) => pair,
        }
    }

    fn label(&self) -> String {
        match &self.kind {
            InstallKind::PhpPair([php, _]) => {
                format!("php/frankenphp {}", php.selection.artifact.track())
            }
            InstallKind::Artifact(adapter, resolved) => format!(
                "{} {}",
                adapter.resource_name(),
                resolved.selection.artifact.track()
            ),
        }
    }
}

#[derive(Debug)]
pub struct ManagedResourceUpdateFailure {
    pub label: String,
    pub error: Box<ManagedResourceCommandError>,
}

impl ManagedResourceUpdateFailure {
    fn new(label: String, error: ManagedResourceCommandError) -> Self {
        Self {
            label,
            error: Box::new(error),
        }
    }
}

pub struct InstallBatch<'a> {
    commands: &'a ManagedResourceCommands,
    downloads: BTreeMap<ArtifactDownloadKey<'a>, crate::Result<ArtifactDownload>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceUpdateCheck {
    pub tracks: Vec<ManagedResourceUpdateCheckTrack>,
    pub manifest_warnings: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedResourceUpdateCheckTrack {
    pub status: ManagedResourceUpdateStatus,
    pub resource: String,
    pub track: String,
    pub current_artifact_version: String,
    pub current_artifact_path: String,
    pub latest_artifact_version: Option<String>,
    pub current_revocation: Option<ManagedResourceUpdateRevocation>,
    pub latest_revocation: Option<ManagedResourceUpdateRevocation>,
    pub blocked_by: Option<ManagedResourceUpdateBlocker>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedResourceUpdateRevocation {
    pub artifact_version: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedResourceUpdateBlocker {
    pub minimum_pv_version: String,
    pub current_pv_version: String,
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

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedResourceUpdateStatus {
    Current,
    UpdateAvailable,
    Blocked,
    Failed,
    Revoked,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhpPairInstall {
    pub php: ManagedResourceInstall,
    pub frankenphp: ManagedResourceInstall,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposerWithPhpPairInstall {
    pub php_pair: PhpPairInstall,
    pub composer: ManagedResourceInstall,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ManagedResourceUninstallOptions {
    pub prune: bool,
    pub force: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceTrack {
    pub resource_name: ResourceName,
    pub track: TrackName,
    pub installed_version: ArtifactVersion,
    pub current_artifact_path: Utf8PathBuf,
    pub usage_count: i64,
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

    pub fn manifest_snapshot(
        &self,
        policy: ManifestPolicy,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> crate::Result<ArtifactManifestRefresh> {
        let started_at = start_resource_operation(progress, ResourceOperation::Manifest);
        let cache = ArtifactManifestCache::new(self.paths.downloads());
        let result = cache.refresh(policy, &self.manifest_url, client);

        if let Ok(refresh) = &result {
            for warning in refresh.manifest.warnings() {
                progress.manifest_warning(warning);
            }
        }
        let outcome = match &result {
            Ok(refresh) => match &refresh.source {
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

    pub fn resolve_install_artifact<'a>(
        &self,
        adapter: &'a ResourceAdapter,
        track: &TrackName,
        refresh: &'a ArtifactManifestRefresh,
    ) -> ManagedResourceCommandResult<ResolvedInstall<'a>> {
        let selection =
            refresh
                .manifest
                .select_latest(adapter.resource_name(), track, self.target_platform)?;
        self.plan_artifact(adapter, selection, &refresh.source)
    }

    pub fn resolve_install_php_pair<'a>(
        &self,
        track: &TrackName,
        refresh: &'a ArtifactManifestRefresh,
    ) -> ManagedResourceCommandResult<ResolvedInstall<'a>> {
        let selections = refresh
            .manifest
            .select_php_pair(track, self.target_platform)?;
        self.plan_php_pair(selections, &refresh.source)
    }

    fn plan_artifact<'a>(
        &self,
        adapter: &'a ResourceAdapter,
        selection: ManifestSelection<'a>,
        manifest_source: &'a ArtifactManifestSource,
    ) -> ManagedResourceCommandResult<ResolvedInstall<'a>> {
        Ok(ResolvedInstall {
            target_platform: self.target_platform,
            manifest_source,
            kind: InstallKind::Artifact(adapter, self.preflight(adapter, selection)?),
        })
    }

    fn plan_php_pair<'a>(
        &self,
        (php, frankenphp): (ManifestSelection<'a>, ManifestSelection<'a>),
        manifest_source: &'a ArtifactManifestSource,
    ) -> ManagedResourceCommandResult<ResolvedInstall<'a>> {
        Ok(ResolvedInstall {
            target_platform: self.target_platform,
            manifest_source,
            kind: InstallKind::PhpPair([
                self.preflight(&php_adapter()?, php)?,
                self.preflight(&frankenphp_adapter()?, frankenphp)?,
            ]),
        })
    }

    fn preflight<'a>(
        &self,
        adapter: &ResourceAdapter,
        selection: ManifestSelection<'a>,
    ) -> ManagedResourceCommandResult<PlannedArtifact<'a>> {
        let artifact = selection.artifact;
        let download_required = !ArtifactInstaller::new(self.paths.resources())
            .has_valid_existing_release(adapter, artifact.track(), artifact)?;
        Ok(PlannedArtifact {
            selection,
            download_required,
        })
    }

    pub fn install(
        &self,
        adapter: &ResourceAdapter,
        selector: TrackSelector,
        client: &dyn ResourceHttpClient,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        self.install_with_progress(adapter, selector, client, &NoDownloadProgress)
    }

    fn direct_install<'a>(
        &self,
        policy: ManifestPolicy,
        client: &'a dyn ResourceHttpClient,
        progress: &'a impl DownloadProgress,
    ) -> crate::Result<DirectInstall<'a>> {
        let ArtifactManifestRefresh { manifest, source } =
            self.manifest_snapshot(policy, client, progress)?;
        Ok(DirectInstall {
            manifest,
            source,
            client,
            progress,
        })
    }

    pub fn install_with_progress(
        &self,
        adapter: &ResourceAdapter,
        selector: TrackSelector,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        let context = self.direct_install(ManifestPolicy::AllowCached, client, progress)?;
        let manifest = &context.manifest;
        let track = manifest.resolve_track(adapter.resource_name(), selector)?;

        self.install_track(adapter, track, &context)
    }

    pub fn install_php_pair(
        &self,
        selector: TrackSelector,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;

        let context = self.direct_install(ManifestPolicy::AllowCached, client, progress)?;
        let manifest = &context.manifest;
        let track = manifest.resolve_track(php.resource_name(), selector)?;
        let selections = manifest.select_php_pair(track, self.target_platform)?;

        let pair = self.prepare_php_pair(&php, &frankenphp, selections, &context)?;
        self.commit_php_pair(pair, None)
    }

    fn install_track(
        &self,
        adapter: &ResourceAdapter,
        track: &TrackName,
        context: &DirectInstall<'_>,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        let selection =
            context
                .manifest
                .select_latest(adapter.resource_name(), track, self.target_platform)?;
        // Direct installs persist desired state before fetching, so reconciliation can retry.
        let mut database = Database::open(&self.paths)?;
        database.record_managed_resource_track_desired(
            adapter.resource_name().as_str(),
            track.as_str(),
            ManagedResourceDesiredState::Installed,
        )?;

        let install = self.prepare_selected_install(adapter, selection, context)?;
        self.record_install(&mut database, install)
    }

    fn record_install(
        &self,
        database: &mut Database,
        mut install: ManagedResourceInstall,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        database
            .record_managed_resource_track_installed(
                install.resource_name().as_str(),
                install.track().as_str(),
                install.artifact_version().as_str(),
                install.current_artifact_path(),
            )
            .map_err(|error| Self::rollback_after_error(&[&install], error.into()))?;
        install.remove_download();
        Ok(install)
    }

    fn prepare_selected_install(
        &self,
        adapter: &ResourceAdapter,
        selection: ManifestSelection<'_>,
        context: &DirectInstall<'_>,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        self.prepare_artifact(
            adapter,
            selection,
            &context.source,
            InstallSource::Direct(context.client),
            context.progress,
        )
    }

    fn prepare_artifact(
        &self,
        adapter: &ResourceAdapter,
        selection: ManifestSelection<'_>,
        manifest_source: &ArtifactManifestSource,
        source: InstallSource<'_>,
        progress: &dyn DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        let artifact = selection.artifact;
        let track = artifact.track();
        if adapter.resource_name().as_str() == "postgres" {
            crate::ensure_postgres_user_config(&self.paths, track.as_str())?;
        }
        // A prefetched file still needs cleaning up if another install won the race.
        let mut download_path = match source {
            InstallSource::Prefetched(Some(download)) => Some(download.path().to_path_buf()),
            _ => None,
        };
        let installer = ArtifactInstaller::new(self.paths.resources());
        let operation = ResourceOperation::Install(artifact);
        let mut started = start_resource_operation(progress, operation);
        let result = match installer.try_install(adapter, track, artifact, None) {
            Ok(Some(install)) => Ok((install, false)),
            Ok(None) => {
                let fetched;
                let download = match source {
                    InstallSource::Direct(client) => {
                        // Report the missing release before opening the download progress phase.
                        report_resource_operation(
                            progress,
                            operation,
                            started,
                            ResourceOperationOutcome::Skipped,
                        );
                        fetched = ArtifactDownloader::new(self.paths.downloads())
                            .download_with_progress(artifact, client, progress)?;
                        download_path = Some(fetched.path().to_path_buf());
                        started = start_resource_operation(progress, operation);
                        Some(&fetched)
                    }
                    InstallSource::Prefetched(download) => download,
                };
                download
                    .ok_or_else(|| missing_download(artifact))
                    .and_then(|download| {
                        installer
                            .install(adapter, track, artifact, download.install_path())
                            .map(|install| (install, download.is_from_cache()))
                    })
            }
            Err(error) => Err(error),
        };
        report_resource_operation(
            progress,
            operation,
            started,
            ResourceOperationOutcome::from_succeeded(result.is_ok()),
        );
        let (install, downloaded_from_cache) = result?;
        Ok(ManagedResourceInstall {
            manifest_source: manifest_source.clone(),
            revoked_latest: selection
                .revoked_latest
                .map(update_revocation_from_artifact),
            downloaded_from_cache,
            download_path,
            artifact_install: install,
        })
    }

    fn prepare_php_pair(
        &self,
        php: &ResourceAdapter,
        frankenphp: &ResourceAdapter,
        (php_selection, frankenphp_selection): (ManifestSelection<'_>, ManifestSelection<'_>),
        context: &DirectInstall<'_>,
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        let php = self.prepare_selected_install(php, php_selection, context)?;
        let frankenphp = self
            .prepare_selected_install(frankenphp, frankenphp_selection, context)
            .map_err(|error| Self::rollback_after_error(&[&php], error))?;

        Ok(PhpPairInstall { php, frankenphp })
    }

    fn rollback_after_error(
        installs: &[&ManagedResourceInstall],
        original_error: ManagedResourceCommandError,
    ) -> ManagedResourceCommandError {
        let mut first_error = None;
        for install in installs {
            if let Err(error) = install.artifact_install.rollback() {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(rollback_error) => ManagedResourceCommandError::RollbackFailed {
                original_error: Box::new(original_error),
                rollback_error,
            },
            None => original_error,
        }
    }

    fn commit_php_pair(
        &self,
        mut pair: PhpPairInstall,
        composer: Option<&mut ManagedResourceInstall>,
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        let record = || -> ManagedResourceCommandResult<()> {
            crate::ensure_php_track_defaults(&self.paths, pair.php.track().as_str())?;
            let mut records = vec![pair.php.install_record(), pair.frankenphp.install_record()];
            if let Some(composer) = composer.as_deref() {
                records.push(composer.install_record());
            }
            Database::open(&self.paths)?
                .record_managed_resource_tracks_desired_and_installed(&records)?;
            Ok(())
        };
        if let Err(mut error) = record() {
            // Undo the installs in reverse order. The pair must be restored even if
            // rolling back Composer itself fails.
            if let Some(composer) = composer {
                error = Self::rollback_after_error(&[composer], error);
            }
            return Err(Self::rollback_after_error(
                &[&pair.frankenphp, &pair.php],
                error,
            ));
        }
        pair.php.remove_download();
        pair.frankenphp.remove_download();
        if let Some(composer) = composer {
            composer.remove_download();
        }
        Ok(pair)
    }

    pub fn update(
        &self,
        adapter: &ResourceAdapter,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        let installed_tracks = self.list(Some(adapter.resource_name()))?;
        self.update_tracks(adapter, installed_tracks, client, progress)
    }

    fn update_tracks(
        &self,
        adapter: &ResourceAdapter,
        installed_tracks: Vec<ManagedResourceTrack>,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        if installed_tracks.is_empty() {
            return Ok(ManagedResourceUpdate::default());
        }
        for record in &installed_tracks {
            self.validate_installed_track(record)?;
        }

        let context = self.direct_install(ManifestPolicy::LatestOnly, client, progress)?;

        let mut installs = Vec::new();
        for record in installed_tracks {
            installs.push(self.install_track(adapter, &record.track, &context)?);
        }

        Ok(ManagedResourceUpdate {
            installs,
            ..Default::default()
        })
    }

    pub fn update_php_pairs(
        &self,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        let mut tracks = BTreeSet::new();

        for resource in [php.resource_name(), frankenphp.resource_name()] {
            for record in self.list(Some(resource))? {
                self.validate_installed_track(&record)?;
                tracks.insert(record.track);
            }
        }
        if tracks.is_empty() {
            return Ok(ManagedResourceUpdate::default());
        }
        let context = self.direct_install(ManifestPolicy::LatestOnly, client, progress)?;

        let selections = tracks
            .iter()
            .map(|track| {
                context
                    .manifest
                    .select_php_pair(track, self.target_platform)
            })
            .collect::<crate::Result<Vec<_>>>()?;

        let mut installs = Vec::new();
        for selections in selections {
            let pair = self.prepare_php_pair(&php, &frankenphp, selections, &context)?;
            let pair = self.commit_php_pair(pair, None)?;
            installs.extend([pair.php, pair.frankenphp]);
        }

        Ok(ManagedResourceUpdate {
            installs,
            ..Default::default()
        })
    }

    pub fn install_composer_with_php_pair(
        &self,
        php_selector: TrackSelector,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ComposerWithPhpPairInstall> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        let composer = composer_adapter()?;

        let context = self.direct_install(ManifestPolicy::AllowCached, client, progress)?;
        let manifest = &context.manifest;
        let php_track = manifest.resolve_track(php.resource_name(), php_selector)?;
        let composer_track = composer_track()?;
        let php_selections = manifest.select_php_pair(php_track, self.target_platform)?;
        let composer_selection = manifest.select_latest(
            composer.resource_name(),
            &composer_track,
            self.target_platform,
        )?;

        let php_pair = self.prepare_php_pair(&php, &frankenphp, php_selections, &context)?;
        let mut composer = self
            .prepare_selected_install(&composer, composer_selection, &context)
            .map_err(|error| {
                Self::rollback_after_error(&[&php_pair.frankenphp, &php_pair.php], error)
            })?;
        let php_pair = self.commit_php_pair(php_pair, Some(&mut composer))?;
        Ok(ComposerWithPhpPairInstall { php_pair, composer })
    }

    pub fn update_composer(
        &self,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        let composer = composer_adapter()?;
        let track = composer_track()?;
        let mut installed = self.list(Some(composer.resource_name()))?;
        installed.retain(|record| record.track == track);
        self.update_tracks(&composer, installed, client, progress)
    }

    pub fn prefetch_installs<'a: 'plan, 'plan>(
        &'a self,
        plan: impl IntoIterator<Item = &'plan ResolvedInstall<'a>>,
        client: &(impl ResourceHttpClient + Sync + ?Sized),
        progress: &(impl DownloadProgress + Sync),
    ) -> InstallBatch<'a> {
        let artifacts = plan
            .into_iter()
            .flat_map(ResolvedInstall::artifacts)
            .filter(|resolved| resolved.download_required)
            .map(|resolved| resolved.selection.artifact);
        let downloads = ArtifactDownloader::new(self.paths.downloads())
            .download_many_with_progress(artifacts, client, progress);
        InstallBatch {
            commands: self,
            downloads,
        }
    }

    pub fn update_all_installed(
        &self,
        resource_adapters: &[ResourceAdapter],
        refresh: &ArtifactManifestRefresh,
        client: &(impl ResourceHttpClient + Sync + ?Sized),
        progress: &(impl DownloadProgress + Sync),
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        let manifest = &refresh.manifest;
        let installed_tracks = self.list(None)?;
        let mut plan = Vec::new();
        let mut update = ManagedResourceUpdate::default();
        let mut planning_error = None;
        let mut pairs = BTreeMap::new();
        for installed in &installed_tracks {
            let member = match installed.resource_name.as_str() {
                "php" => 0,
                "frankenphp" => 1,
                _ => continue,
            };
            pairs.entry(&installed.track).or_insert([None; 2])[member] = Some(installed);
        }

        let php_updates = pairs.into_iter().map(|(track, pair)| {
            let label = format!("php/frankenphp {track}");
            let result = (|| {
                for installed in pair.into_iter().flatten() {
                    self.validate_installed_track(installed)?;
                }
                let (php_selection, frankenphp_selection) =
                    manifest.select_php_pair(track, self.target_platform)?;
                let selections = [php_selection.artifact, frankenphp_selection.artifact];
                let mut needs_update = false;
                for (artifact, installed) in selections.into_iter().zip(pair) {
                    needs_update |=
                        self.selected_artifact_needs_update(artifact, installed, manifest)?;
                }
                if !needs_update {
                    return Ok(None);
                }
                self.plan_php_pair((php_selection, frankenphp_selection), &refresh.source)
                    .map(Some)
            })();
            (label, result)
        });

        let composer = composer_adapter()?;
        let composer_track = composer_track()?;
        let composer_track = &composer_track;
        let composer_name = composer.resource_name();
        let artifact_updates = std::iter::once(&composer)
            .chain(resource_adapters)
            .flat_map(|adapter| {
                installed_tracks.iter().filter_map(move |installed| {
                    let resource = &installed.resource_name;
                    let track = &installed.track;
                    (resource == adapter.resource_name()
                        && (resource != composer_name || track == composer_track))
                        .then_some((adapter, installed))
                })
            })
            .map(|(adapter, installed)| {
                let track = &installed.track;
                let label = format!("{} {track}", adapter.resource_name());
                let result = (|| {
                    self.validate_installed_track(installed)?;
                    let selection = manifest.select_latest(
                        adapter.resource_name(),
                        track,
                        self.target_platform,
                    )?;
                    if !self.selected_artifact_needs_update(
                        selection.artifact,
                        Some(installed),
                        manifest,
                    )? {
                        return Ok(None);
                    }
                    self.plan_artifact(adapter, selection, &refresh.source)
                        .map(Some)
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

        let batch = self.prefetch_installs(&plan, client, progress);
        let mut remaining = plan.into_iter();
        while let Some(install) = remaining.next() {
            match batch.install(install, progress) {
                Ok(installs) => update.installs.extend(installs),
                Err(mut failures) => {
                    // Stop committing at the first error, but report every failed download.
                    for pending in remaining {
                        failures.extend(
                            pending
                                .artifacts()
                                .iter()
                                .filter_map(|artifact| batch.download(artifact).err()),
                        );
                    }
                    failures.extend(planning_error);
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
                    installed.resource_name.as_str() == resource
                        && installed.track.as_str() == track
                })
                .and_then(|installed| {
                    installed
                        .metadata(manifest, self.target_platform)
                        .ok()
                        .flatten()
                })
                .and_then(update_revocation_from_current_artifact)
        } else {
            None
        };
        Some(blocked_metadata_reason(error, revocation.as_ref()))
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

        if latest_artifact.artifact_version() != &installed.installed_version {
            return Ok(true);
        }

        let current_artifact = installed.metadata(manifest, self.target_platform)?;
        Ok(current_artifact.is_some_and(|artifact| artifact.revocation_state().is_revoked()))
    }

    /// Validates that a [`ManagedResourceTrack`] has its recorded release and active pointer.
    pub fn validate_installed_track(
        &self,
        installed: &ManagedResourceTrack,
    ) -> ManagedResourceCommandResult<()> {
        ArtifactInstaller::new(self.paths.resources()).validate_installed_release(
            &installed.resource_name,
            &installed.track,
            &installed.installed_version,
            &installed.current_artifact_path,
        )?;

        Ok(())
    }

    pub fn check_updates(
        &self,
        client: &dyn ResourceHttpClient,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdateCheck> {
        let installed_tracks = self.list(None)?;
        let refresh = ArtifactManifestCache::new(self.paths.downloads()).refresh(
            ManifestPolicy::LatestOnly,
            &self.manifest_url,
            client,
        );
        let refresh = match refresh {
            Ok(refresh) => refresh,
            Err(ResourcesError::RequiresNewerPv {
                minimum_pv_version,
                current_pv_version,
            }) => {
                let blocker = ManagedResourceUpdateBlocker {
                    minimum_pv_version,
                    current_pv_version,
                };
                let tracks = installed_tracks
                    .into_iter()
                    .map(|track| ManagedResourceUpdateCheckTrack::blocked(track, blocker.clone()))
                    .collect();
                return Ok(ManagedResourceUpdateCheck {
                    tracks,
                    manifest_warnings: Vec::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut php_pair_failures = BTreeMap::new();
        let mut validated = Vec::with_capacity(installed_tracks.len());
        for track in installed_tracks {
            let validation = self.validate_installed_track(&track);
            if let Err(error) = &validation
                && is_php_pair_member(&track.resource_name)
            {
                php_pair_failures.insert(
                    track.track.clone(),
                    format!(
                        "paired {} {} failed validation: {error}",
                        track.resource_name, track.track
                    ),
                );
            }
            validated.push((track, validation));
        }

        let mut tracks = Vec::with_capacity(validated.len());
        for (track, validation) in validated {
            let check = match validation {
                Err(error) => {
                    ManagedResourceUpdateCheckTrack::new(track, ManagedResourceUpdateStatus::Failed)
                        .with_reason(error.to_string())
                }
                Ok(()) => ManagedResourceUpdateCheckTrack::assess(
                    track,
                    &refresh.manifest,
                    self.target_platform,
                    &php_pair_failures,
                ),
            };
            tracks.push(check);
        }
        Ok(ManagedResourceUpdateCheck {
            tracks,
            manifest_warnings: refresh.manifest.warnings().to_vec(),
        })
    }

    pub fn uninstall(
        &self,
        resource_name: &ResourceName,
        track: &TrackName,
        options: ManagedResourceUninstallOptions,
    ) -> ManagedResourceCommandResult<()> {
        self.request_uninstall([resource_name], track, options)
    }

    pub fn uninstall_php_pair(
        &self,
        track: &TrackName,
        options: ManagedResourceUninstallOptions,
    ) -> ManagedResourceCommandResult<()> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        self.request_uninstall(
            [php.resource_name(), frankenphp.resource_name()],
            track,
            options,
        )
    }

    fn request_uninstall<const N: usize>(
        &self,
        resources: [&ResourceName; N],
        track: &TrackName,
        options: ManagedResourceUninstallOptions,
    ) -> ManagedResourceCommandResult<()> {
        for resource in resources {
            registry::resolve_canonical(resource.as_str())?;
            track.ensure_concrete()?;
        }
        let mut database = Database::open(&self.paths)?;
        let records = database.managed_resource_tracks()?;
        for resource in resources {
            validate_uninstall_eligibility(&records, resource, track, options)?;
        }

        // Only record intent. Reconciliation stops the runtime and removes data.
        let tracks =
            resources.map(|resource| ResourceTrack::new(resource.as_str(), track.as_str()));
        database.record_managed_resource_tracks_removal_intent(
            &tracks,
            options.prune,
            options.force,
        )?;
        Ok(())
    }

    pub fn uninstall_composer(
        &self,
        options: ManagedResourceUninstallOptions,
    ) -> ManagedResourceCommandResult<()> {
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
        database
            .managed_resource_tracks()?
            .into_iter()
            .filter(|record| resource_name.is_none_or(|name| record.resource_name == name.as_str()))
            .filter_map(|record| ManagedResourceTrack::from_state_record(record).transpose())
            .collect()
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
    fn install_record(&self) -> ManagedResourceTrackInstallInput<'_> {
        ManagedResourceTrackInstallInput {
            resource_name: self.resource_name().as_str(),
            track: self.track().as_str(),
            installed_version: self.artifact_version().as_str(),
            current_artifact_path: self.current_artifact_path(),
        }
    }

    fn remove_download(&mut self) {
        if let Some(path) = self.download_path.take()
            && let Some(directory) = path.parent()
            && matches!(state::fs::path_is_directory(directory), Ok(true))
            && matches!(state::fs::path_is_file(&path), Ok(true))
        {
            // Installation has committed. Any leftover can be removed by download expiry.
            let _cleanup = pv_fs::remove_file_if_exists(&path);
        }
    }

    pub fn resource_name(&self) -> &ResourceName {
        self.artifact_install.resource_name()
    }

    pub fn track(&self) -> &TrackName {
        self.artifact_install.track()
    }

    pub fn artifact_version(&self) -> &ArtifactVersion {
        self.artifact_install.artifact_version()
    }

    pub fn current_artifact_path(&self) -> &Utf8Path {
        self.artifact_install.release_path()
    }
}

impl ManagedResourceUpdate {
    pub fn rollback_caddy(&self, paths: &PvPaths) -> ManagedResourceCommandResult<bool> {
        let Some(install) = self
            .installs
            .iter()
            .find(|install| install.resource_name().as_str() == "caddy")
        else {
            return Ok(false);
        };
        let Some((previous_release, previous_artifact_path)) =
            install.artifact_install.previous_release()
        else {
            return Ok(false);
        };
        install.artifact_install.switch_to_previous_release()?;
        let record_previous_release = || -> ManagedResourceCommandResult<()> {
            let mut database = Database::open(paths)?;
            database.record_managed_resource_track_installed(
                install.resource_name().as_str(),
                install.track().as_str(),
                previous_release.as_str(),
                &previous_artifact_path,
            )?;

            Ok(())
        };
        if let Err(original_error) = record_previous_release() {
            if let Err(rollback_error) = install.artifact_install.switch_to_installed_release() {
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

impl ManagedResourceUpdateCheckTrack {
    fn new(track: ManagedResourceTrack, status: ManagedResourceUpdateStatus) -> Self {
        Self {
            status,
            resource: track.resource_name.to_string(),
            track: track.track.to_string(),
            current_artifact_version: track.installed_version.to_string(),
            current_artifact_path: track.current_artifact_path.into_string(),
            latest_artifact_version: None,
            current_revocation: None,
            latest_revocation: None,
            blocked_by: None,
            reason: None,
        }
    }

    fn blocked(track: ManagedResourceTrack, blocked_by: ManagedResourceUpdateBlocker) -> Self {
        Self {
            blocked_by: Some(blocked_by),
            ..Self::new(track, ManagedResourceUpdateStatus::Blocked)
        }
    }

    fn with_reason(mut self, reason: String) -> Self {
        self.reason = Some(reason);
        self
    }

    fn assess(
        track: ManagedResourceTrack,
        manifest: &ArtifactManifest,
        target: TargetPlatform,
        pair_failures: &BTreeMap<TrackName, String>,
    ) -> Self {
        let is_pair = is_php_pair_member(&track.resource_name);
        let current_revocation = match track.metadata(manifest, target) {
            Ok(artifact) => artifact.and_then(update_revocation_from_current_artifact),
            Err(error) if metadata_blocks_update(&error) => {
                if !is_pair {
                    return Self::new(track, ManagedResourceUpdateStatus::Blocked)
                        .with_reason(error.to_string());
                }
                None
            }
            Err(error) => {
                return Self::new(track, ManagedResourceUpdateStatus::Unavailable)
                    .with_reason(format!("artifact lookup failed: {error}"));
            }
        };
        if is_pair && let Some(reason) = pair_failures.get(&track.track) {
            return Self::blocked_with_reason(track, reason.clone(), current_revocation);
        }

        let selection = match track.resource_name.as_str() {
            "php" => manifest
                .select_php_pair(&track.track, target)
                .map(|(php, _)| php),
            "frankenphp" => manifest
                .select_php_pair(&track.track, target)
                .map(|(_, worker)| worker),
            _ => manifest.select_latest(&track.resource_name, &track.track, target),
        };
        match selection {
            Ok(selection) => {
                let latest = selection.artifact.artifact_version();
                let status = if current_revocation.is_some() {
                    ManagedResourceUpdateStatus::Revoked
                } else if latest != &track.installed_version {
                    ManagedResourceUpdateStatus::UpdateAvailable
                } else {
                    ManagedResourceUpdateStatus::Current
                };
                Self {
                    latest_artifact_version: Some(latest.to_string()),
                    current_revocation,
                    latest_revocation: selection
                        .revoked_latest
                        .map(update_revocation_from_artifact),
                    ..Self::new(track, status)
                }
            }
            Err(ResourcesError::ArtifactRequiresNewerPv {
                minimum_pv_version,
                current_pv_version,
            }) if current_revocation.is_none() => Self::blocked(
                track,
                ManagedResourceUpdateBlocker {
                    minimum_pv_version,
                    current_pv_version,
                },
            ),
            Err(error) if metadata_blocks_update(&error) => {
                Self::blocked_with_reason(track, error.to_string(), current_revocation)
            }
            Err(_) if current_revocation.is_some() => Self {
                current_revocation,
                ..Self::new(track, ManagedResourceUpdateStatus::Revoked)
            },
            Err(error) => Self::new(track, ManagedResourceUpdateStatus::Unavailable)
                .with_reason(error.to_string()),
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
        Self {
            current_revocation,
            reason: Some(reason),
            ..Self::new(track, status)
        }
    }
}

impl ManagedResourceTrack {
    fn metadata<'a>(
        &self,
        manifest: &'a ArtifactManifest,
        target: TargetPlatform,
    ) -> crate::Result<Option<&'a ManifestArtifactMetadata>> {
        manifest.select_artifact(
            &self.resource_name,
            &self.track,
            &self.installed_version,
            target,
        )
    }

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
        .filter(|record| record.is_installed())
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

fn update_revocation_from_current_artifact(
    artifact: &ManifestArtifactMetadata,
) -> Option<ManagedResourceUpdateRevocation> {
    artifact
        .revocation_state()
        .is_revoked()
        .then(|| update_revocation_from_artifact(artifact))
}

fn update_revocation_from_artifact(
    artifact: &ManifestArtifactMetadata,
) -> ManagedResourceUpdateRevocation {
    ManagedResourceUpdateRevocation {
        artifact_version: artifact.artifact_version().to_string(),
        reason: artifact
            .revocation_state()
            .reason()
            .unwrap_or_default()
            .to_string(),
    }
}

fn missing_download(artifact: &ManifestArtifact) -> ResourcesError {
    ResourcesError::MissingArtifactDownload {
        resource: artifact.resource_name().to_string(),
        artifact_version: artifact.artifact_version().to_string(),
    }
}

impl InstallBatch<'_> {
    fn download<'a>(
        &'a self,
        resolved: &PlannedArtifact<'a>,
    ) -> Result<Option<&'a ArtifactDownload>, ManagedResourceUpdateFailure> {
        if !resolved.download_required {
            return Ok(None);
        }
        let artifact = resolved.selection.artifact;
        self.downloads
            .get(&artifact.download_key())
            .ok_or_else(|| missing_download(artifact))
            .and_then(|download| download.as_ref().map_err(Clone::clone))
            .map(Some)
            .map_err(|error| {
                ManagedResourceUpdateFailure::new(
                    format!("{} {}", artifact.resource_name(), artifact.track()),
                    error.into(),
                )
            })
    }

    pub fn install(
        &self,
        install: ResolvedInstall<'_>,
        progress: &impl DownloadProgress,
    ) -> Result<Vec<ManagedResourceInstall>, Vec<ManagedResourceUpdateFailure>> {
        let commands = self.commands;
        let failure = |error| vec![ManagedResourceUpdateFailure::new(install.label(), error)];
        if install.target_platform != commands.target_platform {
            return Err(failure(
                ResourcesError::InvalidArtifactLayout {
                    resource: install.artifacts()[0]
                        .selection
                        .artifact
                        .resource_name()
                        .to_string(),
                    reason: format!(
                        "artifact was resolved for {}, not {}",
                        install.target_platform, commands.target_platform
                    ),
                }
                .into(),
            ));
        }
        let prepare = |adapter: &ResourceAdapter, resolved: &PlannedArtifact<'_>, download| {
            commands.prepare_artifact(
                adapter,
                resolved.selection,
                install.manifest_source,
                InstallSource::Prefetched(download),
                progress,
            )
        };
        match &install.kind {
            InstallKind::Artifact(adapter, resolved) => {
                let download = self.download(resolved).map_err(|failure| vec![failure])?;
                let install = prepare(adapter, resolved, download).map_err(failure)?;
                // Prefetched installs do not commit intent until the artifact is ready.
                let mut database = Database::open(&commands.paths).map_err(|error| {
                    failure(ManagedResourceCommands::rollback_after_error(
                        &[&install],
                        error.into(),
                    ))
                })?;
                commands
                    .record_install(&mut database, install)
                    .map(|install| vec![install])
                    .map_err(failure)
            }
            InstallKind::PhpPair([php, frankenphp]) => {
                let downloads = (self.download(php), self.download(frankenphp));
                let (Ok(php_download), Ok(frankenphp_download)) = downloads else {
                    return Err([downloads.0.err(), downloads.1.err()]
                        .into_iter()
                        .flatten()
                        .collect());
                };
                let install_pair = || -> ManagedResourceCommandResult<_> {
                    let php_adapter = php_adapter()?;
                    let frankenphp_adapter = frankenphp_adapter()?;
                    let php = prepare(&php_adapter, php, php_download)?;
                    let frankenphp = prepare(&frankenphp_adapter, frankenphp, frankenphp_download)
                        .map_err(|error| {
                            ManagedResourceCommands::rollback_after_error(&[&php], error)
                        })?;
                    commands.commit_php_pair(PhpPairInstall { php, frankenphp }, None)
                };
                install_pair()
                    .map(|pair| vec![pair.php, pair.frankenphp])
                    .map_err(failure)
            }
        }
    }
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

pub const COMPOSER_TRACK: &str = "2";

fn composer_track() -> ManagedResourceCommandResult<TrackName> {
    Ok(TrackName::new(COMPOSER_TRACK)?)
}
