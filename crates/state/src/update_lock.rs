#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};

use camino::{Utf8Path, Utf8PathBuf};
#[cfg(unix)]
use rustix::fs::FlockOperation;

use crate::{PvPaths, StateError, fs};

#[derive(Debug)]
#[expect(
    clippy::disallowed_types,
    reason = "coordination lock guard owns the OS-locked file handle"
)]
pub struct UpdateLock {
    _file: std::fs::File,
}

#[derive(Debug)]
#[must_use = "dropping the guard releases the daemon jobs lock"]
#[expect(
    clippy::disallowed_types,
    reason = "coordination lock guard owns the OS-locked file handle"
)]
pub struct JobsLock {
    _file: std::fs::File,
}

#[derive(Debug)]
#[expect(
    clippy::disallowed_types,
    reason = "privileged-helper lifecycle lock guard owns the OS-locked file handle"
)]
pub struct HelperLifecycleLock {
    _file: std::fs::File,
}

/// Excludes state deletion from foreground mutations and daemon bootstrap.
#[derive(Debug)]
#[must_use = "dropping the guard releases lifecycle admission"]
#[expect(
    clippy::disallowed_types,
    reason = "coordination lock guard owns the OS-locked file handle"
)]
pub struct RuntimeLifecycleLock {
    _file: std::fs::File,
}

/// Reserves one runtime subject for one monitor. A controller acquires it before starting the
/// monitor and passes the same locked file to the monitor as stdin, so the reservation stays held,
/// with no gap, until the monitor process dies.
#[derive(Debug)]
#[must_use = "dropping the reservation lets another monitor start for this subject"]
#[expect(
    clippy::disallowed_types,
    reason = "monitor reservation owns the OS-locked file handle"
)]
pub struct MonitorReservation {
    file: std::fs::File,
    path: Utf8PathBuf,
}

impl MonitorReservation {
    pub fn acquire(paths: &PvPaths, subject: &str) -> Result<Self, StateError> {
        require_file_locking()?;
        fs::ensure_user_dir(paths.run())?;
        fs::ensure_user_dir(&paths.monitors())?;
        let path = paths.monitor_lock(subject);
        let file = open_lock_file(&path)?;
        fs::secure_sensitive_file(&path)?;
        lock_exclusively(&file, &path)?;

        Ok(Self { file, path })
    }

    /// Checks existing reservations without waiting. An unlocked file is harmless.
    pub fn require_none_held(paths: &PvPaths) -> Result<(), StateError> {
        for path in fs::read_dir_paths(&paths.monitors())? {
            if path.extension() == Some("lock") && fs::path_is_file(&path)? {
                require_lock_not_held(&path)?;
            }
        }
        Ok(())
    }

    /// Another descriptor for the same locked file, for a child process's stdin. The lock stays
    /// held while any descriptor for the file is open.
    pub fn child_stdio(&self) -> Result<std::process::Stdio, StateError> {
        let file = self
            .file
            .try_clone()
            .map_err(|source| StateError::filesystem(self.path.clone(), source))?;

        Ok(file.into())
    }
}

#[cfg(unix)]
impl MonitorReservation {
    /// Adopts a reservation inherited as `descriptor`. It must be `subject`'s lock file, and it
    /// must hold the lock: locking again succeeds on the open file that already holds it.
    pub fn adopt(paths: &PvPaths, subject: &str, descriptor: OwnedFd) -> Result<Self, StateError> {
        let path = paths.monitor_lock(subject);
        let held = rustix::fs::fstat(&descriptor)
            .map_err(|error| StateError::filesystem(path.clone(), io::Error::from(error)))?;
        let expected = rustix::fs::statat(
            rustix::fs::CWD,
            path.as_std_path(),
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|error| StateError::filesystem(path.clone(), io::Error::from(error)))?;
        if rustix::fs::FileType::from_raw_mode(held.st_mode) != rustix::fs::FileType::RegularFile
            || held.st_dev != expected.st_dev
            || held.st_ino != expected.st_ino
        {
            return Err(StateError::filesystem(
                path,
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "inherited descriptor is not this monitor's reservation",
                ),
            ));
        }
        lock_exclusively(&descriptor, &path)?;

        Ok(Self {
            file: descriptor.into(),
            path,
        })
    }
}

impl RuntimeLifecycleLock {
    pub fn acquire_shared(paths: &PvPaths) -> Result<Self, StateError> {
        Self::acquire(paths, false)
    }

    pub fn acquire_exclusive(paths: &PvPaths) -> Result<Self, StateError> {
        Self::acquire(paths, true)
    }

    fn acquire(paths: &PvPaths, exclusive: bool) -> Result<Self, StateError> {
        require_file_locking()?;
        let path = paths.runtime_lifecycle_lock();
        // A shared lock needs only a readable file, so admission works where the home directory
        // is read-only, as inside a coding agent's sandbox.
        let existing = if exclusive {
            None
        } else {
            fs::open_read_file(&path)?
        };
        let file = match existing {
            Some(file) => file,
            None => open_lock_file(&path)?,
        };
        fs::secure_sensitive_file(&path)?;
        lock_lifecycle_admission(&file, &path, exclusive)?;
        Ok(Self { _file: file })
    }
}

#[cfg(unix)]
fn lock_lifecycle_admission<FileHandle: AsFd>(
    file: &FileHandle,
    path: &Utf8Path,
    exclusive: bool,
) -> Result<(), StateError> {
    let operation = if exclusive {
        FlockOperation::NonBlockingLockExclusive
    } else {
        FlockOperation::NonBlockingLockShared
    };
    match rustix::fs::flock(file, operation) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(StateError::CoordinationLockHeld {
                path: path.to_path_buf(),
            })
        }
        Err(error) => Err(StateError::filesystem(
            path.to_path_buf(),
            io::Error::from(error),
        )),
    }
}

#[cfg(not(unix))]
fn lock_lifecycle_admission<FileHandle>(
    _file: &FileHandle,
    _path: &Utf8Path,
    _exclusive: bool,
) -> Result<(), StateError> {
    require_file_locking()
}

impl UpdateLock {
    pub fn acquire(paths: &PvPaths) -> Result<Self, StateError> {
        require_file_locking()?;
        fs::ensure_user_dir(paths.run())?;
        let path = paths.update_lock();
        let file = open_lock_file(&path)?;
        fs::secure_sensitive_file(&path)?;

        lock_exclusively(&file, &path)?;

        Ok(Self { _file: file })
    }

    pub fn require_no_update_in_progress(paths: &PvPaths) -> Result<(), StateError> {
        let path = paths.update_lock();
        require_lock_not_held(&path)
    }
}

impl JobsLock {
    pub fn acquire(paths: &PvPaths) -> Result<Self, StateError> {
        require_file_locking()?;
        fs::ensure_user_dir(paths.run())?;
        let path = paths.jobs_lock();
        let file = open_lock_file(&path)?;
        fs::secure_sensitive_file(&path)?;

        lock_exclusively(&file, &path)?;

        Ok(Self { _file: file })
    }
}

impl HelperLifecycleLock {
    pub fn acquire(paths: &PvPaths) -> Result<Self, StateError> {
        require_file_locking()?;
        let path = paths.helper_lifecycle_lock();
        let file = open_lock_file(&path)?;
        fs::secure_sensitive_file(&path)?;

        lock_helper_lifecycle_exclusively(&file, &path)?;

        Ok(Self { _file: file })
    }
}

#[cfg(unix)]
fn require_lock_not_held(path: &Utf8Path) -> Result<(), StateError> {
    let file = match open_existing_lock_file(path) {
        Ok(file) => file,
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    inspect_existing_lock(&file, path)
}

#[cfg(not(unix))]
fn require_lock_not_held(path: &Utf8Path) -> Result<(), StateError> {
    if !fs::path_entry_exists(path)? {
        return Ok(());
    }

    require_file_locking()
}

#[cfg(unix)]
fn lock_exclusively<FileHandle: AsFd>(
    file: &FileHandle,
    path: &Utf8Path,
) -> Result<(), StateError> {
    match rustix::fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(StateError::CoordinationLockHeld {
                path: path.to_path_buf(),
            })
        }
        Err(error) => Err(StateError::filesystem(
            path.to_path_buf(),
            io::Error::from(error),
        )),
    }
}

#[cfg(unix)]
fn lock_helper_lifecycle_exclusively<FileHandle: AsFd>(
    file: &FileHandle,
    path: &Utf8Path,
) -> Result<(), StateError> {
    match rustix::fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(StateError::HelperLifecycleLockHeld {
                path: path.to_path_buf(),
            })
        }
        Err(error) => Err(StateError::filesystem(
            path.to_path_buf(),
            io::Error::from(error),
        )),
    }
}

#[cfg(not(unix))]
fn lock_exclusively<FileHandle>(_file: &FileHandle, _path: &Utf8Path) -> Result<(), StateError> {
    require_file_locking()
}

#[cfg(not(unix))]
fn lock_helper_lifecycle_exclusively<FileHandle>(
    _file: &FileHandle,
    _path: &Utf8Path,
) -> Result<(), StateError> {
    require_file_locking()
}

#[cfg(unix)]
fn inspect_existing_lock<FileHandle: AsFd>(
    file: &FileHandle,
    path: &Utf8Path,
) -> Result<(), StateError> {
    match rustix::fs::flock(file, FlockOperation::NonBlockingLockShared) {
        Ok(()) => {
            rustix::fs::flock(file, FlockOperation::Unlock).map_err(|error| {
                StateError::filesystem(path.to_path_buf(), io::Error::from(error))
            })?;

            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(StateError::CoordinationLockHeld {
                path: path.to_path_buf(),
            })
        }
        Err(error) => Err(StateError::filesystem(
            path.to_path_buf(),
            io::Error::from(error),
        )),
    }
}

#[cfg(unix)]
const fn require_file_locking() -> Result<(), StateError> {
    Ok(())
}

#[cfg(not(unix))]
fn require_file_locking() -> Result<(), StateError> {
    Err(crate::error::unsupported_current_target(
        crate::StateCapability::FileLocking,
    ))
}

#[expect(
    clippy::disallowed_types,
    reason = "coordination lock helper owns direct file handles for OS locking"
)]
fn open_lock_file(path: &Utf8Path) -> Result<std::fs::File, StateError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|source| StateError::filesystem(path.to_path_buf(), source))
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_types,
    reason = "coordination lock helper owns direct file handles for OS lock inspection"
)]
fn open_existing_lock_file(path: &Utf8Path) -> Result<std::fs::File, StateError> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .truncate(false)
        .open(path)
        .map_err(|source| StateError::filesystem(path.to_path_buf(), source))
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use camino::Utf8Path;
    #[cfg(windows)]
    use camino_tempfile::tempdir;

    #[cfg(windows)]
    use super::UpdateLock;
    #[cfg(windows)]
    use crate::fs::path_entry_exists;
    #[cfg(windows)]
    use crate::{PvPaths, StateCapability, StateError};

    #[cfg(windows)]
    #[test]
    fn unsupported_acquire_does_not_create_run_directory_or_lock_file() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));

        assert!(!path_entry_exists(paths.run())?);
        assert!(!path_entry_exists(&paths.update_lock())?);
        let result = UpdateLock::acquire(&paths);

        assert!(matches!(
            result,
            Err(StateError::UnsupportedPlatform {
                capability: StateCapability::FileLocking,
                target: "windows",
            })
        ));
        assert!(!path_entry_exists(paths.run())?);
        assert!(!path_entry_exists(&paths.update_lock())?);

        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn missing_lock_path_does_not_require_locking_support() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));

        assert!(!path_entry_exists(&paths.update_lock())?);
        assert!(UpdateLock::require_no_update_in_progress(&paths).is_ok());
        assert!(!path_entry_exists(paths.run())?);
        assert!(!path_entry_exists(&paths.update_lock())?);

        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn existing_lock_path_requires_file_locking_support() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let lock_path = paths.update_lock();
        create_lock_fixture(&lock_path)?;

        assert!(path_entry_exists(&lock_path)?);
        let result = UpdateLock::require_no_update_in_progress(&paths);

        assert!(matches!(
            result,
            Err(StateError::UnsupportedPlatform {
                capability: StateCapability::FileLocking,
                target: "windows",
            })
        ));
        assert!(path_entry_exists(&lock_path)?);

        Ok(())
    }

    #[cfg(windows)]
    #[expect(
        clippy::disallowed_methods,
        reason = "Windows coordination lock test creates an isolated existing-lock fixture"
    )]
    fn create_lock_fixture(path: &Utf8Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, [])?;

        Ok(())
    }
}
