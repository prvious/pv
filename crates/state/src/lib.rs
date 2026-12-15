pub mod app_release;
mod backup;
mod database;
mod error;
pub mod fs;
pub mod identity;
mod migrations;
mod paths;
mod update_lock;

pub use app_release::version_components;
pub use database::{
    DNS_PREFERRED_PORT, Database, DatabaseInspection, DiscoveredWorktree, EnvContextValues,
    JobDiagnosticSubject, JobRecord, JobStatus, LinkDiscoveredProjectInput, LinkProjectInput,
    LinkProjectResult, LinkProjectStatus, ManagedResourceDesiredState,
    ManagedResourceTrackInstallInput, ManagedResourceTrackRecord, PendingCleanupRecord,
    PortAssignment, PortOwner, PortRequest, ProjectConfigWatch, ProjectEnvAllocationContext,
    ProjectEnvObservedStateRecord, ProjectEnvObservedStatus, ProjectEnvObservedWarningInput,
    ProjectEnvObservedWarningRecord, ProjectEnvResourceContext, ProjectEnvStateContext,
    ProjectMode, ProjectPhpRuntimeInput, ProjectPhpRuntimeRecord, ProjectReconciliationStateInput,
    ProjectRecord, RUNTIME_PORTS, ResourceAllocationInput, ResourceAllocationRecord,
    ResourceAllocationStatus, ResourceTrack, RuntimeObservedStateRecord, RuntimeObservedStatus,
    RuntimeSubject, UnresolvedJobFailure, WorktreeDiscoveryIssue, WorktreeDiscoveryIssueKind,
    WorktreeDiscoveryObservation, WorktreeDiscoveryStatus, installed_release, php_runtime_key,
    validate_worktree_id,
};
pub use error::StateError;
pub use paths::PvPaths;
pub use update_lock::{
    HelperLifecycleLock, JobsLock, MonitorReservation, RuntimeLifecycleLock, UpdateLock,
};

/// UTC to the second, shared by database rows, runtime metadata and daemon logs.
pub fn timestamp() -> Result<String, time::error::Format> {
    time::OffsetDateTime::now_utc().format(time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second]Z"
    ))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod testing {
    use camino::Utf8Path;
    use camino_tempfile::{Utf8TempDir, tempdir};
    use rusqlite::Transaction;

    pub use crate::migrations::{DEFAULT_MIGRATIONS, Migration};
    use crate::{
        Database, EnvContextValues, LinkDiscoveredProjectInput, LinkProjectInput,
        ProjectEnvObservedStatus, ProjectMode, ProjectPhpRuntimeInput,
        ProjectReconciliationStateInput, ProjectRecord, PvPaths, StateError,
    };

    /// Keep the temporary directory alive while using the isolated PV home inside it.
    pub fn test_home() -> std::io::Result<(Utf8TempDir, PvPaths)> {
        let directory = tempdir()?;
        let paths = PvPaths::for_home(directory.path().join("home"));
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
            path: path.to_owned(),
            original_path: path.to_owned(),
            primary_hostname: hostname.to_owned(),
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
        hostname: &str,
        php_track: Option<&str>,
    ) -> LinkProjectInput {
        LinkProjectInput {
            path: project.path.clone(),
            original_path: project.original_path.clone(),
            primary_hostname: hostname.to_owned(),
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

    /// An applied runtime where every requested extension loaded successfully.
    pub fn php_runtime_input(track: &str, extensions: &[&str]) -> ProjectPhpRuntimeInput {
        let loaded_extensions: Vec<_> = extensions.iter().map(|name| (*name).to_owned()).collect();
        ProjectPhpRuntimeInput {
            track: track.to_owned(),
            requested_extensions: loaded_extensions.clone(),
            loaded_extensions,
            ignored_extensions: Vec::new(),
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

    pub fn transaction<T>(
        database: &mut Database,
        operation: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, StateError> {
        database.transaction(operation)
    }
}
