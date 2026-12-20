//! Filesystem operations shared by PV state, downloaded resources and project files.
//! Only operations that explicitly create parents do so. Callers decide whether to harden them.

use std::fs::Metadata;
#[cfg(unix)]
use std::fs::Permissions;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Builder, NamedUtf8TempFile};

#[cfg(windows)]
pub mod windows;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
#[error("filesystem error at {path:?}: {source}")]
pub struct Error {
    pub path: Utf8PathBuf,
    pub source: io::Error,
}

impl Error {
    pub fn new(path: &Utf8Path, source: io::Error) -> Self {
        Self {
            path: path.to_owned(),
            source,
        }
    }
}

/// Only a missing path counts as absent. Permission and other failures remain visible.
pub fn optional<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns direct file reads"
)]
pub fn read_to_string(path: &Utf8Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|source| Error::new(path, source))
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns direct file reads"
)]
pub fn read_bytes(path: &Utf8Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|source| Error::new(path, source))
}

/// Write in place, creating missing parents without changing their permissions.
/// Existing files retain their mode. Use [`write_with_mode`] for atomic replacement.
#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns in-place file writes"
)]
pub fn write_creating_parents(path: &Utf8Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
    }
    std::fs::write(path, content).map_err(|source| Error::new(path, source))
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns file copies"
)]
pub fn copy_file(source: &Utf8Path, destination: &Utf8Path) -> Result<()> {
    std::fs::copy(source, destination)
        .map(|_| ())
        .map_err(|source| Error::new(destination, source))
}

pub fn read_optional_to_string(path: &Utf8Path) -> Result<Option<String>> {
    optional(read_to_string(path))
}

pub fn metadata(path: &Utf8Path) -> Result<Metadata> {
    path.metadata().map_err(|source| Error::new(path, source))
}

#[cfg(unix)]
pub fn file_mode(path: &Utf8Path) -> Result<u32> {
    Ok(metadata(path)?.permissions().mode() & 0o777)
}

/// Keep the native target so callers can decide how to report a non-UTF-8 link.
pub fn read_link(path: &Utf8Path) -> Result<PathBuf> {
    path.read_link().map_err(|source| Error::new(path, source))
}

/// Preserve native entry names until the caller has filtered by name or file type.
#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper exposes native directory entries"
)]
pub fn read_dir(path: &Utf8Path) -> Result<impl Iterator<Item = Result<std::fs::DirEntry>>> {
    let with_path = |source| Error::new(path, source);
    Ok(path
        .read_dir()
        .map_err(with_path)?
        .map(move |entry| entry.map_err(with_path)))
}

/// Inspects the directory entry itself, including a dangling symlink.
pub fn symlink_metadata(path: &Utf8Path) -> Result<Metadata> {
    path.symlink_metadata()
        .map_err(|source| Error::new(path, source))
}

pub fn path_entry_exists(path: &Utf8Path) -> Result<bool> {
    Ok(optional(symlink_metadata(path))?.is_some())
}

pub fn path_is_file(path: &Utf8Path) -> Result<bool> {
    Ok(optional(symlink_metadata(path))?.is_some_and(|metadata| metadata.is_file()))
}

#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper owns direct file handles"
)]
pub fn open_file(path: &Utf8Path) -> Result<std::fs::File> {
    std::fs::File::open(path).map_err(|source| Error::new(path, source))
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns directory creation"
)]
pub fn create_dir_all(path: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(path).map_err(|source| Error::new(path, source))
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns permission updates"
)]
#[cfg(unix)]
pub fn set_mode(path: &Utf8Path, mode: u32) -> Result<()> {
    std::fs::set_permissions(path, Permissions::from_mode(mode))
        .map_err(|source| Error::new(path, source))
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns file removal"
)]
pub fn remove_file(path: &Utf8Path) -> Result<()> {
    std::fs::remove_file(path).map_err(|source| Error::new(path, source))
}

pub fn remove_file_if_exists(path: &Utf8Path) -> Result<()> {
    optional(remove_file(path))?;
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns tree removal"
)]
pub fn delete_dir_all(path: &Utf8Path) -> Result<()> {
    std::fs::remove_dir_all(path).map_err(|source| Error::new(path, source))
}

pub fn remove_dir_all_if_exists(path: &Utf8Path) -> Result<bool> {
    Ok(optional(delete_dir_all(path))?.is_some())
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns atomic renames"
)]
pub fn rename(from: &Utf8Path, to: &Utf8Path) -> Result<()> {
    std::fs::rename(from, to).map_err(|source| Error::new(to, source))
}

#[cfg(unix)]
pub fn sync_directory(path: &Utf8Path) -> Result<()> {
    open_file(path)?
        .sync_all()
        .map_err(|source| Error::new(path, source))
}

#[cfg(unix)]
fn sync_parent_directory(path: &Utf8Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

/// Exclusive, owner-only creation beside the destination keeps publication on the same device.
pub fn temporary_file(path: &Utf8Path) -> Result<NamedUtf8TempFile> {
    let mut builder = Builder::new();
    let prefix = format!("{}.", path.file_name().unwrap_or("pv"));
    builder.prefix(&prefix).suffix(".tmp");
    let parent = path.parent().unwrap_or_else(|| Utf8Path::new("."));
    #[cfg(unix)]
    let file = builder.tempfile_in(parent);
    #[cfg(windows)]
    let file = builder.make_in(parent, windows::create_private_file);
    file.map_err(|source| Error::new(path, source))
}

/// Publish only after the operation and file sync succeed. Drop removes an unfinished file.
pub fn replace_atomically<T, E: From<Error>>(
    path: &Utf8Path,
    operation: impl FnOnce(&mut NamedUtf8TempFile) -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    let mut file = temporary_file(path)?;
    let value = operation(&mut file)?;
    file.as_file()
        .sync_all()
        .map_err(|source| Error::new(file.path(), source))?;
    #[cfg(windows)]
    windows::publish(file, path)?;
    #[cfg(unix)]
    file.persist(path)
        .map_err(|error| Error::new(path, error.error))?;
    #[cfg(unix)]
    sync_parent_directory(path)?;
    Ok(value)
}

/// Preserve access to an existing Project file without changing its parent directory.
pub fn write_project_file(path: &Utf8Path, content: &str, new_mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        let mode = optional(file_mode(path))?.unwrap_or(new_mode);
        write_with_mode(path, content, mode)
    }
    #[cfg(windows)]
    {
        if !path_entry_exists(path)? {
            return write_with_mode(path, content, new_mode);
        }
        replace_preserving_access(path, content.as_bytes())
    }
}

/// Replace an existing file while retaining its Windows access rules.
#[cfg(windows)]
pub fn replace_preserving_access(path: &Utf8Path, bytes: &[u8]) -> Result<()> {
    replace_atomically(path, |file| {
        windows::copy_access(path, file.path())?;
        file.write_all(bytes)
            .map_err(|source| Error::new(file.path(), source))
    })
}

pub fn write_with_mode(path: &Utf8Path, content: &str, mode: u32) -> Result<()> {
    replace_atomically(path, |file| {
        #[cfg(unix)]
        file.as_file()
            .set_permissions(Permissions::from_mode(mode))
            .map_err(|source| Error::new(file.path(), source))?;
        #[cfg(windows)]
        if mode & 0o077 == 0 {
            windows::make_private(file.path())?;
        }
        file.write_all(content.as_bytes())
            .map_err(|source| Error::new(file.path(), source))
    })
}

#[cfg_attr(
    unix,
    expect(
        clippy::disallowed_methods,
        reason = "PV filesystem helper owns symlink creation"
    )
)]
pub fn symlink(target: &Utf8Path, link: &Utf8Path) -> Result<()> {
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(target, link);
    result.map_err(|source| Error::new(link, source))
}

/// Swap a relative release pointer, never exposing an interval without a current release.
#[cfg(unix)]
pub fn replace_symlink(target: &Utf8Path, link: &Utf8Path) -> Result<()> {
    let parent = link.parent().unwrap_or_else(|| Utf8Path::new("."));
    Builder::new()
        .suffix(".tmp")
        .make_in(parent, |temporary| {
            symlink(target, temporary).map_err(|error| error.source)
        })
        .map_err(|source| Error::new(link, source))?
        .persist(link)
        .map_err(|error| Error::new(link, error.error))?;
    sync_directory(parent)
}

/// Only for obsolete releases. Windows can keep executable images locked after
/// activation, so leave those entries for the next pruning pass.
pub fn prune_release(path: &Utf8Path) -> Result<()> {
    match remove_dir_all_if_exists(path) {
        Ok(_) => Ok(()),
        #[cfg(windows)]
        Err(error) if matches!(error.source.raw_os_error(), Some(5 | 32)) => Ok(()),
        Err(error) => Err(error),
    }
}
