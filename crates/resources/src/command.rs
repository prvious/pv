use std::collections::BTreeMap;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use platform::clock;
use serde::{Deserialize, Serialize};
use state::{
    Database, JobsLock, ManagedResourceDesiredState, ManagedResourceTrackInstallInput,
    ManagedResourceTrackRecord, PvPaths, ReleaseChannel, ResourceTrack, StateError, UpdateLock,
};
use thiserror::Error;

use crate::download::ArtifactDownloadKey;
use crate::http::ResourceHttpClient;
use crate::install::is_older;
use crate::registry;
use crate::runtime::{composer_adapter, frankenphp_adapter, php_adapter};
use crate::{
    ArtifactDownload, ArtifactDownloader, ArtifactInstall, ArtifactInstaller, ArtifactManifest,
    ArtifactManifestCache, ArtifactManifestSource, ArtifactVersion, DownloadProgress,
    ManifestArtifact, ManifestArtifactMetadata, ManifestPolicy, ManifestSelection,
    NoDownloadProgress, ResourceAdapter, ResourceName, ResourceOperation, ResourceOperationOutcome,
    ResourcesError, TargetPlatform, TrackName, TrackSelector,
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

impl ManagedResourceCommandError {
    // Try every pointer even if one fails, and report the first recovery error.
    fn with_rollback(self, attempts: impl Iterator<Item = crate::Result<()>>) -> Self {
        let mut first_error = None;
        for result in attempts {
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(rollback_error) => Self::RollbackFailed {
                original_error: Box::new(self),
                rollback_error,
            },
            None => self,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ManagedResourceCommands {
    paths: PvPaths,
    manifest_url: String,
    cache: ArtifactManifestCache,
    pub target_platform: TargetPlatform,
}

const JOBS_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
enum DownloadSource<'a> {
    Direct(&'a dyn ResourceHttpClient),
    Prefetched(Option<&'a ArtifactDownload>),
}

type Downloads<'a> = BTreeMap<ArtifactDownloadKey<'a>, ArtifactDownload>;

impl<'a> DownloadSource<'a> {
    /// Uses what [`ManagedResourceCommands::download`] fetched, and downloads anything else.
    fn new(
        downloads: &'a Downloads<'_>,
        selection: ManifestSelection<'a>,
        client: &'a dyn ResourceHttpClient,
    ) -> Self {
        match downloads.get(&selection.artifact.download_key()) {
            Some(download) => Self::Prefetched(Some(download)),
            None => Self::Direct(client),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceInstall {
    pub revoked_latest: Option<ManagedResourceUpdateRevocation>,
    download_path: Option<Utf8PathBuf>,
    artifact_install: ArtifactInstall,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ManagedResourceUpdate {
    pub installs: Vec<ManagedResourceInstall>,
    pub blocked_tracks: Vec<String>,
    php_blocked: bool,
}

/// A single selection or an inseparable PHP pair from one manifest and target.
pub struct ResolvedInstall<'a> {
    target_platform: TargetPlatform,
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
            cache: ArtifactManifestCache::new(paths.downloads()),
            paths,
            manifest_url: manifest_url.into(),
            target_platform,
        }
    }

    pub fn for_machine(paths: PvPaths, target_platform: TargetPlatform) -> state::Result<Self> {
        let channel = ReleaseChannel::load(&paths)?;
        Ok(Self {
            cache: ArtifactManifestCache::for_channel(paths.downloads(), channel),
            manifest_url: crate::endpoint::artifact_manifest_url(channel).to_owned(),
            paths,
            target_platform,
        })
    }

    pub fn manifest_snapshot(
        &self,
        policy: ManifestPolicy,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> crate::Result<ArtifactManifest> {
        let finish = ResourceOperation::Manifest.start(progress);
        let result = self.cache.refresh(policy, &self.manifest_url, client);

        let outcome = match &result {
            Ok(refresh) => {
                for warning in refresh.manifest.warnings() {
                    progress.manifest_warning(warning);
                }
                match &refresh.source {
                    ArtifactManifestSource::Latest => ResourceOperationOutcome::Succeeded,
                    ArtifactManifestSource::Cached { reason } => {
                        ResourceOperationOutcome::Fallback { reason }
                    }
                }
            }
            Err(_) => ResourceOperationOutcome::Failed,
        };
        finish(outcome);
        result.map(|refresh| refresh.manifest)
    }

    pub fn resolve_install_artifact<'a>(
        &self,
        adapter: &'a ResourceAdapter,
        track: &TrackName,
        manifest: &'a ArtifactManifest,
    ) -> ManagedResourceCommandResult<ResolvedInstall<'a>> {
        let selection =
            manifest.select_latest(adapter.resource_name(), track, self.target_platform)?;
        self.plan_artifact(adapter, selection)
    }

    pub fn resolve_install_php_pair<'a>(
        &self,
        track: &TrackName,
        manifest: &'a ArtifactManifest,
    ) -> ManagedResourceCommandResult<ResolvedInstall<'a>> {
        let selections = manifest.select_php_pair(track, self.target_platform)?;
        self.plan_php_pair(selections)
    }

    fn plan_artifact<'a>(
        &self,
        adapter: &'a ResourceAdapter,
        selection: ManifestSelection<'a>,
    ) -> ManagedResourceCommandResult<ResolvedInstall<'a>> {
        Ok(ResolvedInstall {
            target_platform: self.target_platform,
            kind: InstallKind::Artifact(adapter, self.preflight(adapter, selection)?),
        })
    }

    fn plan_php_pair<'a>(
        &self,
        [php, frankenphp]: [ManifestSelection<'a>; 2],
    ) -> ManagedResourceCommandResult<ResolvedInstall<'a>> {
        Ok(ResolvedInstall {
            target_platform: self.target_platform,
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

    pub fn install_with_progress(
        &self,
        adapter: &ResourceAdapter,
        selector: TrackSelector,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        let manifest = self.manifest_snapshot(ManifestPolicy::AllowCached, client, progress)?;
        let track = manifest.resolve_track(adapter.resource_name(), selector)?;
        let selection =
            manifest.select_latest(adapter.resource_name(), track, self.target_platform)?;

        let plan = self.plan_artifact(adapter, selection)?;
        let downloads = match self.download([&plan], client, progress) {
            Ok(downloads) => downloads,
            Err(error) => {
                // Reconciliation can still retry. Recorded any earlier, a daemon job would start
                // the same download and keep the jobs lock until it is done. A PV update that
                // started meanwhile allows no changes.
                if UpdateLock::require_no_update_in_progress(&self.paths).is_ok() {
                    Database::open(&self.paths)?.request_managed_resource_install(
                        adapter.resource_name().as_str(),
                        selection.artifact.track().as_str(),
                    )?;
                }
                return Err(error);
            }
        };
        let _lock = self.lock_jobs(progress)?;
        let source = DownloadSource::new(&downloads, selection, client);
        self.install_track(adapter, selection, source, progress)
    }

    pub fn install_php_pair(
        &self,
        selector: TrackSelector,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        let manifest = self.manifest_snapshot(ManifestPolicy::AllowCached, client, progress)?;
        let track = manifest.resolve_track(&ResourceName::new("php")?, selector)?;
        let selections = manifest.select_php_pair(track, self.target_platform)?;

        let plan = self.plan_php_pair(selections)?;
        let downloads = self.download([&plan], client, progress)?;
        let _lock = self.lock_jobs(progress)?;
        let sources = selections.map(|php| DownloadSource::new(&downloads, php, client));
        let pair = self.prepare_php_pair(selections, sources, progress)?;
        self.commit_php_pair(pair, None)
    }

    /// Also returns the jobs lock, for the caller to record what uses the pair.
    pub fn use_php_pair(
        &self,
        selector: TrackSelector,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<(PhpPairInstall, JobsLock)> {
        let manifest = self.manifest_snapshot(ManifestPolicy::AllowCached, client, progress)?;
        let track = manifest.resolve_track(&ResourceName::new("php")?, selector)?;
        let plan = self.plan_php_dependency(&manifest, track)?;
        let downloads = self.download(&plan, client, progress)?;
        let lock = self.lock_jobs(progress)?;
        let pair = self.prepare_php_dependency(&manifest, track, &downloads, client, progress)?;
        Ok((self.commit_php_pair(pair, None)?, lock))
    }

    /// Downloads what `plan` is missing, before the caller takes the jobs lock: that can take
    /// minutes and changes nothing the daemon uses. The code under the lock checks everything
    /// again and still downloads what isn't here.
    fn download<'a: 'plan, 'plan>(
        &self,
        plan: impl IntoIterator<Item = &'plan ResolvedInstall<'a>>,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<Downloads<'a>> {
        let mut downloads = Downloads::new();
        let installed = self.list(None)?;
        for resolved in plan.into_iter().flat_map(ResolvedInstall::artifacts) {
            let artifact = resolved.selection.artifact;
            // An install refuses to replace a newer build, so don't download for it.
            let refused = installed.iter().any(|installed| {
                &installed.resource_name == artifact.resource_name()
                    && &installed.track == artifact.track()
                    && matches!(installed.is_newer_than(artifact), Ok(true))
            });
            if resolved.download_required && !refused {
                let download = ArtifactDownloader::new(self.paths.downloads())
                    .download(artifact, client, progress)?;
                downloads.insert(artifact.download_key(), download);
            }
        }
        Ok(downloads)
    }

    /// Waits for a daemon job that started during the download.
    fn lock_jobs(
        &self,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<JobsLock> {
        let mut waiting = false;
        loop {
            UpdateLock::require_no_update_in_progress(&self.paths)?;
            match JobsLock::acquire(&self.paths) {
                Err(StateError::CoordinationLockHeld { .. }) => {
                    if !waiting {
                        waiting = true;
                        progress.waiting("Waiting for the current PV job before installing.");
                    }
                    clock::poll_blocking(JOBS_LOCK_RETRY_INTERVAL);
                }
                result => return Ok(result?),
            }
        }
    }

    fn install_track(
        &self,
        adapter: &ResourceAdapter,
        selection: ManifestSelection<'_>,
        source: DownloadSource<'_>,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        // Direct installs persist desired state before fetching, so reconciliation can retry.
        let track = selection.artifact.track();
        let mut database = Database::open(&self.paths)?;
        database
            .request_managed_resource_install(adapter.resource_name().as_str(), track.as_str())?;

        let install = self.prepare_artifact(adapter, selection, source, progress)?;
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

    fn prepare_artifact(
        &self,
        adapter: &ResourceAdapter,
        selection: ManifestSelection<'_>,
        download: DownloadSource<'_>,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceInstall> {
        let artifact = selection.artifact;
        let track = artifact.track();
        if adapter.resource_name().as_str() == "postgres" {
            crate::ensure_postgres_user_config(&self.paths, track.as_str())?;
        }
        // A prefetched file still needs cleaning up if another install won the race.
        let mut download_path = match download {
            DownloadSource::Prefetched(Some(download)) => Some(download.path().to_path_buf()),
            _ => None,
        };
        let installer = ArtifactInstaller::new(self.paths.resources());
        let operation = ResourceOperation::Install(artifact);
        let mut finish = operation.start(progress);
        let result = match installer.try_install(adapter, track, artifact, None) {
            Ok(Some(install)) => Ok(install),
            Ok(None) => {
                let fetched;
                let download = match download {
                    DownloadSource::Direct(client) => {
                        // Report the missing release before opening the download progress phase.
                        finish(ResourceOperationOutcome::Skipped);
                        fetched = ArtifactDownloader::new(self.paths.downloads())
                            .download(artifact, client, progress)?;
                        download_path = Some(fetched.path().to_path_buf());
                        finish = operation.start(progress);
                        Some(&fetched)
                    }
                    DownloadSource::Prefetched(download) => download,
                };
                download
                    .ok_or_else(|| missing_download(artifact))
                    .and_then(|download| {
                        installer.install(adapter, track, artifact, download.install_path())
                    })
            }
            Err(error) => Err(error),
        };
        finish(ResourceOperationOutcome::from_succeeded(result.is_ok()));
        Ok(ManagedResourceInstall {
            revoked_latest: selection
                .revoked_latest
                .map(update_revocation_from_artifact),
            download_path,
            artifact_install: result?,
        })
    }

    /// What [`Self::prepare_php_dependency`] would install now.
    fn plan_php_dependency<'a>(
        &self,
        manifest: &'a ArtifactManifest,
        track: &TrackName,
    ) -> ManagedResourceCommandResult<Option<ResolvedInstall<'a>>> {
        let tracks = self.list(None)?;
        let installed = installed_php_pairs(&tracks)
            .get(track)
            .copied()
            .unwrap_or_default();
        select_php_update(manifest, track, self.target_platform, installed)?
            .map(|pair| self.plan_php_pair(pair))
            .transpose()
    }

    // Selecting a track or installing Composer can use a working pair ahead of
    // this channel. An explicit install still refuses to activate older builds.
    fn prepare_php_dependency(
        &self,
        manifest: &ArtifactManifest,
        track: &TrackName,
        downloads: &Downloads<'_>,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        let tracks = self.list(None)?;
        let installed = installed_php_pairs(&tracks)
            .get(track)
            .copied()
            .unwrap_or_default();
        if let Some(pair) = select_php_update(manifest, track, self.target_platform, installed)? {
            let sources = pair.map(|php| DownloadSource::new(downloads, php, client));
            return self.prepare_php_pair(pair, sources, progress);
        }
        let [Some(php), Some(frankenphp)] = installed else {
            return Err(ResourcesError::NoInstallablePhpPair {
                track: track.to_string(),
                platform: self.target_platform.to_string(),
            }
            .into());
        };
        let reuse = |member: &ManagedResourceTrack,
                     adapter: ResourceAdapter|
         -> ManagedResourceCommandResult<_> {
            let artifact_install = self.validate_installed_track(member)?;
            adapter.validate_installation(artifact_install.release_path())?;
            Ok(ManagedResourceInstall {
                revoked_latest: None,
                download_path: None,
                artifact_install,
            })
        };
        Ok(PhpPairInstall {
            php: reuse(php, php_adapter()?)?,
            frankenphp: reuse(frankenphp, frankenphp_adapter()?)?,
        })
    }

    fn prepare_php_pair(
        &self,
        [php_selection, frankenphp_selection]: [ManifestSelection<'_>; 2],
        [php_source, frankenphp_source]: [DownloadSource<'_>; 2],
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<PhpPairInstall> {
        let php = php_adapter()?;
        let frankenphp = frankenphp_adapter()?;
        let php = self.prepare_artifact(&php, php_selection, php_source, progress)?;
        let frankenphp = self
            .prepare_artifact(
                &frankenphp,
                frankenphp_selection,
                frankenphp_source,
                progress,
            )
            .map_err(|error| Self::rollback_after_error(&[&php], error))?;
        Ok(PhpPairInstall { php, frankenphp })
    }

    fn rollback_after_error(
        installs: &[&ManagedResourceInstall],
        original_error: ManagedResourceCommandError,
    ) -> ManagedResourceCommandError {
        original_error.with_rollback(
            installs
                .iter()
                .map(|install| install.artifact_install.rollback()),
        )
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
        let mut installed_tracks = self.list(Some(adapter.resource_name()))?;
        installed_tracks.retain(ManagedResourceTrack::supports_update);
        if installed_tracks.is_empty() {
            return Ok(ManagedResourceUpdate::default());
        }
        for record in &installed_tracks {
            self.validate_installed_track(record)?;
        }

        let manifest = self.manifest_snapshot(ManifestPolicy::LatestOnly, client, progress)?;

        // The loop below reports a track that can't be resolved, after updating those before it.
        let plan: Vec<_> = installed_tracks
            .iter()
            .map_while(|record| {
                self.resolve_install_artifact(adapter, &record.track, &manifest)
                    .ok()
            })
            .collect();
        let downloads = self.download(&plan, client, progress)?;
        let _lock = self.lock_jobs(progress)?;
        // Read again, so a track that was uninstalled during the download stays uninstalled. One that
        // was installed meanwhile is new, and this manifest may not have it.
        let before_download = installed_tracks;
        let mut installed_tracks = self.list(Some(adapter.resource_name()))?;
        installed_tracks.retain(|record| {
            record.supports_update()
                && before_download
                    .iter()
                    .any(|before| before.track == record.track)
        });

        let mut installs = Vec::new();
        for record in installed_tracks {
            let selected = manifest.select_latest(
                adapter.resource_name(),
                &record.track,
                self.target_platform,
            )?;
            if record.is_newer_than(selected.artifact)? {
                continue;
            }
            let source = DownloadSource::new(&downloads, selected, client);
            installs.push(self.install_track(adapter, selected, source, progress)?);
        }

        Ok(ManagedResourceUpdate {
            installs,
            ..Default::default()
        })
    }

    pub fn update_php_pairs(
        &self,
        manifest: &ArtifactManifest,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        let installed = self.list(None)?;
        let mut selections = Vec::new();
        for (track, pair) in installed_php_pairs(&installed) {
            for member in pair.into_iter().flatten() {
                self.validate_installed_track(member)?;
            }
            if let Some(selected) = select_php_update(manifest, track, self.target_platform, pair)?
            {
                selections.push(selected);
            }
        }

        let mut update = ManagedResourceUpdate::default();
        for selections in selections {
            let result = self
                .prepare_php_pair(selections, [DownloadSource::Direct(client); 2], progress)
                .and_then(|pair| self.commit_php_pair(pair, None));
            match result {
                Ok(pair) => update.installs.extend([pair.php, pair.frankenphp]),
                Err(error) => return Err(partial_update_error(error, update)),
            }
        }
        Ok(update)
    }

    pub fn install_composer_with_php_pair(
        &self,
        php_selector: TrackSelector,
        client: &dyn ResourceHttpClient,
        progress: &impl DownloadProgress,
    ) -> ManagedResourceCommandResult<ComposerWithPhpPairInstall> {
        let composer = composer_adapter()?;

        let manifest = self.manifest_snapshot(ManifestPolicy::AllowCached, client, progress)?;
        let php_track = manifest.resolve_track(&ResourceName::new("php")?, php_selector)?;
        let composer_track = TrackName::new(COMPOSER_TRACK)?;
        let composer_selection = manifest.select_latest(
            composer.resource_name(),
            &composer_track,
            self.target_platform,
        )?;

        let php_plan = self.plan_php_dependency(&manifest, php_track)?;
        let composer_plan = self.plan_artifact(&composer, composer_selection)?;
        let plan = php_plan.iter().chain([&composer_plan]);
        let downloads = self.download(plan, client, progress)?;
        let _lock = self.lock_jobs(progress)?;
        let php_pair =
            self.prepare_php_dependency(&manifest, php_track, &downloads, client, progress)?;
        let mut composer = self
            .prepare_artifact(
                &composer,
                composer_selection,
                DownloadSource::new(&downloads, composer_selection, client),
                progress,
            )
            .map_err(|error| {
                Self::rollback_after_error(&[&php_pair.frankenphp, &php_pair.php], error)
            })?;
        let php_pair = self.commit_php_pair(php_pair, Some(&mut composer))?;
        Ok(ComposerWithPhpPairInstall { php_pair, composer })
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
        manifest: &ArtifactManifest,
        client: &(impl ResourceHttpClient + Sync + ?Sized),
        progress: &(impl DownloadProgress + Sync),
    ) -> ManagedResourceCommandResult<ManagedResourceUpdate> {
        let installed_tracks = self.list(None)?;
        let mut plan = Vec::new();
        let mut update = ManagedResourceUpdate::default();
        let mut planning_error = None;
        let pairs = installed_php_pairs(&installed_tracks);
        let php_updates = pairs.into_iter().map(|(track, pair)| {
            let label = format!("php/frankenphp {track}");
            let result = (|| {
                for installed in pair.into_iter().flatten() {
                    self.validate_installed_track(installed)?;
                }
                let Some(selections) =
                    select_php_update(manifest, track, self.target_platform, pair)?
                else {
                    return Ok(None);
                };
                if !selections
                    .into_iter()
                    .zip(pair)
                    .any(|(selection, installed)| {
                        installed.is_none_or(|track| {
                            track.installed_version != *selection.artifact.artifact_version()
                        })
                    })
                {
                    return Ok(None);
                }
                self.plan_php_pair(selections).map(Some)
            })();
            (label, result, true)
        });

        let composer = composer_adapter()?;
        let artifact_updates = std::iter::once(&composer)
            .chain(resource_adapters)
            .flat_map(|adapter| {
                installed_tracks.iter().filter_map(move |installed| {
                    (&installed.resource_name == adapter.resource_name()
                        && installed.supports_update())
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
                    if !installed.needs_update(selection.artifact)? {
                        return Ok(None);
                    }
                    self.plan_artifact(adapter, selection).map(Some)
                })();

                (label, result, false)
            });

        for (label, result, php_pair) in php_updates.chain(artifact_updates) {
            match result {
                Ok(Some(planned)) => plan.push(planned),
                Ok(None) => {}
                Err(error) => {
                    if let Some(reason) =
                        self.blocked_update_reason(&error, manifest, &installed_tracks)
                    {
                        update.php_blocked |= php_pair;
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

    /// Validates that a [`ManagedResourceTrack`] has its recorded release and active pointer.
    pub fn validate_installed_track(
        &self,
        installed: &ManagedResourceTrack,
    ) -> ManagedResourceCommandResult<ArtifactInstall> {
        Ok(
            ArtifactInstaller::new(self.paths.resources()).validate_installed_release(
                &installed.resource_name,
                &installed.track,
                &installed.installed_version,
                &installed.current_artifact_path,
            )?,
        )
    }

    pub fn check_updates(
        &self,
        client: &dyn ResourceHttpClient,
    ) -> ManagedResourceCommandResult<ManagedResourceUpdateCheck> {
        let installed_tracks = self.list(None)?;
        let mut tracks: Vec<_> = installed_tracks
            .iter()
            .map(ManagedResourceUpdateCheckTrack::new)
            .collect();
        let refresh = self
            .cache
            .refresh(ManifestPolicy::LatestOnly, &self.manifest_url, client);
        let manifest = match refresh {
            Ok(refresh) => refresh.manifest,
            Err(ResourcesError::RequiresNewerPv {
                minimum_pv_version,
                current_pv_version,
            }) => {
                let blocker = ManagedResourceUpdateBlocker {
                    minimum_pv_version,
                    current_pv_version,
                };
                for check in &mut tracks {
                    check.blocked_by = Some(blocker.clone());
                }
                return Ok(ManagedResourceUpdateCheck {
                    tracks,
                    manifest_warnings: Vec::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };

        let mut pairs = BTreeMap::new();
        for (track, check) in installed_tracks.iter().zip(&mut tracks) {
            if let Err(error) = self.validate_installed_track(track) {
                check.status = ManagedResourceUpdateStatus::Failed;
                check.reason = Some(error.to_string());
                if track.resource_name.is_php_pair_member() {
                    let reason = format!(
                        "paired {} {} failed validation: {error}",
                        check.resource, check.track
                    );
                    pairs.insert(&track.track, PhpPairCheck::Invalid(reason));
                }
            }
        }
        for (track, pair) in installed_php_pairs(&installed_tracks) {
            pairs.entry(track).or_insert_with(|| {
                PhpPairCheck::Selection(select_php_update(
                    &manifest,
                    track,
                    self.target_platform,
                    pair,
                ))
            });
        }
        for (track, check) in installed_tracks.iter().zip(&mut tracks) {
            if check.status != ManagedResourceUpdateStatus::Failed {
                check.assess(track, &manifest, self.target_platform, &pairs);
            }
        }
        Ok(ManagedResourceUpdateCheck {
            tracks,
            manifest_warnings: manifest.warnings().to_vec(),
        })
    }

    /// Either half of a PHP/FrankenPHP pair requests removal of both in one transaction.
    pub fn uninstall(
        &self,
        resource_name: &ResourceName,
        track: &TrackName,
        options: ManagedResourceUninstallOptions,
    ) -> ManagedResourceCommandResult<()> {
        let name = registry::resolve_canonical(resource_name.as_str())?.name;
        track.ensure_concrete()?;
        let track = track.as_str();
        let tracks: &[ResourceTrack] = if resource_name.is_php_pair_member() {
            &[
                ResourceTrack::new("php", track),
                ResourceTrack::new("frankenphp", track),
            ]
        } else {
            &[ResourceTrack::new(name, track)]
        };
        let mut database = Database::open(&self.paths)?;
        let records = database.managed_resource_tracks()?;
        for target in tracks {
            let resource = &target.resource_name;
            // An uninstall that still waits, such as for a Project PHP serves, can be forced.
            let Some(installed) = ManagedResourceTrackRecord::find(&records, resource, track)
                .filter(|record| record.installed_version.is_some())
            else {
                return Err(ManagedResourceCommandError::TrackNotInstalled {
                    resource: resource.clone(),
                    track: track.to_owned(),
                });
            };
            if installed.usage_count > 0 && !options.force {
                return Err(ManagedResourceCommandError::TrackInUse {
                    resource: resource.clone(),
                    track: track.to_owned(),
                    usage_count: installed.usage_count,
                });
            }
        }

        // Only record intent. Reconciliation stops the runtime and removes data.
        database.record_managed_resource_tracks_removal_intent(
            tracks,
            options.prune,
            options.force,
        )?;
        Ok(())
    }

    pub fn list(
        &self,
        resource_name: Option<&ResourceName>,
    ) -> ManagedResourceCommandResult<Vec<ManagedResourceTrack>> {
        if let Some(resource_name) = resource_name {
            registry::resolve_canonical(resource_name.as_str())?;
        }

        ManagedResourceTrack::load(&Database::open(&self.paths)?, resource_name)
    }
}

impl ManagedResourceInstall {
    pub fn revoked_latest_warning(&self) -> Option<String> {
        let revoked = self.revoked_latest.as_ref()?;
        Some(format!(
            "newest {} artifact {} for track {} was revoked ({}); installed fallback {}",
            self.resource_name(),
            revoked.artifact_version,
            self.track(),
            revoked.reason,
            self.artifact_version(),
        ))
    }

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
    pub fn updated_php_without_blockers(&self) -> bool {
        !self.php_blocked
            && self
                .installs
                .iter()
                .any(|install| install.resource_name().is_php_pair_member())
    }

    pub fn rollback_caddy(&mut self, paths: &PvPaths) -> ManagedResourceCommandResult<bool> {
        self.rollback_group(
            paths,
            |install| install.resource_name().as_str() == "caddy",
            None,
        )
    }

    pub fn rollback_php_pair(
        &mut self,
        paths: &PvPaths,
        track: &str,
        manifest: &ArtifactManifest,
        target: TargetPlatform,
    ) -> ManagedResourceCommandResult<bool> {
        self.rollback_group(
            paths,
            |install| {
                install.resource_name().php_pair_index().is_some()
                    && install.track().as_str() == track
            },
            Some((manifest, target)),
        )
    }

    /// Verify both members before changing either pointer. Keep the installed releases on
    /// disk until their previous versions have been recorded together.
    fn rollback_group(
        &mut self,
        paths: &PvPaths,
        selected: impl Fn(&ManagedResourceInstall) -> bool,
        php_manifest: Option<(&ArtifactManifest, TargetPlatform)>,
    ) -> ManagedResourceCommandResult<bool> {
        let mut previous = Vec::new();
        for install in self.installs.iter().filter(|install| selected(install)) {
            let resource = install.resource_name();
            let track = install.track();
            let invalid = |reason| ResourcesError::InvalidArtifactLayout {
                resource: resource.to_string(),
                reason,
            };
            let Some((version, path)) = install.artifact_install.previous_release() else {
                return Err(invalid(format!("no previous release for track `{track}`")).into());
            };
            if version == install.artifact_version() {
                continue;
            }
            if let Some((manifest, target)) = php_manifest
                && manifest
                    .select_artifact(resource, track, version, target)?
                    .is_some_and(|artifact| artifact.revocation_state().is_revoked())
            {
                return Err(invalid(format!(
                    "previous release `{version}` for track `{track}` was revoked"
                ))
                .into());
            }
            if !state::fs::path_is_directory(&path)? {
                return Err(invalid(format!("previous release `{path}` is missing")).into());
            }
            previous.push((&install.artifact_install, version, path));
        }
        if previous.is_empty() {
            return Ok(false);
        }

        let mut database = Database::open(paths)?;
        let mut restore = || -> ManagedResourceCommandResult<()> {
            let mut records = Vec::new();
            for (install, version, path) in &previous {
                install.switch_to_previous_release()?;
                records.push(ManagedResourceTrackInstallInput {
                    resource_name: install.resource_name().as_str(),
                    track: install.track().as_str(),
                    installed_version: version.as_str(),
                    current_artifact_path: path,
                });
            }
            database.record_managed_resource_tracks_installed(&records)?;
            Ok(())
        };

        if let Err(original_error) = restore() {
            return Err(original_error.with_rollback(
                previous
                    .into_iter()
                    .map(|(install, _, _)| install.switch_to_installed_release()),
            ));
        }
        self.installs.retain(|install| !selected(install));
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

type InstalledPhpPair<'a> = [Option<&'a ManagedResourceTrack>; 2];

fn installed_php_pairs(
    tracks: &[ManagedResourceTrack],
) -> BTreeMap<&TrackName, InstalledPhpPair<'_>> {
    let mut pairs = BTreeMap::new();
    for track in tracks {
        if let Some(index) = track.resource_name.php_pair_index() {
            pairs.entry(&track.track).or_insert([None; 2])[index] = Some(track);
        }
    }
    pairs
}

// PHP and FrankenPHP move together, even when only one build revision changed.
fn select_php_update<'a>(
    manifest: &'a ArtifactManifest,
    track: &TrackName,
    target: TargetPlatform,
    installed: InstalledPhpPair<'_>,
) -> crate::Result<Option<[ManifestSelection<'a>; 2]>> {
    let selections = manifest.select_php_pair(track, target)?;
    for (member, selection) in installed.into_iter().zip(selections) {
        if let Some(member) = member
            && member.is_newer_than(selection.artifact)?
        {
            return Ok(None);
        }
    }
    Ok(Some(selections))
}

enum PhpPairCheck<'a> {
    Invalid(String),
    Selection(crate::Result<Option<[ManifestSelection<'a>; 2]>>),
}

impl ManagedResourceUpdateCheckTrack {
    // A track is blocked until both its local installation and the manifest permit selection.
    fn new(track: &ManagedResourceTrack) -> Self {
        Self {
            status: ManagedResourceUpdateStatus::Blocked,
            resource: track.resource_name.to_string(),
            track: track.track.to_string(),
            current_artifact_version: track.installed_version.to_string(),
            current_artifact_path: track.current_artifact_path.to_string(),
            latest_artifact_version: None,
            current_revocation: None,
            latest_revocation: None,
            blocked_by: None,
            reason: None,
        }
    }

    fn assess(
        &mut self,
        track: &ManagedResourceTrack,
        manifest: &ArtifactManifest,
        target: TargetPlatform,
        pairs: &BTreeMap<&TrackName, PhpPairCheck<'_>>,
    ) {
        // Selection reports missing metadata for the whole pair, even when only one
        // member is installed. A revoked member keeps that status through blockers.
        match track.metadata(manifest, target) {
            Ok(artifact) => {
                self.current_revocation =
                    artifact.and_then(update_revocation_from_current_artifact);
                if self.current_revocation.is_some() {
                    self.status = ManagedResourceUpdateStatus::Revoked;
                }
            }
            Err(error) if metadata_blocks_update(&error) => {}
            Err(error) => {
                self.status = ManagedResourceUpdateStatus::Unavailable;
                self.reason = Some(format!("artifact lookup failed: {error}"));
                return;
            }
        }
        let selection = if let Some(index) = track.resource_name.php_pair_index() {
            match &pairs[&track.track] {
                PhpPairCheck::Invalid(reason) => {
                    self.reason = Some(reason.clone());
                    return;
                }
                PhpPairCheck::Selection(pair) => pair
                    .clone()
                    .map(|selected| selected.map(|pair| pair[index])),
            }
        } else {
            manifest
                .select_latest(&track.resource_name, &track.track, target)
                .and_then(|selection| {
                    Ok((!track.is_newer_than(selection.artifact)?).then_some(selection))
                })
        };

        match selection {
            Ok(Some(selection)) => {
                let latest = selection.artifact.artifact_version();
                if self.current_revocation.is_none() {
                    self.status = if latest == &track.installed_version {
                        ManagedResourceUpdateStatus::Current
                    } else {
                        ManagedResourceUpdateStatus::UpdateAvailable
                    };
                }
                self.latest_artifact_version = Some(latest.to_string());
                self.latest_revocation = selection
                    .revoked_latest
                    .map(update_revocation_from_artifact);
            }
            Ok(None) if self.current_revocation.is_some() => {
                self.reason = Some("no newer replacement is available".to_owned());
            }
            Ok(None) => self.status = ManagedResourceUpdateStatus::Current,
            Err(ResourcesError::ArtifactRequiresNewerPv {
                minimum_pv_version,
                current_pv_version,
            }) if self.current_revocation.is_none() => {
                self.blocked_by = Some(ManagedResourceUpdateBlocker {
                    minimum_pv_version,
                    current_pv_version,
                });
            }
            Err(error) if metadata_blocks_update(&error) => {
                self.reason = Some(error.to_string());
            }
            Err(error) if self.current_revocation.is_none() => {
                self.status = ManagedResourceUpdateStatus::Unavailable;
                self.reason = Some(error.to_string());
            }
            Err(_) => {}
        }
    }
}

impl ManagedResourceTrack {
    fn needs_update(&self, artifact: &ManifestArtifact) -> crate::Result<bool> {
        Ok(artifact.artifact_version() != &self.installed_version
            && !self.is_newer_than(artifact)?)
    }

    fn is_newer_than(&self, artifact: &ManifestArtifact) -> crate::Result<bool> {
        Ok(artifact.artifact_version() != &self.installed_version
            && is_older(artifact, &self.current_artifact_path)?)
    }

    // Composer commands only manage track 2, even if another track is present.
    fn supports_update(&self) -> bool {
        self.resource_name.as_str() != "composer" || self.track.as_str() == COMPOSER_TRACK
    }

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

    pub fn load(
        database: &Database,
        resource_name: Option<&ResourceName>,
    ) -> ManagedResourceCommandResult<Vec<Self>> {
        let mut tracks = Vec::new();
        for record in database.managed_resource_tracks()? {
            if resource_name.is_some_and(|name| record.resource_name != name.as_str())
                || record.desired_state != ManagedResourceDesiredState::Installed
            {
                continue;
            }
            if let (Some(version), Some(path)) =
                (record.installed_version, record.current_artifact_path)
            {
                tracks.push(Self {
                    resource_name: ResourceName::new(record.resource_name)?,
                    track: TrackName::new(record.track)?,
                    installed_version: ArtifactVersion::new(version)?,
                    current_artifact_path: path,
                    usage_count: record.usage_count,
                });
            }
        }
        Ok(tracks)
    }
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
        match &install.kind {
            InstallKind::Artifact(adapter, resolved) => {
                let download = self.download(resolved).map_err(|failure| vec![failure])?;
                let install = commands
                    .prepare_artifact(
                        adapter,
                        resolved.selection,
                        DownloadSource::Prefetched(download),
                        progress,
                    )
                    .map_err(failure)?;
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
                commands
                    .prepare_php_pair(
                        [php.selection, frankenphp.selection],
                        [php_download, frankenphp_download].map(DownloadSource::Prefetched),
                        progress,
                    )
                    .and_then(|pair| commands.commit_php_pair(pair, None))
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
