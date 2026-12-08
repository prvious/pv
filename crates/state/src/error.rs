use std::fmt;

use camino::Utf8PathBuf;
use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StateCapability {
    OwnerOnlyFilesystem,
    FileLocking,
    SymbolicLinks,
}

impl StateCapability {
    const fn as_str(self) -> &'static str {
        match self {
            Self::OwnerOnlyFilesystem => "owner-only filesystem",
            Self::FileLocking => "file locking",
            Self::SymbolicLinks => "symbolic link",
        }
    }
}

impl fmt::Display for StateCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Error)]
pub enum StateError {
    #[error("home directory could not be determined")]
    MissingHome,

    #[error("home directory is not valid UTF-8: {path:?}")]
    NonUtf8Home { path: std::path::PathBuf },

    #[error("filesystem error at {path:?}: {source}")]
    Filesystem {
        path: Utf8PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{capability} is unsupported on {target}")]
    UnsupportedPlatform {
        capability: StateCapability,
        target: &'static str,
    },

    #[error("invalid PV app release version `{version}`")]
    InvalidAppReleaseVersion { version: String },

    #[error("PV app release `{version}` is missing at {path:?}")]
    AppReleaseMissing { version: String, path: Utf8PathBuf },

    #[error("active PV binary symlink at {path:?} targets invalid release `{target}`")]
    InvalidAppReleasePointer { path: Utf8PathBuf, target: String },

    #[error(
        "PV self-update/daemon mutation coordination is active; the OS lock is held on {path:?}"
    )]
    CoordinationLockHeld { path: Utf8PathBuf },

    #[error("PV privileged-helper lifecycle is active; the OS lock is held on {path:?}")]
    HelperLifecycleLockHeld { path: Utf8PathBuf },

    #[error("unsafe permissions for {path:?}: expected {expected:o}, found {actual:o}")]
    UnsafePermissions {
        path: Utf8PathBuf,
        expected: u32,
        actual: u32,
    },

    #[error("unexpected owner for {path:?}: expected uid {expected}, found uid {actual}")]
    UnexpectedOwner {
        path: Utf8PathBuf,
        expected: u32,
        actual: u32,
    },

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("migration {version} ({name}) failed: {source}")]
    MigrationFailed {
        version: i64,
        name: &'static str,
        #[source]
        source: rusqlite::Error,
    },

    #[error("migration {version} name mismatch: expected {expected}, found {actual}")]
    MigrationNameMismatch {
        version: i64,
        expected: &'static str,
        actual: String,
    },

    #[error("unknown daemon job status `{status}`")]
    UnknownJobStatus { status: String },

    #[error("unknown managed resource desired state `{desired_state}`")]
    UnknownManagedResourceDesiredState { desired_state: String },

    #[error("unknown resource allocation status `{status}`")]
    UnknownResourceAllocationStatus { status: String },

    #[error("unknown Project env observed status `{status}`")]
    UnknownProjectEnvObservedStatus { status: String },

    #[error("unknown Project serving mode value `{value}`")]
    UnknownProjectMode { value: i64 },

    #[error("unknown runtime observed status `{status}`")]
    UnknownRuntimeObservedStatus { status: String },

    #[error("invalid runtime subject {kind} `{value}`")]
    InvalidRuntimeSubject { kind: &'static str, value: String },

    #[error("Project `{target}` was not found")]
    ProjectNotFound { target: String },

    #[error("invalid Project {kind} {path:?}: {reason}")]
    InvalidProjectPath {
        kind: &'static str,
        path: Utf8PathBuf,
        reason: &'static str,
    },

    #[error("invalid Project hostname `{hostname}`: {reason}")]
    InvalidProjectHostname {
        hostname: String,
        reason: &'static str,
    },

    #[error("invalid Project PHP track `{track}`")]
    InvalidProjectTrack { track: String },

    #[error("Project hostname `{hostname}` is already owned by Project `{project_id}`")]
    ProjectHostnameCollision {
        hostname: String,
        project_id: String,
    },

    #[error("proxy port {port} is already configured for Project {hostname}")]
    ProjectProxyPortCollision { port: u16, hostname: String },

    #[error("proxy port {port} is reserved by PV for {owner}")]
    ProjectProxyPortReserved { port: u16, owner: String },

    #[error("Project `{project_id}` cannot apply a proxy port and a PHP runtime together")]
    ProjectProxyRuntimeConflict { project_id: String },

    #[error("could not allocate a unique Project ID after {attempts} attempts")]
    ProjectIdExhausted { attempts: usize },

    #[error("Project directory name `{name}` cannot produce a valid Project slug")]
    InvalidProjectSlug { name: String },

    #[error("Project `{project_id}` has no stored Project slug")]
    ProjectSlugMissing { project_id: String },

    #[error("worktree ID `{worktree_id}` must be 1 to 63 ASCII letters and digits")]
    InvalidWorktreeId { worktree_id: String },

    #[error("could not allocate a unique Project slug after {attempts} attempts")]
    ProjectSlugExhausted { attempts: usize },

    #[error("Project `{project_id}` is resource-only and has no served hostname")]
    ProjectNotServed { project_id: String },

    #[error("invalid managed resource {kind} `{value}`")]
    InvalidManagedResourceIdentity { kind: &'static str, value: String },

    #[error("reserved concrete track `{track}` must be resolved before state storage")]
    ReservedConcreteTrack { track: String },

    #[error(
        "PostgreSQL track `{track}` cannot preload unsupported library `{library}`; choose one of: pg_stat_statements, pg_cron, timescaledb, pg_duckdb"
    )]
    UnsupportedPostgresPreloadLibrary { track: String, library: String },

    #[error("invalid resource allocation {kind} `{value}`")]
    InvalidResourceAllocationIdentity { kind: &'static str, value: String },

    #[error(
        "Resource allocation generated name `{generated}` for resource `{resource}` track `{track}` is already in use"
    )]
    ResourceAllocationGeneratedNameCollision {
        resource: String,
        track: String,
        generated: String,
    },

    #[error("invalid env JSON for {context}: {reason}")]
    InvalidEnvJson { context: String, reason: String },

    #[error("invalid worktree discovery observation for Project {project_id}")]
    InvalidWorktreeDiscovery { project_id: String },

    #[error("invalid env context for {context}: {reason}")]
    InvalidEnvContext { context: String, reason: String },

    #[error(
        "Resource allocation `{allocation}` for Project `{project_id}` resource `{resource}` was not found"
    )]
    ResourceAllocationNotFound {
        project_id: String,
        resource: String,
        allocation: String,
    },

    #[error(
        "Resource allocation `{allocation}` for Project `{project_id}` resource `{resource}` track `{track}` is not in desired state"
    )]
    ResourceAllocationNotDesired {
        project_id: String,
        resource: String,
        track: String,
        allocation: String,
    },

    #[error("invalid Project env observed warning {kind} `{value}`")]
    InvalidProjectEnvObservedWarning { kind: &'static str, value: String },

    #[error("daemon job `{id}` was not found")]
    JobNotFound { id: String },

    #[error("invalid port owner `{owner}`: {reason}")]
    InvalidPortOwner { owner: String, reason: &'static str },

    #[error("unknown port owner kind `{owner_kind}`")]
    UnknownPortOwnerKind { owner_kind: String },

    #[error(
        "no available port for {name}; tried preferred {preferred_port} and up to {attempts} candidates in {fallback_start}-{fallback_end}"
    )]
    NoAvailablePort {
        name: String,
        preferred_port: u16,
        fallback_start: u16,
        fallback_end: u16,
        attempts: usize,
    },

    #[error("time formatting failed: {0}")]
    TimeFormat(#[from] time::error::Format),

    #[error("could not allocate a unique migration backup name under {path:?}")]
    BackupNameExhausted { path: Utf8PathBuf },
}

impl StateError {
    pub(crate) fn filesystem(path: impl Into<Utf8PathBuf>, source: std::io::Error) -> Self {
        Self::Filesystem {
            path: path.into(),
            source,
        }
    }

    /// Whether the operation failed because this process may not write PV's state, as inside a
    /// coding agent's sandbox.
    pub fn is_write_denied(&self) -> bool {
        match self {
            Self::Filesystem { source, .. } => matches!(
                source.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ),
            Self::Sqlite(rusqlite::Error::SqliteFailure(failure, _))
            | Self::MigrationFailed {
                source: rusqlite::Error::SqliteFailure(failure, _),
                ..
            } => matches!(
                failure.code,
                rusqlite::ErrorCode::ReadOnly
                    | rusqlite::ErrorCode::CannotOpen
                    | rusqlite::ErrorCode::PermissionDenied
            ),
            _ => false,
        }
    }
}

#[cfg(not(unix))]
pub(crate) const fn unsupported_current_target(capability: StateCapability) -> StateError {
    StateError::UnsupportedPlatform {
        capability,
        target: std::env::consts::OS,
    }
}
