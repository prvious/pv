use std::io;
use std::os::fd::OwnedFd;

use camino::{Utf8Path, Utf8PathBuf};
use rustix::fs::{
    FlockOperation,
    FlockOperation::{NonBlockingLockExclusive, NonBlockingLockShared, Unlock},
    flock,
};

use crate::{PvPaths, Result, StateError, fs};

#[derive(Debug)]
pub struct UpdateLock {
    _file: OwnedFd,
}

#[derive(Debug)]
#[must_use = "dropping the guard releases the daemon jobs lock"]
pub struct JobsLock {
    _file: OwnedFd,
}

#[derive(Debug)]
pub struct HelperLifecycleLock {
    _file: OwnedFd,
}

/// Excludes state deletion from foreground mutations and daemon bootstrap.
#[derive(Debug)]
#[must_use = "dropping the guard releases lifecycle admission"]
pub struct RuntimeLifecycleLock {
    _file: OwnedFd,
}

/// Reserves one runtime subject for one monitor. A controller acquires it before starting the
/// monitor and passes the same locked file to the monitor as stdin, so the reservation stays held,
/// with no gap, until the monitor process dies.
#[derive(Debug)]
#[must_use = "dropping the reservation lets another monitor start for this subject"]
pub struct MonitorReservation {
    file: OwnedFd,
    path: Utf8PathBuf,
}

impl MonitorReservation {
    pub fn acquire(paths: &PvPaths, subject: &str) -> Result<Self> {
        fs::ensure_user_dir(paths.run())?;
        fs::ensure_user_dir(&paths.monitors())?;
        let path = paths.monitor_lock(subject);
        let file = acquire_exclusive(&path)?;

        Ok(Self { file, path })
    }

    /// End a controller-only check. A concurrent spawn can hold a copy of the file until exec,
    /// so closing it alone can leave the next check seeing our own lock. Never unlock a
    /// reservation passed to a monitor, which needs the lock until it exits.
    pub fn finish_check(self) -> Result<()> {
        unlock(&self.file, &self.path)
    }

    /// Checks existing reservations without waiting. An unlocked file is harmless.
    pub fn require_none_held(paths: &PvPaths) -> Result<()> {
        for path in fs::read_dir_paths(&paths.monitors())? {
            if path.extension() == Some("lock") && fs::path_is_file(&path)? {
                require_lock_not_held(&path)?;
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

/// Locks `path` for the program this process is about to exec. That program and every process it
/// starts inherit the open file, so the lock stays held until the last of them exits, however it
/// ends.
pub fn lock_through_exec(path: &Utf8Path) -> Result<OwnedFd> {
    let file = acquire_exclusive(path)?;
    rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty())
        .map_err(|error| StateError::filesystem(path.to_owned(), error.into()))?;
    Ok(file)
}

/// Whether any process still holds the lock at `path`. A missing file is locked by none.
pub fn lock_is_held(path: &Utf8Path) -> Result<bool> {
    match require_lock_not_held(path) {
        Ok(()) => Ok(false),
        Err(StateError::CoordinationLockHeld { .. }) => Ok(true),
        Err(error) => Err(error),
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
            file.into()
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

fn acquire_exclusive(path: &Utf8Path) -> Result<OwnedFd> {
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
    unlock(&file, path)
}

fn unlock(file: &OwnedFd, path: &Utf8Path) -> Result<()> {
    flock(file, Unlock).map_err(|error| StateError::filesystem(path.to_owned(), error.into()))
}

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
fn open_lock_file(path: &Utf8Path, create: bool) -> Result<OwnedFd> {
    if create && let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path)
        .map(Into::into)
        .map_err(|source| StateError::filesystem(path.to_owned(), source))
}
