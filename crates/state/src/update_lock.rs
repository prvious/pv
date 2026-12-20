#[cfg(windows)]
#[expect(
    clippy::disallowed_types,
    reason = "state owns the coordination lock handle"
)]
type LockFile = std::fs::File;
#[cfg(windows)]
use std::fs::TryLockError;
use std::io;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(unix)]
type LockFile = OwnedFd;

#[cfg(windows)]
#[derive(PartialEq)]
enum FlockOperation {
    NonBlockingLockExclusive,
    NonBlockingLockShared,
}
#[cfg(windows)]
use FlockOperation::{NonBlockingLockExclusive, NonBlockingLockShared};

use camino::{Utf8Path, Utf8PathBuf};
#[cfg(unix)]
use rustix::fs::{
    FlockOperation,
    FlockOperation::{NonBlockingLockExclusive, NonBlockingLockShared},
    flock,
};

use crate::{PvPaths, Result, StateError, fs};

#[derive(Debug)]
pub struct UpdateLock {
    _file: LockFile,
}

#[derive(Debug)]
#[must_use = "dropping the guard releases the daemon jobs lock"]
pub struct JobsLock {
    _file: LockFile,
}

#[derive(Debug)]
pub struct HelperLifecycleLock {
    _file: LockFile,
}

/// Excludes state deletion from foreground mutations and daemon bootstrap.
#[derive(Debug)]
#[must_use = "dropping the guard releases lifecycle admission"]
pub struct RuntimeLifecycleLock {
    _file: LockFile,
}

/// Reserves one runtime subject for one monitor. A controller acquires it before starting the
/// monitor and passes the same locked file to the monitor as stdin, so the reservation stays held,
/// with no gap, until the monitor process dies.
#[derive(Debug)]
#[must_use = "dropping the reservation lets another monitor start for this subject"]
pub struct MonitorReservation {
    file: LockFile,
    path: Utf8PathBuf,
}

impl MonitorReservation {
    pub fn acquire(paths: &PvPaths, subject: &str) -> Result<Self> {
        fs::ensure_user_dir(paths.run())?;
        fs::ensure_user_dir(&paths.monitors())?;
        let path = paths.monitor_lock(subject);
        #[cfg(unix)]
        let file = acquire_exclusive(&path)?;
        #[cfg(windows)]
        let file = reserve(&path, true)?;

        Ok(Self { file, path })
    }

    /// End a controller-only check. A concurrent spawn can hold a copy of the file until exec,
    /// so closing it alone can leave the next check seeing our own lock. Never unlock a
    /// reservation passed to a monitor, which needs the lock until it exits.
    pub fn finish_check(self) -> Result<()> {
        #[cfg(unix)]
        {
            unlock(&self.file, &self.path)
        }
        #[cfg(windows)]
        {
            // A sharing reservation ends with the last Windows handle.
            drop(self);
            Ok(())
        }
    }

    /// Checks existing reservations without waiting. An unlocked file is harmless.
    pub fn require_none_held(paths: &PvPaths) -> Result<()> {
        for path in fs::read_dir_paths(&paths.monitors())? {
            if path.extension() == Some("lock") && fs::path_is_file(&path)? {
                #[cfg(unix)]
                require_lock_not_held(&path)?;
                #[cfg(windows)]
                reserve(&path, false)?;
            }
        }
        Ok(())
    }

    /// Another descriptor for the same locked file, for a child process's stdin. The lock stays
    /// held while any descriptor for the file is open.
    pub fn child_stdio(&self) -> Result<std::process::Stdio> {
        let file = self
            .file
            .try_clone()
            .map_err(|source| StateError::filesystem(self.path.clone(), source))?;

        Ok(file.into())
    }

    #[cfg(windows)]
    pub fn adopt(paths: &PvPaths, subject: &str, file: LockFile) -> Result<Self> {
        let path = paths.monitor_lock(subject);
        let identity = pv_fs::windows::identity(&file)
            .map_err(|source| StateError::filesystem(&path, source))?;
        if fs::file_identity(&path)? != Some(identity) || !pv_fs::windows::inspect(&path)?.private {
            return Err(StateError::filesystem(
                path,
                io::Error::other("invalid inherited monitor reservation"),
            ));
        }
        // A writer cannot coexist with the reservation. FlushFileBuffers requires
        // write access, so an unrelated reader cannot borrow another handle's exclusion.
        file.sync_all()
            .map_err(|source| StateError::filesystem(&path, source))?;
        match reserve(&path, false) {
            Err(StateError::CoordinationLockHeld { .. }) => Ok(Self { file, path }),
            Err(error) => Err(error),
            Ok(_) => Err(StateError::filesystem(
                path,
                io::Error::other("monitor reservation is not held"),
            )),
        }
    }

    #[cfg(unix)]
    /// Adopts a reservation inherited as `descriptor`. It must be `subject`'s lock file, and it
    /// must hold the lock: locking again succeeds on the open file that already holds it.
    pub fn adopt(paths: &PvPaths, subject: &str, descriptor: OwnedFd) -> Result<Self> {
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
        lock(&descriptor, &path, NonBlockingLockExclusive)?;

        Ok(Self {
            file: descriptor,
            path,
        })
    }
}

impl RuntimeLifecycleLock {
    pub fn acquire_shared(paths: &PvPaths) -> Result<Self> {
        Self::acquire(paths, NonBlockingLockShared)
    }

    pub fn acquire_exclusive(paths: &PvPaths) -> Result<Self> {
        Self::acquire(paths, NonBlockingLockExclusive)
    }

    fn acquire(paths: &PvPaths, operation: FlockOperation) -> Result<Self> {
        let path = paths.runtime_lifecycle_lock();
        // A shared lock needs only a readable file, so admission works where the home directory
        // is read-only, as inside a coding agent's sandbox.
        let file = if operation == NonBlockingLockShared
            && let Some(file) = fs::open_read_file(&path)?
        {
            #[cfg(unix)]
            {
                file.into()
            }
            #[cfg(windows)]
            {
                file
            }
        } else {
            open_lock_file(&path, true)?
        };
        fs::secure_sensitive_file(&path)?;
        lock(&file, &path, operation)?;
        Ok(Self { _file: file })
    }
}

impl UpdateLock {
    pub fn acquire(paths: &PvPaths) -> Result<Self> {
        fs::ensure_user_dir(paths.run())?;
        Ok(Self {
            _file: acquire_exclusive(&paths.update_lock())?,
        })
    }

    pub fn require_no_update_in_progress(paths: &PvPaths) -> Result<()> {
        require_lock_not_held(&paths.update_lock())
    }
}

impl JobsLock {
    pub fn acquire(paths: &PvPaths) -> Result<Self> {
        fs::ensure_user_dir(paths.run())?;
        Ok(Self {
            _file: acquire_exclusive(&paths.jobs_lock())?,
        })
    }
}

impl HelperLifecycleLock {
    pub fn acquire(paths: &PvPaths) -> Result<Self> {
        let file =
            acquire_exclusive(&paths.helper_lifecycle_lock()).map_err(|error| match error {
                StateError::CoordinationLockHeld { path } => {
                    StateError::HelperLifecycleLockHeld { path }
                }
                error => error,
            })?;
        Ok(Self { _file: file })
    }
}

fn acquire_exclusive(path: &Utf8Path) -> Result<LockFile> {
    let file = open_lock_file(path, true)?;
    fs::secure_sensitive_file(path)?;
    lock(&file, path, NonBlockingLockExclusive)?;
    Ok(file)
}

fn require_lock_not_held(path: &Utf8Path) -> Result<()> {
    let file = match open_lock_file(path, false) {
        Ok(file) => file,
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    lock(&file, path, NonBlockingLockShared)?;
    #[cfg(unix)]
    unlock(&file, path)?;
    Ok(())
}

#[cfg(unix)]
fn unlock(file: &OwnedFd, path: &Utf8Path) -> Result<()> {
    flock(file, rustix::fs::FlockOperation::Unlock)
        .map_err(|error| StateError::filesystem(path.to_owned(), error.into()))
}

// Unlike byte-range locks, share modes stay in effect across DuplicateHandle and
// process exit until the last copy of the open file is closed.
#[cfg(windows)]
#[expect(
    clippy::disallowed_types,
    reason = "monitor reservation uses Windows sharing modes"
)]
fn reserve(path: &Utf8Path, create: bool) -> Result<LockFile> {
    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|source| {
            if source.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
                StateError::CoordinationLockHeld {
                    path: path.to_owned(),
                }
            } else {
                StateError::filesystem(path, source)
            }
        })?;
    fs::secure_sensitive_file(path)?;
    Ok(file)
}

#[cfg(windows)]
fn lock(file: &LockFile, path: &Utf8Path, operation: FlockOperation) -> Result<()> {
    match operation {
        NonBlockingLockShared => file.try_lock_shared(),
        NonBlockingLockExclusive => file.try_lock(),
    }
    .map_err(|error| match error {
        TryLockError::WouldBlock => StateError::CoordinationLockHeld {
            path: path.to_owned(),
        },
        TryLockError::Error(error) => StateError::filesystem(path, error),
    })
}

#[cfg(unix)]
fn lock(file: &OwnedFd, path: &Utf8Path, operation: FlockOperation) -> Result<()> {
    flock(file, operation).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            StateError::CoordinationLockHeld {
                path: path.to_owned(),
            }
        } else {
            StateError::filesystem(path.to_owned(), error.into())
        }
    })
}

#[expect(
    clippy::disallowed_types,
    reason = "coordination lock helper owns direct file handles for OS locking"
)]
fn open_lock_file(path: &Utf8Path, create: bool) -> Result<LockFile> {
    if create && let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Lifecycle locks live outside the protected PV directory and must be
    // private from creation, including on elevated accounts with a group owner.
    #[cfg(windows)]
    if create {
        match pv_fs::windows::create_private_file(path) {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(StateError::filesystem(path, error)),
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(cfg!(unix) && create)
        .truncate(false)
        .open(path)
        .map_err(|source| StateError::filesystem(path.to_owned(), source))?;
    #[cfg(unix)]
    let file = file.into();
    Ok(file)
}
