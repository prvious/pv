use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};

use camino::{Utf8Path, Utf8PathBuf};
use flate2::read::GzDecoder;
use tar::{Archive, EntryType};

use crate::{
    ArtifactVersion, ManifestArtifact, PublishedAt, ResourceAdapter, ResourceName, ResourcesError,
    Result, TrackName,
};
use pv_fs as fs;

static INSTALL_COUNTER: AtomicU64 = AtomicU64::new(0);
pub(crate) const PUBLICATION_TIME: &str = ".pv-published-at";
const STAGING_PREFIX: &str = ".installing-";

// The other channel may never have listed the installed build. Keep its ordering
// key with the release so switching the current pointer also restores the key.
pub(crate) fn is_older(artifact: &ManifestArtifact, current: &Utf8Path) -> Result<bool> {
    let published_at = fs::read_to_string(&current.join(PUBLICATION_TIME))?;
    Ok(artifact.published_at() < &PublishedAt::parse(published_at)?)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactInstaller {
    resources_dir: Utf8PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactInstall {
    resource_name: ResourceName,
    track: TrackName,
    artifact_version: ArtifactVersion,
    release_path: Utf8PathBuf,
    track_dir: Utf8PathBuf,
    previous_release: Option<ArtifactVersion>,
    release_existed_before: bool,
}

impl ArtifactInstaller {
    pub fn new(resources_dir: impl Into<Utf8PathBuf>) -> Self {
        Self {
            resources_dir: resources_dir.into(),
        }
    }

    pub fn install(
        &self,
        adapter: &ResourceAdapter,
        track: &TrackName,
        artifact: &ManifestArtifact,
        archive_path: &Utf8Path,
    ) -> Result<ArtifactInstall> {
        Ok(self
            .try_install(adapter, track, artifact, Some(archive_path))?
            .expect("an archive was supplied for a missing or corrupt release"))
    }

    /// With no archive, activate an existing release or return None to request a download.
    /// Check the release again after downloading in case another install finished first.
    pub(crate) fn try_install(
        &self,
        adapter: &ResourceAdapter,
        track: &TrackName,
        artifact: &ManifestArtifact,
        archive: Option<&Utf8Path>,
    ) -> Result<Option<ArtifactInstall>> {
        let resource = adapter.resource_name();
        validate_artifact_matches_request(resource, track, artifact)?;
        let version = artifact.artifact_version();
        let track_dir = self
            .resources_dir
            .join(resource.as_str())
            .join(track.as_str());
        let releases_dir = track_dir.join("releases");
        let release_path = releases_dir.join(version.as_str());
        let exists = release_path.exists();
        let mut previous_release = replaceable_release(&track_dir, artifact)?;
        if !exists && archive.is_none() {
            return Ok(None);
        }

        let release_existed_before = exists && adapter.validate_installation(&release_path).is_ok();
        if !release_existed_before {
            if exists {
                fs::remove_dir_all_if_exists(&release_path)?;
                fs::sync_directory(&releases_dir)?;
                if previous_release.as_ref() == Some(version) {
                    fs::remove_file_if_exists(&track_dir.join("current"))?;
                    fs::sync_directory(&track_dir)?;
                }
            }
            let Some(archive) = archive else {
                return Ok(None);
            };
            if exists {
                previous_release = current_release_name(resource, &track_dir)?;
            }
            fs::create_dir_all(&releases_dir)?;
            let staging_dir = staging_dir(&track_dir, version);
            let result = unpack_validate_and_promote(
                archive,
                &staging_dir,
                &release_path,
                adapter,
                artifact,
            );
            let cleanup = fs::remove_dir_all_if_exists(&staging_dir);
            result?;
            cleanup?;
        }

        prune_old_releases(
            &releases_dir,
            version,
            previous_release.as_ref().map(ArtifactVersion::as_str),
        )?;
        if previous_release.as_ref() != Some(version) {
            update_current_pointer(&track_dir, version)?;
        }
        Ok(Some(ArtifactInstall {
            resource_name: resource.clone(),
            track: track.clone(),
            artifact_version: version.clone(),
            release_path,
            track_dir,
            previous_release,
            release_existed_before,
        }))
    }

    /// Fails when `artifact` can't be installed at all, before anything is downloaded for it.
    pub fn has_valid_existing_release(
        &self,
        adapter: &ResourceAdapter,
        track: &TrackName,
        artifact: &ManifestArtifact,
    ) -> Result<bool> {
        validate_artifact_matches_request(adapter.resource_name(), track, artifact)?;
        let track_dir = self
            .resources_dir
            .join(adapter.resource_name().as_str())
            .join(track.as_str());
        replaceable_release(&track_dir, artifact)?;
        let release_path = track_dir
            .join("releases")
            .join(artifact.artifact_version().as_str());

        Ok(release_path.exists() && adapter.validate_installation(&release_path).is_ok())
    }

    pub(crate) fn validate_installed_release(
        &self,
        resource_name: &ResourceName,
        track: &TrackName,
        installed_version: &ArtifactVersion,
        current_artifact_path: &Utf8Path,
    ) -> Result<ArtifactInstall> {
        let track_dir = self
            .resources_dir
            .join(resource_name.as_str())
            .join(track.as_str());
        let expected_artifact_path = track_dir.join("releases").join(installed_version.as_str());
        let current_release = current_release_name(resource_name, &track_dir)?;

        if expected_artifact_path.exists()
            && current_artifact_path == expected_artifact_path
            && current_release.as_ref() == Some(installed_version)
        {
            return Ok(ArtifactInstall {
                resource_name: resource_name.clone(),
                track: track.clone(),
                artifact_version: installed_version.clone(),
                release_path: expected_artifact_path,
                track_dir,
                previous_release: current_release,
                release_existed_before: true,
            });
        }

        Err(ResourcesError::InvalidArtifactLayout {
            resource: resource_name.as_str().to_string(),
            reason: format!(
                "installed track `{track}` does not point to recorded artifact `{installed_version}`"
            ),
        })
    }
}

fn validate_artifact_matches_request(
    resource_name: &ResourceName,
    track: &TrackName,
    artifact: &ManifestArtifact,
) -> Result<()> {
    if artifact.resource_name() == resource_name && artifact.track() == track {
        return Ok(());
    }

    Err(ResourcesError::InvalidArtifactLayout {
        resource: resource_name.as_str().to_string(),
        reason: format!(
            "artifact belongs to `{}` track `{}`, not `{}` track `{}`",
            artifact.resource_name(),
            artifact.track(),
            resource_name,
            track
        ),
    })
}

impl ArtifactInstall {
    pub(crate) fn rollback(&self) -> Result<()> {
        self.switch_to_previous_release()?;
        if !self.release_existed_before {
            fs::remove_dir_all_if_exists(&self.release_path)?;
            fs::sync_directory(&self.track_dir.join("releases"))?;
        }
        Ok(())
    }

    pub(crate) fn switch_to_previous_release(&self) -> Result<()> {
        if let Some(previous) = &self.previous_release {
            update_current_pointer(&self.track_dir, previous)?;
        } else {
            fs::remove_file_if_exists(&self.current_path())?;
            fs::sync_directory(&self.track_dir)?;
        }
        Ok(())
    }

    pub(crate) fn switch_to_installed_release(&self) -> Result<()> {
        update_current_pointer(&self.track_dir, &self.artifact_version)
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

    pub fn release_path(&self) -> &Utf8Path {
        &self.release_path
    }

    pub fn current_path(&self) -> Utf8PathBuf {
        self.track_dir.join("current")
    }

    pub(crate) fn previous_release(&self) -> Option<(&ArtifactVersion, Utf8PathBuf)> {
        let version = self.previous_release.as_ref()?;
        Some((
            version,
            self.track_dir.join("releases").join(version.as_str()),
        ))
    }
}

fn unpack_validate_and_promote(
    archive_path: &Utf8Path,
    staging_dir: &Utf8Path,
    release_path: &Utf8Path,
    adapter: &ResourceAdapter,
    artifact: &ManifestArtifact,
) -> Result<()> {
    let artifact_version = artifact.artifact_version();
    fs::remove_dir_all_if_exists(staging_dir)?;
    fs::create_dir_all(staging_dir)?;
    let root = unpack_single_root_archive(archive_path, staging_dir)?;
    adapter.validate_installation(&root)?;
    fs::write_with_mode(
        &root.join(PUBLICATION_TIME),
        &artifact.published_at().rfc3339(),
        0o600,
    )?;
    fs::rename(&root, release_path)?;

    if let Some(parent) = release_path.parent() {
        fs::sync_directory(parent)?;
    }

    if !release_path.exists() {
        return Err(ResourcesError::InvalidArtifactLayout {
            resource: adapter.resource_name().as_str().to_string(),
            reason: format!("artifact `{artifact_version}` was not installed"),
        });
    }

    Ok(())
}

fn unpack_single_root_archive(
    archive_path: &Utf8Path,
    staging_dir: &Utf8Path,
) -> Result<Utf8PathBuf> {
    let mut archive = Archive::new(GzDecoder::new(fs::open_file(archive_path)?));
    let mut root_name: Option<String> = None;
    let entries = archive
        .entries()
        .map_err(|source| invalid_archive(archive_path, source))?;

    for entry in entries {
        let mut entry = entry.map_err(|source| invalid_archive(archive_path, source))?;
        let unsupported = match entry.header().entry_type() {
            EntryType::Regular | EntryType::Directory => None,
            EntryType::XGlobalHeader
            | EntryType::XHeader
            | EntryType::GNULongName
            | EntryType::GNULongLink => continue,
            EntryType::Link => Some("hard link"),
            EntryType::Symlink => Some("symlink"),
            EntryType::Char => Some("character special"),
            EntryType::Block => Some("block special"),
            EntryType::Fifo => Some("fifo"),
            EntryType::Continuous => Some("contiguous file"),
            EntryType::GNUSparse => Some("sparse file"),
            _ => Some("unknown"),
        };
        if let Some(kind) = unsupported {
            return Err(invalid_archive(
                archive_path,
                format!("unsupported archive entry type `{kind}`"),
            ));
        }
        let entry_path = entry
            .path()
            .map_err(|source| invalid_archive(archive_path, source))?;
        let relative_path = clean_archive_path(archive_path, &entry_path)?;
        let first = relative_path
            .components()
            .next()
            .ok_or_else(|| invalid_archive(archive_path, "archive entry path is empty"))?;
        let root = root_name.get_or_insert_with(|| first.to_string());
        if root != first.as_str() {
            return Err(invalid_archive(
                archive_path,
                "archive must contain exactly one top-level directory",
            ));
        }

        let output_path = staging_dir.join(&relative_path);
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }

        entry
            .unpack(&output_path)
            .map_err(|source| invalid_archive(archive_path, source))?;
    }

    let root = root_name.ok_or_else(|| invalid_archive(archive_path, "archive is empty"))?;
    let root_path = staging_dir.join(root);
    if !fs::symlink_metadata(&root_path)?.is_dir() {
        return Err(invalid_archive(
            archive_path,
            "archive root is not a directory",
        ));
    }
    Ok(root_path)
}

fn clean_archive_path(archive_path: &Utf8Path, path: &Path) -> Result<Utf8PathBuf> {
    let mut clean = Utf8PathBuf::new();

    for component in path.components() {
        match component {
            Component::Normal(value) => clean.push(value.to_str().ok_or_else(|| {
                invalid_archive(archive_path, "archive entry path is not valid UTF-8")
            })?),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(invalid_archive(
                    archive_path,
                    format!("archive entry `{}` is not relative", path.display()),
                ));
            }
        }
    }
    Ok(clean)
}

/// Deletes the releases of every track on disk, even one an interrupted install left without a
/// record. It never searches through a symlink, whose target may hold other programs.
pub fn remove_all_releases(resources_dir: &Utf8Path) -> Result<()> {
    let root = fs::optional(fs::symlink_metadata(resources_dir))?;
    if !root.is_some_and(|root| root.is_dir()) {
        return Ok(());
    }
    for resource_dir in child_directories(resources_dir)? {
        for track_dir in child_directories(&resource_dir)? {
            remove_track_releases(&track_dir)?;
        }
    }
    Ok(())
}

/// Deletes a track's releases, its `current` link and its unfinished installs. Its data and
/// settings stay. The caller must first stop every runtime that uses them.
pub fn remove_track_releases(track_dir: &Utf8Path) -> Result<()> {
    // The link goes first: an install refuses one whose release is missing.
    fs::remove_file_if_exists(&track_dir.join("current"))?;
    fs::remove_dir_atomically(&track_dir.join("releases"))?;
    if !fs::path_entry_exists(track_dir)? {
        return Ok(());
    }
    for path in child_directories(track_dir)? {
        if path
            .file_name()
            .is_some_and(|name| name.starts_with(STAGING_PREFIX))
        {
            fs::remove_dir_all_if_exists(&path)?;
        }
    }
    Ok(())
}

fn staging_dir(track_dir: &Utf8Path, artifact_version: &ArtifactVersion) -> Utf8PathBuf {
    let process_id = std::process::id();
    let counter = INSTALL_COUNTER.fetch_add(1, Ordering::Relaxed);

    track_dir.join(format!(
        "{STAGING_PREFIX}{}-{process_id}-{counter}",
        artifact_version.as_str()
    ))
}

fn update_current_pointer(track_dir: &Utf8Path, artifact_version: &ArtifactVersion) -> Result<()> {
    fs::replace_symlink(
        Utf8Path::new(&format!("releases/{}", artifact_version.as_str())),
        &track_dir.join("current"),
    )?;
    Ok(())
}

fn current_release_name(
    resource_name: &ResourceName,
    track_dir: &Utf8Path,
) -> Result<Option<ArtifactVersion>> {
    let current_path = track_dir.join("current");
    if !fs::path_entry_exists(&current_path)? {
        return Ok(None);
    }

    let target = fs::read_link(&current_path)?.to_string_lossy().into_owned();
    let invalid = || ResourcesError::InvalidArtifactLayout {
        resource: resource_name.to_string(),
        reason: format!("current pointer `{current_path}` targets invalid release `{target}`"),
    };
    let version = target.strip_prefix("releases/").ok_or_else(invalid)?;
    let version = ArtifactVersion::new(version).map_err(|_| invalid())?;
    let target_path = track_dir.join(&target);
    if !fs::path_entry_exists(&target_path)? || !fs::symlink_metadata(&target_path)?.is_dir() {
        return Err(invalid());
    }
    Ok(Some(version))
}

/// The active release, unless `artifact` is an older build than that one.
fn replaceable_release(
    track_dir: &Utf8Path,
    artifact: &ManifestArtifact,
) -> Result<Option<ArtifactVersion>> {
    let resource = artifact.resource_name();
    let version = artifact.artifact_version();
    let current = current_release_name(resource, track_dir)?;
    if let Some(current) = &current
        && current != version
        && is_older(artifact, &track_dir.join("releases").join(current.as_str()))?
    {
        return Err(ResourcesError::Downgrade {
            resource: resource.to_string(),
            track: artifact.track().to_string(),
            installed: current.to_string(),
            candidate: version.to_string(),
        });
    }
    Ok(current)
}

fn prune_old_releases(
    releases_dir: &Utf8Path,
    current: &ArtifactVersion,
    previous: Option<&str>,
) -> Result<()> {
    let mut removed = false;
    for release in child_directories(releases_dir)? {
        if release.file_name() == Some(current.as_str()) || release.file_name() == previous {
            continue;
        }

        removed |= fs::remove_dir_all_if_exists(&release)?;
    }

    if removed {
        fs::sync_directory(releases_dir)?;
    }

    Ok(())
}

fn child_directories(path: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    let mut entries = Vec::new();

    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !entry
            .file_type()
            .map_err(|source| fs::Error::new(path, source))?
            .is_dir()
        {
            continue;
        }

        let path = Utf8PathBuf::from_path_buf(entry.path()).map_err(|path| {
            ResourcesError::Filesystem {
                path: path.to_string_lossy().into_owned(),
                reason: "path is not valid UTF-8".to_string(),
            }
        })?;
        entries.push(path);
    }

    Ok(entries)
}

fn invalid_archive(path: &Utf8Path, reason: impl ToString) -> ResourcesError {
    ResourcesError::InvalidArtifactArchive {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}
