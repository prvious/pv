use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};
use pv_fs::{file_mode, metadata, optional, set_mode};

use crate::{PvPaths, StateError, backup};

const USER_ONLY_DIR_MODE: u32 = 0o700;
const SENSITIVE_FILE_MODE: u32 = 0o600;
const EXECUTABLE_FILE_MODE: u32 = 0o700;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LayoutInspection {
    pub name: &'static str,
    pub path: String,
    pub mode: String,
    pub owned_by_current_user: bool,
}

pub fn ensure_layout(paths: &PvPaths) -> Result<(), StateError> {
    for (_, directory) in paths.layout_directories() {
        ensure_user_dir(directory)?;
    }

    Ok(())
}

pub fn inspect_layout(paths: &PvPaths) -> Result<Vec<LayoutInspection>, StateError> {
    let mut entries = Vec::new();

    for (name, directory) in paths.layout_directories() {
        let entry = metadata(directory)?;
        entries.push(LayoutInspection {
            name,
            path: display_path(paths, directory),
            mode: format!("{:o}", entry.mode() & 0o777),
            owned_by_current_user: entry.uid() == current_uid(),
        });
    }

    Ok(entries)
}

pub fn migration_backups(paths: &PvPaths) -> Result<Vec<String>, StateError> {
    backup::migration_backups(paths)
}

pub fn remove_daemon_socket(paths: &PvPaths) -> Result<(), StateError> {
    let path = paths.daemon_socket();

    if !path_exists(&path) {
        return Ok(());
    }

    remove_file(&path)
}

pub fn write_sensitive_file(path: &Utf8Path, content: &str) -> Result<(), StateError> {
    ensure_parent_dir(path)?;
    pv_fs::replace_atomically(path, |file| {
        secure_sensitive_file(file.path())?;
        file.write_all(content.as_bytes())
            .map_err(|source| StateError::filesystem(file.path(), source))
    })?;
    secure_sensitive_file(path)
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns atomic file copies"
)]
pub fn copy_file_atomically(source: &Utf8Path, target: &Utf8Path) -> Result<(), StateError> {
    ensure_parent_dir(target)?;
    pv_fs::replace_atomically(target, |file| {
        std::fs::copy(source, file.path())
            .map_err(|source| StateError::filesystem(file.path(), source))?;
        Ok(())
    })
}

/// Opens `path` for reading, or returns `None` when nothing exists there.
#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper owns direct file handles"
)]
pub fn open_read_file(path: &Utf8Path) -> Result<Option<std::fs::File>, StateError> {
    Ok(optional(pv_fs::open_file(path))?)
}

#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper owns direct file handles"
)]
pub fn open_append_file(path: &Utf8Path) -> Result<std::fs::File, StateError> {
    ensure_parent_dir(path)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| StateError::filesystem(path, source))?;
    secure_sensitive_file(path)?;

    Ok(file)
}

/// Opens a runtime log for reading and appending without following a symlink at `path`, then
/// proves through the open descriptor that it is a regular file with one link that this user owns.
#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper owns direct file handles"
)]
pub fn open_private_log_file(path: &Utf8Path) -> Result<std::fs::File, StateError> {
    ensure_parent_dir(path)?;
    let no_follow = i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits())
        .map_err(|error| StateError::filesystem(path, io::Error::other(error)))?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(SENSITIVE_FILE_MODE)
        .custom_flags(no_follow)
        .open(path)
        .map_err(|source| StateError::filesystem(path, source))?;
    let metadata = file
        .metadata()
        .map_err(|source| StateError::filesystem(path, source))?;
    if !metadata.file_type().is_file() || metadata.nlink() != 1 || metadata.uid() != current_uid() {
        return Err(StateError::filesystem(
            path.to_path_buf(),
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "log is not a private regular file",
            ),
        ));
    }
    file.set_permissions(std::fs::Permissions::from_mode(SENSITIVE_FILE_MODE))
        .map_err(|source| StateError::filesystem(path, source))?;

    Ok(file)
}

/// Opens the inherited pipe `fd` through `/dev/fd/<fd>`, which duplicates it, so the caller never
/// owns a raw descriptor. Fails unless `fd` is a pipe.
pub fn open_inherited_pipe(fd: i32) -> Result<io::PipeReader, StateError> {
    use rustix::fs::{FileType, Mode, OFlags};

    let path = Utf8PathBuf::from(format!("/dev/fd/{fd}"));
    let pipe = rustix::fs::open(
        path.as_std_path(),
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| StateError::filesystem(path.clone(), io::Error::from(error)))?;
    // Check the duplicate, never the path. macOS shares the vnode behind /dev/fd/<fd> between all
    // processes and resets its type on every lookup, so stat on the path fails with EBADF whenever
    // another process looks up the same number at that moment. Opening fails for a kqueue, which
    // fstat would also report as a FIFO.
    let stat = rustix::fs::fstat(&pipe)
        .map_err(|error| StateError::filesystem(path.clone(), io::Error::from(error)))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Fifo {
        return Err(StateError::filesystem(
            path,
            io::Error::new(io::ErrorKind::InvalidInput, "not a pipe"),
        ));
    }

    Ok(io::PipeReader::from(pipe))
}

#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper owns direct file handles"
)]
pub fn create_new_file(path: &Utf8Path) -> Result<std::fs::File, StateError> {
    ensure_parent_dir(path)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| StateError::filesystem(path, source))
}

/// Writes a new owner-only file in a directory PV doesn't own, such as a user's `.git` directory or
/// Project directory. It fails if the file exists and, unlike PV's own-file helpers, leaves the
/// directory's permissions alone. The content goes to a temporary file that a hard link then publishes only if nothing exists at
/// `path`, so a failed write or a crash never leaves a partly written file there.
#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns no-replace file publication"
)]
pub fn write_new_file(path: &Utf8Path, content: &str) -> Result<(), StateError> {
    let mut file = pv_fs::temporary_file(path)?;
    file.write_all(content.as_bytes())
        .map_err(|source| StateError::filesystem(file.path(), source))?;
    std::fs::hard_link(file.path(), path).map_err(|source| StateError::filesystem(path, source))?;
    let temporary = file.path().to_owned();
    file.close()
        .map_err(|source| StateError::filesystem(temporary, source))
}

pub fn read_to_string(path: &Utf8Path) -> Result<String, StateError> {
    Ok(pv_fs::read_to_string(path)?)
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns direct filesystem access"
)]
pub fn read_bytes(path: &Utf8Path) -> Result<Vec<u8>, StateError> {
    std::fs::read(path).map_err(|source| StateError::filesystem(path, source))
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns path canonicalization"
)]
pub fn canonicalize(path: &Utf8Path) -> Result<Utf8PathBuf, StateError> {
    let canonical =
        std::fs::canonicalize(path).map_err(|source| StateError::filesystem(path, source))?;

    Utf8PathBuf::from_path_buf(canonical).map_err(|canonical| {
        StateError::filesystem(
            canonical.to_string_lossy().as_ref(),
            io::Error::new(io::ErrorKind::InvalidData, "path is not valid UTF-8"),
        )
    })
}

/// The device and inode of the file at path, following symlinks.
pub fn file_identity(path: &Utf8Path) -> Result<Option<(u64, u64)>, StateError> {
    Ok(optional(metadata(path))?.map(|entry| (entry.dev(), entry.ino())))
}

pub fn modified_at(path: &Utf8Path) -> Result<Option<SystemTime>, StateError> {
    let modified = metadata(path).and_then(|entry| {
        entry
            .modified()
            .map_err(|source| pv_fs::Error::new(path, source))
    });
    Ok(optional(modified)?)
}

pub(crate) fn database_exists(paths: &PvPaths) -> bool {
    path_exists(paths.db())
}

pub(crate) fn secure_database_files(paths: &PvPaths) -> Result<(), StateError> {
    secure_sensitive_file(paths.db())?;

    // SQLite can remove either sidecar while another connection closes.
    for name in ["pv.db-wal", "pv.db-shm"] {
        match secure_sensitive_file(&paths.root().join(name)) {
            Ok(()) => {}
            Err(StateError::Filesystem { source, .. })
                if source.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn secure_sensitive_file(path: &Utf8Path) -> Result<(), StateError> {
    validate_owner(path)?;
    ensure_mode(path, SENSITIVE_FILE_MODE)
}

pub(crate) fn secure_executable_file(path: &Utf8Path) -> Result<(), StateError> {
    ensure_mode(path, EXECUTABLE_FILE_MODE)?;
    validate_owner(path)
}

/// Creates `path` if needed and makes it private to the current user. A directory that already
/// has the right mode is left untouched, so a command over existing state writes nothing.
pub fn ensure_user_dir(path: &Utf8Path) -> Result<(), StateError> {
    create_dir_all(path)?;
    validate_owner(path)?;
    ensure_mode(path, USER_ONLY_DIR_MODE)
}

fn ensure_parent_dir(path: &Utf8Path) -> Result<(), StateError> {
    if let Some(parent) = path.parent() {
        ensure_user_dir(parent)?;
    }

    Ok(())
}

pub(crate) fn create_dir_all(path: &Utf8Path) -> Result<(), StateError> {
    Ok(pv_fs::create_dir_all(path)?)
}

pub fn rename(from: &Utf8Path, to: &Utf8Path) -> Result<(), StateError> {
    Ok(pv_fs::rename(from, to)?)
}

pub fn remove_file(path: &Utf8Path) -> Result<(), StateError> {
    Ok(pv_fs::remove_file(path)?)
}

pub fn read_optional_to_string(path: &Utf8Path) -> Result<Option<String>, StateError> {
    Ok(pv_fs::read_optional_to_string(path)?)
}

pub fn remove_file_if_exists(path: &Utf8Path) -> Result<(), StateError> {
    Ok(pv_fs::remove_file_if_exists(path)?)
}

/// Returns whether the directory was present.
pub fn remove_dir_all_if_exists(path: &Utf8Path) -> Result<bool, StateError> {
    Ok(pv_fs::remove_dir_all_if_exists(path)?)
}

pub fn delete_dir_all(path: &Utf8Path) -> Result<(), StateError> {
    Ok(pv_fs::delete_dir_all(path)?)
}

fn ensure_mode(path: &Utf8Path, expected: u32) -> Result<(), StateError> {
    if file_mode(path)? != expected {
        set_mode(path, expected)?;
    }
    let actual = file_mode(path)?;

    if actual == expected {
        return Ok(());
    }

    Err(StateError::UnsafePermissions {
        path: path.to_path_buf(),
        expected,
        actual,
    })
}

fn validate_owner(path: &Utf8Path) -> Result<(), StateError> {
    let expected = current_uid();
    let actual = metadata(path)?.uid();

    if actual == expected {
        return Ok(());
    }

    Err(StateError::UnexpectedOwner {
        path: path.to_path_buf(),
        expected,
        actual,
    })
}

pub fn path_exists(path: &Utf8Path) -> bool {
    path.exists()
}

pub fn path_entry_exists(path: &Utf8Path) -> Result<bool, StateError> {
    Ok(pv_fs::path_entry_exists(path)?)
}

/// The root of the Git checkout holding `path`: the nearest directory, `path` included, with a
/// `.git` entry. A main checkout's `.git` is a directory; a linked worktree's or a submodule's is a
/// file.
pub fn git_checkout_root(path: &Utf8Path) -> Result<Option<&Utf8Path>, StateError> {
    for ancestor in path.ancestors() {
        if path_entry_exists(&ancestor.join(".git"))? {
            return Ok(Some(ancestor));
        }
    }

    Ok(None)
}

pub fn path_is_file(path: &Utf8Path) -> Result<bool, StateError> {
    Ok(pv_fs::path_is_file(path)?)
}

pub fn path_is_directory(path: &Utf8Path) -> Result<bool, StateError> {
    Ok(optional(pv_fs::symlink_metadata(path))?.is_some_and(|entry| entry.is_dir()))
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns direct filesystem access"
)]
pub fn read_link(path: &Utf8Path) -> Result<Utf8PathBuf, StateError> {
    let target = std::fs::read_link(path).map_err(|source| StateError::filesystem(path, source))?;

    Utf8PathBuf::from_path_buf(target).map_err(|path| {
        StateError::filesystem(
            path.to_string_lossy().as_ref(),
            io::Error::new(
                io::ErrorKind::InvalidData,
                "symlink target is not valid UTF-8",
            ),
        )
    })
}

pub fn symlink_file(target: &Utf8Path, link: &Utf8Path) -> Result<(), StateError> {
    Ok(pv_fs::symlink(target, link)?)
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns direct directory reads"
)]
pub fn read_dir_paths(path: &Utf8Path) -> Result<Vec<Utf8PathBuf>, StateError> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(StateError::filesystem(path, source)),
    };
    let mut paths = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|source| StateError::filesystem(path, source))?;
        let path = entry.path();
        let path = Utf8PathBuf::from_path_buf(path).map_err(|path| {
            StateError::filesystem(
                path.to_string_lossy().as_ref(),
                io::Error::new(io::ErrorKind::InvalidData, "path is not valid UTF-8"),
            )
        })?;
        paths.push(path);
    }

    Ok(paths)
}

fn display_path(paths: &PvPaths, path: &Utf8Path) -> String {
    if path == paths.root() {
        return "~/.pv".to_string();
    }

    match path.strip_prefix(paths.root()) {
        Ok(relative) => relative.to_string(),
        Err(_) => path.to_string(),
    }
}

fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use crate::StateError;
    use crate::testing::test_home;

    use super::{secure_database_files, symlink_file, write_sensitive_file};

    #[test]
    fn database_hardening_ignores_only_missing_sidecars() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        assert!(matches!(
            secure_database_files(&paths),
            Err(StateError::Filesystem { path, source })
                if path == paths.db() && source.kind() == ErrorKind::NotFound
        ));

        write_sensitive_file(paths.db(), "")?;
        secure_database_files(&paths)?;
        let wal = paths.root().join("pv.db-wal");
        assert!(!wal.exists());

        // A symlink loop is a real I/O error, not an absent WAL.
        symlink_file(&wal, &wal)?;
        assert!(matches!(
            secure_database_files(&paths),
            Err(StateError::Filesystem { path, source })
                if path == wal && source.kind() != ErrorKind::NotFound
        ));
        Ok(())
    }
}
