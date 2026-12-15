mod app_release;
mod backup;
mod database;
mod error;
pub mod fs;
mod migrations;
mod paths;
mod update_lock;

pub use app_release::{AppReleaseInstall, AppReleaseLayout};
pub use database::{
    DNS_PREFERRED_PORT, Database, DatabaseInspection, DiscoveredProjectRecord, EnvContextValues,
    JobDiagnosticSubject, JobRecord, JobStatus, LinkDiscoveredProjectInput, LinkProjectInput,
    LinkProjectResult, LinkProjectStatus, ManagedResourceDesiredState,
    ManagedResourceTrackDesiredInput, ManagedResourceTrackInstallInput, ManagedResourceTrackRecord,
    ManagedResourceTrackRemovalInput, PendingCleanupRecord, PortAssignment, PortOwner, PortRequest,
    ProjectConfigWatch, ProjectEnvAllocationContext, ProjectEnvObservedStateRecord,
    ProjectEnvObservedStatus, ProjectEnvObservedWarningInput, ProjectEnvObservedWarningRecord,
    ProjectEnvResourceContext, ProjectEnvStateContext, ProjectManagedResourceInput,
    ProjectManagedResourceRecord, ProjectMode, ProjectPhpRuntimeInput, ProjectPhpRuntimeRecord,
    ProjectReconciliationStateInput, ProjectRecord, RUNTIME_PORT_FALLBACK_END,
    RUNTIME_PORT_FALLBACK_START, ResourceAllocationInput, ResourceAllocationRecord,
    ResourceAllocationStatus, RetiredResourceAllocationRecord, RuntimeObservedStateRecord,
    RuntimeObservedStatus, RuntimeSubject, UnresolvedJobFailure, WorktreeDiscoveryIssue,
    WorktreeDiscoveryIssueKind, WorktreeDiscoveryIssueRecord, WorktreeDiscoveryObservation,
    WorktreeDiscoveryStatus, WorktreeOptOutRecord, php_runtime_key, validate_worktree_id,
};
pub use error::StateError;
pub use paths::{PathSummaryEntry, PvPaths};
pub use update_lock::{
    HelperLifecycleLock, JobsLock, MonitorReservation, RuntimeLifecycleLock, UpdateLock,
};

#[doc(hidden)]
pub mod testing {
    #[cfg(any(test, feature = "test-support"))]
    use std::sync::mpsc::{Receiver, channel};

    use camino::Utf8Path;
    use rusqlite::Transaction;

    use crate::fs::read_to_string as read_file_to_string;
    pub use crate::migrations::Migration;
    use crate::{Database, LinkProjectInput, PvPaths, StateError};

    /// A checkout with no symlinks and the default Project config path.
    pub fn project_input(
        path: &Utf8Path,
        hostname: &str,
        php_track: Option<&str>,
    ) -> LinkProjectInput {
        LinkProjectInput {
            path: path.to_owned(),
            original_path: path.to_owned(),
            primary_hostname: hostname.to_owned(),
            config_path: path.join("pv.yml"),
            desired_php_track: php_track.map(str::to_owned),
        }
    }

    pub fn open_with_migrations(
        paths: &PvPaths,
        migrations: &[Migration],
    ) -> Result<Database, StateError> {
        Database::open_with_migrations(paths, migrations)
    }

    pub fn query_i64(database: &Database, sql: &str) -> Result<i64, StateError> {
        database.query_i64(sql)
    }

    pub fn read_to_string(path: &Utf8Path) -> Result<String, StateError> {
        read_file_to_string(path)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_database_auxiliary_file_before_hardening(
        path: camino::Utf8PathBuf,
    ) -> Receiver<()> {
        let (sender, receiver) = channel();
        crate::fs::remove_database_auxiliary_file_before_hardening(path, sender);

        receiver
    }

    pub fn transaction<T>(
        database: &mut Database,
        operation: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, StateError> {
        database.transaction(operation)
    }
}
