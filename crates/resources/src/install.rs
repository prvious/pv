use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};

use camino::{Utf8Path, Utf8PathBuf};
use flate2::read::GzDecoder;
use tar::{Archive, EntryType};

use crate::{ArtifactVersion, ManifestArtifact, ResourceName, ResourcesError, Result, TrackName};
use pv_fs as fs;

static INSTALL_COUNTER: AtomicU64 = AtomicU64::new(0);

pub trait ResourceAdapter {
    fn resource_name(&self) -> &ResourceName;
    fn validate_installation(&self, root: &Utf8Path) -> Result<()>;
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
        adapter: &(impl ResourceAdapter + ?Sized),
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
        adapter: &(impl ResourceAdapter + ?Sized),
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
        if !exists && archive.is_none() {
            return Ok(None);
        }

        let mut previous_release = current_release_name(resource, &track_dir)?;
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
            let result =
                unpack_validate_and_promote(archive, &staging_dir, &release_path, adapter, version);
            let cleanup = fs::remove_dir_all_if_exists(&staging_dir);
            result?;
            cleanup?;
        }

        prune_old_releases(
            &releases_dir,
            version,
            previous_release.as_ref().map(ArtifactVersion::as_str),
        )?;
        update_current_pointer(&track_dir, version)?;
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

    pub fn has_valid_existing_release(
        &self,
        adapter: &(impl ResourceAdapter + ?Sized),
        track: &TrackName,
        artifact: &ManifestArtifact,
    ) -> Result<bool> {
        validate_artifact_matches_request(adapter.resource_name(), track, artifact)?;
        let release_path = self
            .resources_dir
            .join(adapter.resource_name().as_str())
            .join(track.as_str())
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
    ) -> Result<()> {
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
            return Ok(());
        }

        Err(ResourcesError::InvalidArtifactLayout {
            resource: resource_name.as_str().to_string(),
            reason: format!(
                "installed track `{track}` does not point to recorded artifact `{installed_version}`"
            ),
        })
    }
}

pub(crate) fn validate_artifact_matches_request(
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
    adapter: &(impl ResourceAdapter + ?Sized),
    artifact_version: &ArtifactVersion,
) -> Result<()> {
    fs::remove_dir_all_if_exists(staging_dir)?;
    fs::create_dir_all(staging_dir)?;
    let root = unpack_single_root_archive(archive_path, staging_dir)?;
    adapter.validate_installation(&root)?;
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
    let file = fs::open_file(archive_path)?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    let mut root_name: Option<String> = None;
    let entries = archive
        .entries()
        .map_err(|source| invalid_archive(archive_path, source))?;

    for entry in entries {
        let mut entry = entry.map_err(|source| invalid_archive(archive_path, source))?;
        if should_skip_archive_entry(entry.header().entry_type()) {
            continue;
        }
        validate_archive_entry_type(archive_path, entry.header().entry_type())?;
        let entry_path = entry
            .path()
            .map_err(|source| invalid_archive(archive_path, source))?;
        let relative_path = clean_archive_path(archive_path, &entry_path)?;
        let Some(first_component) = relative_path.components().next() else {
            continue;
        };

        match root_name.as_deref() {
            Some(root) if root != first_component.as_str() => {
                return Err(ResourcesError::InvalidArtifactArchive {
                    path: archive_path.to_string(),
                    reason: "archive must contain exactly one top-level directory".to_string(),
                });
            }
            None => root_name = Some(first_component.to_string()),
            _ => {}
        }

        let output_path = staging_dir.join(&relative_path);
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }

        entry
            .unpack(&output_path)
            .map_err(|source| invalid_archive(archive_path, source))?;
    }

    let Some(root_name) = root_name else {
        return Err(ResourcesError::InvalidArtifactArchive {
            path: archive_path.to_string(),
            reason: "archive is empty".to_string(),
        });
    };

    let root_path = staging_dir.join(root_name);
    if !fs::symlink_metadata(&root_path)?.is_dir() {
        return Err(ResourcesError::InvalidArtifactArchive {
            path: archive_path.to_string(),
            reason: "archive root is not a directory".to_string(),
        });
    }

    Ok(root_path)
}

fn should_skip_archive_entry(entry_type: EntryType) -> bool {
    entry_type.is_pax_global_extensions()
        || entry_type.is_pax_local_extensions()
        || entry_type.is_gnu_longname()
        || entry_type.is_gnu_longlink()
}

fn validate_archive_entry_type(archive_path: &Utf8Path, entry_type: EntryType) -> Result<()> {
    if entry_type.is_file() || entry_type.is_dir() {
        return Ok(());
    }

    Err(ResourcesError::InvalidArtifactArchive {
        path: archive_path.to_string(),
        reason: format!(
            "unsupported archive entry type `{}`",
            archive_entry_type_name(entry_type)
        ),
    })
}

fn archive_entry_type_name(entry_type: EntryType) -> &'static str {
    if entry_type.is_hard_link() {
        "hard link"
    } else if entry_type.is_symlink() {
        "symlink"
    } else if entry_type.is_character_special() {
        "character special"
    } else if entry_type.is_block_special() {
        "block special"
    } else if entry_type.is_fifo() {
        "fifo"
    } else if entry_type.is_contiguous() {
        "contiguous file"
    } else if entry_type.is_gnu_sparse() {
        "sparse file"
    } else {
        "unknown"
    }
}

fn clean_archive_path(archive_path: &Utf8Path, path: &Path) -> Result<Utf8PathBuf> {
    let mut clean = Utf8PathBuf::new();

    for component in path.components() {
        match component {
            Component::Normal(value) => {
                let Some(value) = value.to_str() else {
                    return Err(ResourcesError::InvalidArtifactArchive {
                        path: archive_path.to_string(),
                        reason: "archive entry path is not valid UTF-8".to_string(),
                    });
                };
                clean.push(value);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ResourcesError::InvalidArtifactArchive {
                    path: archive_path.to_string(),
                    reason: format!("archive entry `{}` is not relative", path.display()),
                });
            }
        }
    }

    if clean.as_str().is_empty() {
        return Err(ResourcesError::InvalidArtifactArchive {
            path: archive_path.to_string(),
            reason: "archive entry path is empty".to_string(),
        });
    }

    Ok(clean)
}

fn staging_dir(track_dir: &Utf8Path, artifact_version: &ArtifactVersion) -> Utf8PathBuf {
    let process_id = std::process::id();
    let counter = INSTALL_COUNTER.fetch_add(1, Ordering::Relaxed);

    track_dir.join(format!(
        ".installing-{}-{process_id}-{counter}",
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

    let target = read_link(&current_path)?;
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

fn prune_old_releases(
    releases_dir: &Utf8Path,
    current: &ArtifactVersion,
    previous: Option<&str>,
) -> Result<()> {
    for release in release_entries(releases_dir)? {
        if release.file_name() == Some(current.as_str()) || release.file_name() == previous {
            continue;
        }

        fs::remove_dir_all_if_exists(&release)?;
    }

    fs::sync_directory(releases_dir)?;

    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "resource installer owns release directory pruning"
)]
fn release_entries(path: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    let mut entries = Vec::new();

    for entry in std::fs::read_dir(path).map_err(|source| fs::Error::new(path, source))? {
        let entry = entry.map_err(|source| fs::Error::new(path, source))?;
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
                reason: "release path is not valid UTF-8".to_string(),
            }
        })?;
        entries.push(path);
    }

    Ok(entries)
}

fn invalid_archive(path: &Utf8Path, source: std::io::Error) -> ResourcesError {
    ResourcesError::InvalidArtifactArchive {
        path: path.to_string(),
        reason: source.to_string(),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "resource installer owns current symlink inspection"
)]
fn read_link(path: &Utf8Path) -> Result<String> {
    std::fs::read_link(path)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|source| ResourcesError::Filesystem {
            path: path.to_string(),
            reason: source.to_string(),
        })
}
