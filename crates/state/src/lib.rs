pub mod app_release;
mod backup;
mod cleanup;
mod database;
mod error;
pub mod fs;
mod hook_approvals;
pub mod identity;
mod migrations;
mod paths;
mod update_lock;

use time::format_description::BorrowedFormatItem;
use time::macros::format_description;
use time::{OffsetDateTime, PlainDateTime};

pub use app_release::version_components;
pub use cleanup::{CleanupDelay, CleanupReason, PendingCleanupRecord, UNLINKED_CLEANUP_DELAY};
pub use database::{
    DNS_PREFERRED_PORT, Database, DatabaseInspection, DiscoveredWorktree, EnvContextValues,
    JobDiagnosticSubject, JobRecord, JobStatus, LinkDiscoveredProjectInput, LinkProjectInput,
    LinkProjectResult, LinkProjectStatus, ManagedResourceDesiredState,
    ManagedResourceTrackInstallInput, ManagedResourceTrackRecord, PortAssignment, PortOwner,
    PortRequest, ProjectConfigWatch, ProjectEnvAllocationContext, ProjectEnvIssue,
    ProjectEnvObservedStateRecord, ProjectEnvObservedStatus, ProjectEnvResourceContext,
    ProjectEnvStateContext, ProjectEnvWarning, ProjectMode, ProjectPhpRuntimeInput,
    ProjectPhpRuntimeRecord, ProjectReconciliationStateInput, ProjectRecord, RUNTIME_PORTS,
    ReleaseChannel, ResourceAllocationRecord, ResourceAllocationStatus, ResourceTrack,
    RestoredData, RuntimeObservedStateRecord, RuntimeObservedStatus, RuntimeSubject,
    UnlinkedProject, UnresolvedJobFailure, WorktreeDiscoveryIssue, WorktreeDiscoveryIssueKind,
    WorktreeDiscoveryObservation, WorktreeDiscoveryStatus, installed_release, php_runtime_input,
    php_runtime_key, validate_worktree_id,
};
pub use error::{Result, StateError};
pub use hook_approvals::{hook_approval_folder, linked_worktree};
pub use paths::PvPaths;
pub use update_lock::{
    HelperLifecycleLock, JobsLock, MonitorReservation, RuntimeLifecycleLock, UpdateLock,
    lock_is_held, lock_through_exec,
};

const TIMESTAMP_FORMAT: &[BorrowedFormatItem<'_>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");

/// UTC to the second, shared by database rows, runtime metadata and daemon logs.
pub fn timestamp() -> std::result::Result<String, time::error::Format> {
    format_timestamp(OffsetDateTime::now_utc())
}

/// Formats a UTC moment like [`timestamp`].
pub fn format_timestamp(at: OffsetDateTime) -> std::result::Result<String, time::error::Format> {
    at.format(TIMESTAMP_FORMAT)
}

fn parse_timestamp(value: &str) -> std::result::Result<OffsetDateTime, time::error::Parse> {
    Ok(PlainDateTime::parse(value, TIMESTAMP_FORMAT)?.assume_utc())
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod testing {
    use camino::Utf8Path;
    use camino_tempfile::{Utf8TempDir, tempdir};
    pub use pv_fs::copy_file;
    use rusqlite::{Params, Transaction};

    pub use crate::migrations::{DEFAULT_MIGRATIONS, Migration};
    use crate::{
        Database, EnvContextValues, LinkDiscoveredProjectInput, LinkProjectInput,
        ProjectEnvObservedStatus, ProjectMode, ProjectReconciliationStateInput, ProjectRecord,
        PvPaths, Result,
    };

    /// Keep the temporary directory alive while using the isolated PV home inside it.
    pub fn test_home() -> std::io::Result<(Utf8TempDir, PvPaths)> {
        let directory = tempdir()?;
        let paths = PvPaths::for_home(directory.path().join("home"));
        Ok((directory, paths))
    }

    pub fn initialized_home() -> std::io::Result<(Utf8TempDir, PvPaths)> {
        let (directory, paths) = test_home()?;
        crate::fs::ensure_layout(&paths).map_err(std::io::Error::other)?;
        Ok((directory, paths))
    }

    pub fn test_database() -> std::io::Result<(Utf8TempDir, PvPaths, Database)> {
        let (directory, paths) = test_home()?;
        let database = Database::open(&paths).map_err(std::io::Error::other)?;
        Ok((directory, paths, database))
    }

    pub fn env_context(entries: &[(&str, &str)]) -> EnvContextValues {
        entries
            .iter()
            .map(|&(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    /// A checkout with no symlinks and the default Project config path.
    pub fn project_input(
        path: &Utf8Path,
        hostname: &str,
        php_track: Option<&str>,
    ) -> LinkProjectInput {
        LinkProjectInput {
            serve_as: Some(hostname.to_owned()),
            ..resource_only_input(path, php_track)
        }
    }

    pub fn resource_only_input(path: &Utf8Path, php_track: Option<&str>) -> LinkProjectInput {
        LinkProjectInput {
            path: path.to_owned(),
            original_path: path.to_owned(),
            serve_as: None,
            config_path: path.join("pv.yml"),
            desired_php_track: php_track.map(str::to_owned),
        }
    }

    /// A discovered Project at the checkout root, with the default config path.
    pub fn worktree_input(
        source: &ProjectRecord,
        worktree_id: &str,
        path: &Utf8Path,
        mode: ProjectMode,
    ) -> LinkDiscoveredProjectInput {
        LinkDiscoveredProjectInput {
            source_project_id: source.id.clone(),
            worktree_id: worktree_id.to_owned(),
            worktree_name: path
                .file_name()
                .expect("a worktree fixture has a checkout name")
                .to_owned(),
            path: path.to_owned(),
            config_path: path.join("pv.yml"),
            mode,
        }
    }

    /// A relink keeps both paths, including the path the user originally linked.
    pub fn relink_input(
        project: &ProjectRecord,
        serve_as: Option<&str>,
        php_track: Option<&str>,
    ) -> LinkProjectInput {
        LinkProjectInput {
            path: project.path.clone(),
            original_path: project.original_path.clone(),
            serve_as: serve_as.map(str::to_owned),
            config_path: project.config_path.clone(),
            desired_php_track: php_track.map(str::to_owned),
        }
    }

    pub fn rendered_project(
        project: &ProjectRecord,
        mode: ProjectMode,
    ) -> ProjectReconciliationStateInput {
        ProjectReconciliationStateInput {
            project_id: project.id.clone(),
            config_path: project.config_path.clone(),
            mode,
            proxy_port: None,
            setup_hook_log: None,
            php_runtime: None,
            env_status: ProjectEnvObservedStatus::Rendered,
            env_message: None,
            env_warnings: Vec::new(),
        }
    }

    pub fn open_with_migrations(paths: &PvPaths, migrations: &[Migration]) -> Result<Database> {
        Database::open_with_migrations(paths, migrations)
    }

    pub fn query_i64(database: &Database, sql: &str) -> Result<i64> {
        database.query_i64(sql)
    }

    pub fn execute_batch(database: &mut Database, sql: &str) -> Result<()> {
        database.transaction(|transaction| transaction.execute_batch(sql))
    }

    pub fn execute(database: &mut Database, sql: &str, params: impl Params) -> Result<usize> {
        database.transaction(|transaction| transaction.execute(sql, params))
    }

    pub fn transaction<T>(
        database: &mut Database,
        operation: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T> {
        database.transaction(operation)
    }
}
