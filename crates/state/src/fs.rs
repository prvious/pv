use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};
pub(crate) use pv_fs::create_dir_all;
pub use pv_fs::{
    delete_dir_all, path_entry_exists, path_is_file, read_bytes, read_optional_to_string,
    read_to_string, remove_dir_all_if_exists, remove_file, remove_file_if_exists, rename,
    symlink as symlink_file,
};
use pv_fs::{file_mode, metadata, optional, set_mode};
use rustix::fs::OFlags;
#[cfg(target_os = "linux")]
use rustix::fs::ioctl_ficlone;
#[cfg(target_os = "macos")]
use rustix::fs::{CWD, CloneFlags, fclonefileat};

use crate::{PvPaths, Result, StateError, backup};

const USER_ONLY_DIR_MODE: u32 = 0o700;
const SENSITIVE_FILE_MODE: u32 = 0o600;
const EXECUTABLE_FILE_MODE: u32 = 0o700;

/// The dump snapshot, private client login and diagnostics share one
/// directory. JobsLock excludes other imports and allocation reconciliation.
pub const MYSQL_IMPORT_DIR: &str = "mysql-import";

/// Remove files left by an import that exited without running its destructors.
/// The caller must hold the jobs lock.
pub fn remove_interrupted_mysql_import(paths: &PvPaths) -> Result<()> {
    remove_dir_all_if_exists(&paths.run().join(MYSQL_IMPORT_DIR))?;
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LayoutInspection {
    pub name: &'static str,
    pub path: String,
    pub mode: String,
    pub owned_by_current_user: bool,
}

pub fn ensure_layout(paths: &PvPaths) -> Result<()> {
    for (_, directory) in paths.layout_directories() {
        ensure_user_dir(directory)?;
    }

    Ok(())
}

pub fn inspect_layout(paths: &PvPaths) -> Result<Vec<LayoutInspection>> {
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

pub fn migration_backups(paths: &PvPaths) -> Result<Vec<String>> {
    Ok(backup::migration_backups(paths)?.into_values().collect())
}

pub fn remove_daemon_socket(paths: &PvPaths) -> Result<()> {
    let path = paths.daemon_socket();

    if !path.exists() {
        return Ok(());
    }

    Ok(remove_file(&path)?)
}

pub fn write_sensitive_file(path: &Utf8Path, content: &str) -> Result<()> {
    ensure_parent_dir(path)?;
    pv_fs::replace_atomically(path, |file| {
        secure_sensitive_file(file.path())?;
        file.write_all(content.as_bytes())
            .map_err(|source| StateError::filesystem(file.path(), source))
    })?;
    secure_sensitive_file(path)
}

/// Reuse a generated file only if it already has the contents and protections a fresh
/// atomic write would give it. Leave links and unreadable files to the normal writer.
#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper owns direct file handles"
)]
pub fn sensitive_file_matches(path: &Utf8Path, content: &str) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let owner = current_uid();
    if !pv_fs::symlink_metadata(parent).is_ok_and(|directory| {
        directory.is_dir()
            && directory.uid() == owner
            && directory.mode() & 0o7777 == USER_ONLY_DIR_MODE
    }) {
        return false;
    }
    // Check and read the same descriptor. A substituted symlink or FIFO must not redirect
    // or block a reconciliation.
    let Ok(flags) = i32::try_from((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits()) else {
        return false;
    };
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
    else {
        return false;
    };
    let size = content.len() as u64;
    let mut bytes = Vec::new();
    file.metadata().is_ok_and(|entry| {
        entry.is_file()
            && entry.uid() == owner
            && entry.nlink() == 1
            && entry.mode() & 0o7777 == SENSITIVE_FILE_MODE
            && entry.len() == size
    }) && file.take(size + 1).read_to_end(&mut bytes).is_ok()
        && bytes == content.as_bytes()
}

pub fn copy_file_atomically(source: &Utf8Path, target: &Utf8Path) -> Result<()> {
    ensure_parent_dir(target)?;
    Ok(pv_fs::replace_atomically(target, |file| {
        pv_fs::copy_file(source, file.path())
    })?)
}

/// Try a copy-on-write clone in a private directory. On filesystems without
/// cloning, leave the destination absent so the caller can stream the copy.
pub fn try_clone_sensitive_file(source: impl AsFd, destination: &Utf8Path) -> Result<bool> {
    #[cfg(target_os = "macos")]
    // A clone inherits file flags, including Finder's Locked flag. Stream a
    // fresh file instead so PV can always chmod and remove its private copy.
    if !rustix::fs::fstat(&source).is_ok_and(|stat| stat.st_flags == 0)
        || fclonefileat(
            source,
            CWD,
            destination.as_std_path(),
            CloneFlags::NOOWNERCOPY,
        )
        .is_err()
    {
        return Ok(false);
    }
    #[cfg(target_os = "linux")]
    {
        let file = create_new_file(destination)?;
        if ioctl_ficlone(&file, source).is_err() {
            remove_file(destination)?;
            return Ok(false);
        }
    }
    secure_sensitive_file(destination)?;
    Ok(true)
}

#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper owns direct file handles"
)]
pub fn open_read_file(path: &Utf8Path) -> Result<Option<std::fs::File>> {
    Ok(optional(pv_fs::open_file(path))?)
}

/// Opens a file for reading and appending without following a symlink at `path`, then
/// proves through the open descriptor that it is a regular file with one link that this user owns.
#[expect(
    clippy::disallowed_types,
    reason = "PV filesystem helper owns direct file handles"
)]
pub fn open_private_append_file(path: &Utf8Path) -> Result<std::fs::File> {
    ensure_parent_dir(path)?;
    let no_follow = i32::try_from(OFlags::NOFOLLOW.bits())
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
pub fn open_inherited_pipe(fd: i32) -> Result<io::PipeReader> {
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
pub fn create_new_file(path: &Utf8Path) -> Result<std::fs::File> {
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
pub fn write_new_file(path: &Utf8Path, content: &str) -> Result<()> {
    let mut file = pv_fs::temporary_file(path)?;
    file.write_all(content.as_bytes())
        .map_err(|source| StateError::filesystem(file.path(), source))?;
    std::fs::hard_link(file.path(), path).map_err(|source| StateError::filesystem(path, source))?;
    let temporary = file.path().to_owned();
    file.close()
        .map_err(|source| StateError::filesystem(temporary, source))
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns path canonicalization"
)]
pub fn canonicalize(path: &Utf8Path) -> Result<Utf8PathBuf> {
    let canonical =
        std::fs::canonicalize(path).map_err(|source| StateError::filesystem(path, source))?;

    utf8_path(canonical, "path is not valid UTF-8")
}

fn utf8_path(path: PathBuf, message: &'static str) -> Result<Utf8PathBuf> {
    Utf8PathBuf::from_path_buf(path).map_err(|path| {
        StateError::filesystem(
            path.to_string_lossy().as_ref(),
            io::Error::new(io::ErrorKind::InvalidData, message),
        )
    })
}

/// The device and inode of the file at path, following symlinks.
pub fn file_identity(path: &Utf8Path) -> Result<Option<(u64, u64)>> {
    Ok(optional(metadata(path))?.map(|entry| (entry.dev(), entry.ino())))
}

pub fn modified_at(path: &Utf8Path) -> Result<Option<SystemTime>> {
    let modified = metadata(path).and_then(|entry| {
        entry
            .modified()
            .map_err(|source| pv_fs::Error::new(path, source))
    });
    Ok(optional(modified)?)
}

pub(crate) fn secure_database_files(paths: &PvPaths) -> Result<()> {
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

pub fn secure_sensitive_file(path: &Utf8Path) -> Result<()> {
    validate_owner(path)?;
    ensure_mode(path, SENSITIVE_FILE_MODE)
}

pub(crate) fn secure_executable_file(path: &Utf8Path) -> Result<()> {
    ensure_mode(path, EXECUTABLE_FILE_MODE)?;
    validate_owner(path)
}

/// Creates `path` if needed and makes it private to the current user. A directory that already
/// has the right mode is left untouched, so a command over existing state writes nothing.
pub fn ensure_user_dir(path: &Utf8Path) -> Result<()> {
    create_dir_all(path)?;
    validate_owner(path)?;
    ensure_mode(path, USER_ONLY_DIR_MODE)
}

fn ensure_parent_dir(path: &Utf8Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_user_dir(parent)?;
    }

    Ok(())
}

fn ensure_mode(path: &Utf8Path, expected: u32) -> Result<()> {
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

fn validate_owner(path: &Utf8Path) -> Result<()> {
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

/// The root of the Git checkout holding `path`: the nearest directory, `path` included, with a
/// `.git` entry. A main checkout's `.git` is a directory; a linked worktree's or a submodule's is a
/// file.
pub fn git_checkout_root(path: &Utf8Path) -> Result<Option<&Utf8Path>> {
    for ancestor in path.ancestors() {
        if path_entry_exists(&ancestor.join(".git"))? {
            return Ok(Some(ancestor));
        }
    }

    Ok(None)
}

pub fn path_is_directory(path: &Utf8Path) -> Result<bool> {
    Ok(optional(pv_fs::symlink_metadata(path))?.is_some_and(|entry| entry.is_dir()))
}

pub fn read_link(path: &Utf8Path) -> Result<Utf8PathBuf> {
    utf8_path(pv_fs::read_link(path)?, "symlink target is not valid UTF-8")
}

pub fn read_dir_paths(path: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    let Some(entries) = optional(pv_fs::read_dir(path))? else {
        return Ok(Vec::new());
    };
    entries
        .map(|entry| utf8_path(entry?.path(), "path is not valid UTF-8"))
        .collect()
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
