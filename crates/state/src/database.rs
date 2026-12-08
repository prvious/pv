use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_int;
use std::time::Duration;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};

use rusqlite::{
    Connection, MAIN_DB, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, ffi,
    params,
};
use serde::{Deserialize, Serialize};

use crate::{PvPaths, StateError, fs, migrations};

const BUSY_TIMEOUT: Duration = Duration::from_millis(250);
const RECENT_JOB_LIMIT: i64 = 100;
pub const DNS_PREFERRED_PORT: u16 = 15353;
pub const RUNTIME_PORT_FALLBACK_START: u16 = 15000;
pub const RUNTIME_PORT_FALLBACK_END: u16 = 18999;
const PROJECT_ID_LENGTH: usize = 10;
const PROJECT_ID_ATTEMPTS: usize = 16;
const PROJECT_ID_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
const PROJECT_SLUG_ATTEMPTS: usize = 10_000;
const MAX_DNS_LABEL_LENGTH: usize = 63;
const MAX_HOSTNAME_LENGTH: usize = 253;
const RESERVED_HOSTNAME: &str = "pv.test";
const RESERVED_TRACK_NAME: &str = "latest";
const PROJECT_ENV_OBSERVED_SUBJECT_KIND: &str = "project_env";
const WORKTREE_DISCOVERY_SUBJECT_KIND: &str = "project_worktree_discovery";
const RUNTIME_OBSERVED_SUBJECT_KIND: &str = "runtime";
const PHP_RUNTIME_WORKER_OBSERVED_SUBJECT_KIND: &str = "php_runtime_worker";

pub type EnvContextValues = BTreeMap<String, String>;

#[derive(Debug)]
pub struct Database {
    connection: Connection,
}

impl Drop for Database {
    /// Empties the WAL when a read-write connection closes, whichever connection closes last.
    /// SQLite checkpoints only on the last close, and a read-only connection can't. The next
    /// opener would rebuild the WAL index with nothing marked as copied back, so writes would
    /// keep appending to the WAL. While another connection is inside a read transaction, the
    /// checkpoint gives up at once instead of waiting, and a later close empties the WAL.
    fn drop(&mut self) {
        if matches!(self.connection.is_readonly(MAIN_DB), Ok(false))
            && self.connection.busy_timeout(Duration::ZERO).is_ok()
        {
            let _result =
                self.connection
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_row| Ok(()));
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DatabaseInspection {
    pub busy_timeout_ms: i64,
    pub foreign_keys_enabled: bool,
    pub journal_mode: String,
    pub migrations: Vec<String>,
    pub tables: Vec<String>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeDiscoveryStatus {
    Partial,
    Blocked,
}

impl WorktreeDiscoveryStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Partial => "partial",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeDiscoveryIssueKind {
    GitdirMissing,
    GitdirUnreadable,
    InvalidPvId,
    RepeatedPvId,
    EntryUnreadable,
    CheckoutUnreadable,
    RegistrationDirectoryUnreadable,
}

impl WorktreeDiscoveryIssueKind {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::GitdirMissing => "gitdir is missing",
            Self::GitdirUnreadable => "gitdir is unreadable or incomplete",
            Self::InvalidPvId => "pv-id is invalid or unreadable",
            Self::RepeatedPvId => "pv-id repeats another entry's",
            Self::EntryUnreadable => "entry directory could not be read",
            Self::CheckoutUnreadable => "worktree checkout could not be read",
            Self::RegistrationDirectoryUnreadable => "registration directory could not be read",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize, Serialize)]
pub struct WorktreeDiscoveryIssue {
    pub entry_dir: Utf8PathBuf,
    pub kind: WorktreeDiscoveryIssueKind,
    pub worktree_path: Option<Utf8PathBuf>,
    pub worktree_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct WorktreeDiscoveryIssueRecord {
    #[serde(flatten)]
    pub issue: WorktreeDiscoveryIssue,
    pub observed_at: String,
}

#[derive(Deserialize, Serialize)]
struct WorktreeDiscoveryMessage {
    checkout: Utf8PathBuf,
    issues: Vec<WorktreeDiscoveryIssueRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorktreeDiscoveryObservation {
    pub source_project_id: String,
    pub slug: String,
    pub hostname: Option<String>,
    pub checkout: Utf8PathBuf,
    pub status: WorktreeDiscoveryStatus,
    pub issues: Vec<WorktreeDiscoveryIssueRecord>,
    pub observed_at: String,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum JobStatus {
    Running,
    Succeeded,
    Failed,
}

impl JobStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }

    fn from_database(status: String) -> Result<Self, StateError> {
        match status.as_str() {
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            _ => Err(StateError::UnknownJobStatus { status }),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobRecord {
    pub id: String,
    pub kind: String,
    pub scope: String,
    pub status: JobStatus,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum JobDiagnosticSubject {
    SystemReconciliation,
    GatewayRuntime,
    Project { id: String },
    Resource { name: String, track: String },
    UpdateAssessment,
    Other { kind: String, scope: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnresolvedJobFailure {
    pub job: JobRecord,
    pub subject: JobDiagnosticSubject,
}

impl JobDiagnosticSubject {
    fn from_job_identity(kind: &str, scope: &str) -> Self {
        if kind == "update" && scope == "system" {
            return Self::UpdateAssessment;
        }
        if kind != "reconcile" {
            return Self::Other {
                kind: kind.to_owned(),
                scope: scope.to_owned(),
            };
        }

        let components = scope.split(':').collect::<Vec<_>>();
        match components.as_slice() {
            ["system"] => Self::SystemReconciliation,
            ["project", id] if !id.is_empty() => Self::Project {
                id: (*id).to_owned(),
            },
            ["resource", "caddy", _track] => Self::GatewayRuntime,
            ["resource", "php" | "frankenphp", _track] => Self::SystemReconciliation,
            ["resource", name, track] if !name.is_empty() && !track.is_empty() => Self::Resource {
                name: (*name).to_owned(),
                track: (*track).to_owned(),
            },
            _ => Self::Other {
                kind: kind.to_owned(),
                scope: scope.to_owned(),
            },
        }
    }

    fn database_identity(&self) -> (String, String) {
        match self {
            Self::SystemReconciliation => ("system_reconciliation".to_owned(), String::new()),
            Self::GatewayRuntime => ("gateway_runtime".to_owned(), String::new()),
            Self::Project { id } => ("project".to_owned(), id.clone()),
            Self::Resource { name, track } => ("resource".to_owned(), format!("{name}:{track}")),
            Self::UpdateAssessment => ("update_assessment".to_owned(), String::new()),
            Self::Other { kind, scope } => (format!("other:{kind}"), scope.clone()),
        }
    }

    fn from_database(subject_kind: &str, subject_id: &str) -> Self {
        match subject_kind {
            "system_reconciliation" => Self::SystemReconciliation,
            "gateway_runtime" => Self::GatewayRuntime,
            "project" => Self::Project {
                id: subject_id.to_owned(),
            },
            "resource" => subject_id.split_once(':').map_or_else(
                || Self::Other {
                    kind: subject_kind.to_owned(),
                    scope: subject_id.to_owned(),
                },
                |(name, track)| Self::Resource {
                    name: name.to_owned(),
                    track: track.to_owned(),
                },
            ),
            "update_assessment" => Self::UpdateAssessment,
            _ => Self::Other {
                kind: subject_kind
                    .strip_prefix("other:")
                    .unwrap_or(subject_kind)
                    .to_owned(),
                scope: subject_id.to_owned(),
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortRequest {
    owner: PortOwner,
    preferred_port: u16,
    fallback_start: u16,
    fallback_end: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortOwner {
    Dns,
    PhpWorker {
        php_runtime_key: String,
    },
    Resource {
        name: String,
        track: String,
        port: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortAssignment {
    pub owner: PortOwner,
    pub port: u16,
    pub updated_at: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectConfigWatch {
    pub project_id: String,
    pub project_path: Utf8PathBuf,
    /// Whether worktree discovery linked the Project. Discovered Projects are never discovery
    /// sources.
    pub discovered: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ManagedResourceDesiredState {
    Installed,
    Removed,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PostgresPreloadLibrary {
    PgStatStatements,
    PgCron,
    TimescaleDb,
    PgDuckDb,
}

impl PostgresPreloadLibrary {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PgStatStatements => "pg_stat_statements",
            Self::PgCron => "pg_cron",
            Self::TimescaleDb => "timescaledb",
            Self::PgDuckDb => "pg_duckdb",
        }
    }

    fn from_name(track: &str, library: &str) -> Result<Self, StateError> {
        match library {
            "pg_stat_statements" => Ok(Self::PgStatStatements),
            "pg_cron" => Ok(Self::PgCron),
            "timescaledb" => Ok(Self::TimescaleDb),
            "pg_duckdb" => Ok(Self::PgDuckDb),
            _ => Err(StateError::UnsupportedPostgresPreloadLibrary {
                track: track.to_string(),
                library: library.to_string(),
            }),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedResourceTrackRecord {
    pub resource_name: String,
    pub track: String,
    pub desired_state: ManagedResourceDesiredState,
    pub installed_version: Option<String>,
    pub current_artifact_path: Option<Utf8PathBuf>,
    pub env: EnvContextValues,
    pub usage_count: i64,
    pub removal_prune: bool,
    pub removal_force: bool,
    pub updated_at: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagedResourceTrackDesiredInput<'a> {
    pub resource_name: &'a str,
    pub track: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagedResourceTrackInstallInput<'a> {
    pub resource_name: &'a str,
    pub track: &'a str,
    pub installed_version: &'a str,
    pub current_artifact_path: &'a Utf8Path,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagedResourceTrackRemovalInput<'a> {
    pub resource_name: &'a str,
    pub track: &'a str,
    pub prune: bool,
    pub force: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkProjectInput {
    pub path: Utf8PathBuf,
    pub original_path: Utf8PathBuf,
    pub primary_hostname: String,
    pub config_path: Utf8PathBuf,
    pub desired_php_track: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkDiscoveredProjectInput {
    pub source_project_id: String,
    pub worktree_id: String,
    /// The worktree checkout's directory name, which names the Project.
    pub worktree_name: String,
    pub path: Utf8PathBuf,
    pub config_path: Utf8PathBuf,
    pub mode: ProjectMode,
}

/// A Project PV discovered as a Git worktree of a source Project.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredProjectRecord {
    pub project_id: String,
    pub source_project_id: String,
    pub worktree_id: String,
    pub path: Utf8PathBuf,
}

/// An allocation object of a removed worktree Project that PV still has to delete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingCleanupRecord {
    pub resource_name: String,
    pub track: String,
    pub generated_name: String,
    /// Why the last attempt didn't delete it, if one failed.
    pub last_error: Option<String>,
}

/// A worktree the user unlinked, which PV doesn't discover again until Git drops it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorktreeOptOutRecord {
    pub source_project_id: String,
    pub worktree_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkProjectResult {
    pub status: LinkProjectStatus,
    pub project: ProjectRecord,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProjectMode {
    Served,
    ResourceOnly,
}

impl ProjectMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Served => "served",
            Self::ResourceOnly => "resource-only",
        }
    }

    const fn as_database(self) -> i64 {
        match self {
            Self::Served => 1,
            Self::ResourceOnly => 0,
        }
    }

    fn from_database(serves_http: i64) -> Result<Self, StateError> {
        match serves_http {
            1 => Ok(Self::Served),
            0 => Ok(Self::ResourceOnly),
            value => Err(StateError::UnknownProjectMode { value }),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LinkProjectStatus {
    Created,
    Updated,
    Unchanged,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectRecord {
    pub id: String,
    pub slug: String,
    pub mode: ProjectMode,
    pub proxy_port: Option<u16>,
    pub path: Utf8PathBuf,
    pub original_path: Utf8PathBuf,
    pub primary_hostname: Option<String>,
    pub config_path: Utf8PathBuf,
    pub desired_php_track: Option<String>,
    pub php_runtime: ProjectPhpRuntimeRecord,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectPhpRuntimeRecord {
    pub track: Option<String>,
    pub requested_extensions: Vec<String>,
    pub loaded_extensions: Vec<String>,
    pub ignored_extensions: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectPhpRuntimeInput {
    pub track: String,
    pub requested_extensions: Vec<String>,
    pub loaded_extensions: Vec<String>,
    pub ignored_extensions: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectReconciliationStateInput {
    /// Requests a queued setup job on a discovered Project's first apply, retaining its log path.
    pub setup_hook_log: Option<Utf8PathBuf>,
    pub project_id: String,
    pub link: LinkProjectInput,
    pub mode: ProjectMode,
    pub proxy_port: Option<u16>,
    pub php_runtime: Option<ProjectPhpRuntimeInput>,
    pub env_status: ProjectEnvObservedStatus,
    pub env_message: Option<String>,
    pub env_warnings: Vec<ProjectEnvObservedWarningInput>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectManagedResourceInput {
    pub resource_name: String,
    pub track: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectManagedResourceRecord {
    pub project_id: String,
    pub resource_name: String,
    pub track: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceAllocationInput {
    pub allocation_name: String,
    pub generated_name: String,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ResourceAllocationStatus {
    Desired,
    Ready,
    Inactive,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceAllocationRecord {
    pub id: String,
    pub project_id: String,
    pub resource_name: String,
    pub track: String,
    pub allocation_name: String,
    pub generated_name: String,
    pub env: EnvContextValues,
    pub status: ResourceAllocationStatus,
    pub created_at: String,
    pub updated_at: String,
}

/// A Resource allocation object left on a track the Project no longer uses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetiredResourceAllocationRecord {
    pub resource_name: String,
    pub track: String,
    pub generated_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvStateContext {
    pub project_id: String,
    pub primary_hostname: Option<String>,
    pub resources: BTreeMap<String, ProjectEnvResourceContext>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvResourceContext {
    pub track: String,
    pub values: EnvContextValues,
    pub allocations: BTreeMap<String, ProjectEnvAllocationContext>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvAllocationContext {
    pub generated_name: String,
    pub values: EnvContextValues,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProjectEnvObservedStatus {
    Pending,
    Rendered,
    Warning,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvObservedWarningInput {
    pub kind: String,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvObservedWarningRecord {
    pub project_id: String,
    pub kind: String,
    pub message: String,
    pub observed_at: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvObservedStateRecord {
    pub project_id: String,
    pub status: ProjectEnvObservedStatus,
    pub message: Option<String>,
    pub observed_at: String,
    pub warnings: Vec<ProjectEnvObservedWarningRecord>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RuntimeSubject {
    Gateway,
    PhpWorker { php_track: String },
    PhpRuntimeWorker { php_runtime_key: String },
    Resource { name: String, track: String },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RuntimeObservedStatus {
    Pending,
    Running,
    Degraded,
    Failed,
    Stopped,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeObservedStateRecord {
    pub subject: RuntimeSubject,
    pub status: RuntimeObservedStatus,
    pub message: Option<String>,
    pub observed_at: String,
}

pub fn php_runtime_key(track: &str, loaded_extensions: &[String]) -> Result<String, StateError> {
    validate_project_php_track(track)?;
    for extension in loaded_extensions {
        validate_php_extension_identity(extension)?;
    }

    let mut loaded_extensions = loaded_extensions.to_vec();
    loaded_extensions.sort();
    loaded_extensions.dedup();
    if loaded_extensions.is_empty() {
        return Ok(track.to_string());
    }

    Ok(format!("{track}+{}", loaded_extensions.join("+")))
}

struct JobRecordRow {
    id: String,
    kind: String,
    scope: String,
    status: String,
    started_at: String,
    finished_at: Option<String>,
    summary: Option<String>,
    error: Option<String>,
}

impl JobRecordRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            kind: row.get(1)?,
            scope: row.get(2)?,
            status: row.get(3)?,
            started_at: row.get(4)?,
            finished_at: row.get(5)?,
            summary: row.get(6)?,
            error: row.get(7)?,
        })
    }

    fn into_record(self) -> Result<JobRecord, StateError> {
        Ok(JobRecord {
            id: self.id,
            kind: self.kind,
            scope: self.scope,
            status: JobStatus::from_database(self.status)?,
            started_at: self.started_at,
            finished_at: self.finished_at,
            summary: self.summary,
            error: self.error,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct JobDiagnosticOutcome {
    job_id: String,
    subject: JobDiagnosticSubject,
    outcome: String,
}

struct PortAssignmentRow {
    owner_kind: String,
    owner_id: String,
    owner_track: String,
    owner_port: String,
    port: u16,
    updated_at: String,
}

struct ManagedResourceTrackRow {
    resource_name: String,
    track: String,
    desired_state: String,
    installed_version: Option<String>,
    current_artifact_path: Option<String>,
    env_json: String,
    usage_count: i64,
    removal_prune: bool,
    removal_force: bool,
    updated_at: String,
}

struct ProjectManagedResourceRow {
    project_id: String,
    resource_name: String,
    track: String,
    created_at: String,
    updated_at: String,
}

struct ResourceAllocationRow {
    id: String,
    project_id: String,
    resource_name: String,
    track: String,
    allocation_name: String,
    generated_name: String,
    env_json: String,
    status: String,
    created_at: String,
    updated_at: String,
}

struct ProjectEnvObservedStateRow {
    project_id: String,
    status: String,
    message: Option<String>,
    observed_at: String,
}

struct ProjectEnvObservedWarningRow {
    project_id: String,
    kind: String,
    message: String,
    observed_at: String,
}

struct RuntimeObservedStateRow {
    subject_kind: String,
    subject_id: String,
    status: String,
    message: Option<String>,
    observed_at: String,
}

struct ProjectRow {
    id: String,
    project_slug: Option<String>,
    serves_http: i64,
    proxy_port: Option<u16>,
    path: String,
    original_path: Option<String>,
    primary_hostname: String,
    config_path: Option<String>,
    desired_php_track: Option<String>,
    created_at: String,
    updated_at: String,
}

struct PortIdentity {
    owner_kind: &'static str,
    owner_id: String,
    owner_track: String,
    owner_port: String,
}

impl Database {
    pub fn open(paths: &PvPaths) -> Result<Self, StateError> {
        Self::open_with_migrations(paths, migrations::DEFAULT_MIGRATIONS)
    }

    pub fn open_read_only(paths: &PvPaths) -> Result<Option<Self>, StateError> {
        if !fs::database_exists(paths) {
            return Ok(None);
        }

        let connection = Connection::open_with_flags(paths.db(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_read_connection(&connection)?;

        Ok(Some(Self { connection }))
    }

    /// Opens `pv.db` read-only when it exists and has every migration applied, so a command that
    /// only reads state writes nothing, including where `~/.pv` is read-only. `None` means the
    /// caller must use [`Database::open`] to create or migrate it.
    pub fn open_current_read_only(paths: &PvPaths) -> Result<Option<Self>, StateError> {
        let Some(database) = Self::open_read_only(paths)? else {
            return Ok(None);
        };
        if migrations::pending(&database.connection, migrations::DEFAULT_MIGRATIONS)? {
            return Ok(None);
        }

        Ok(Some(database))
    }

    pub(crate) fn open_with_migrations(
        paths: &PvPaths,
        migrations: &[migrations::Migration],
    ) -> Result<Self, StateError> {
        fs::ensure_layout(paths)?;

        let database_existed = fs::database_exists(paths);
        let mut connection = Connection::open(paths.db())?;
        fs::secure_database_files(paths)?;
        configure_connection(&connection)?;
        migrations::run(paths, &mut connection, migrations, database_existed)?;
        fs::secure_database_files(paths)?;

        Ok(Self { connection })
    }

    pub fn inspect(&self) -> Result<DatabaseInspection, StateError> {
        Ok(DatabaseInspection {
            busy_timeout_ms: self.pragma_i64("busy_timeout")?,
            foreign_keys_enabled: self.pragma_bool("foreign_keys")?,
            journal_mode: self.pragma_string("journal_mode")?,
            migrations: self.applied_migration_names()?,
            tables: self.table_names()?,
        })
    }

    pub fn start_job(&mut self, kind: &str, scope: &str) -> Result<JobRecord, StateError> {
        self.start_job_with_summary(kind, scope, None)
    }

    pub fn start_job_with_summary(
        &mut self,
        kind: &str,
        scope: &str,
        summary: Option<&str>,
    ) -> Result<JobRecord, StateError> {
        let started_at = timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let job = start_job_in_transaction(&transaction, kind, scope, summary, started_at)?;
        transaction.commit()?;
        Ok(job)
    }

    /// Records a foreground run after execution, atomically with its terminal status and
    /// diagnostic outcomes. Callers must pass no subjects for successful but incomplete work.
    pub fn record_finished_job(
        &mut self,
        kind: &str,
        scope: &str,
        result: Result<&str, &str>,
        subjects: &[JobDiagnosticSubject],
    ) -> Result<JobRecord, StateError> {
        let finished_at = timestamp()?;
        let (status, summary, error, outcome) = match result {
            Ok(summary) => (JobStatus::Succeeded, Some(summary), None, "success"),
            Err(error) => (JobStatus::Failed, None, Some(error), "failure"),
        };
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = next_job_id(&transaction)?;
        transaction.execute(
            "INSERT INTO jobs (id, kind, scope, status, started_at, finished_at, summary, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7)",
            params![
                id,
                kind,
                scope,
                status.as_str(),
                finished_at,
                summary,
                error
            ],
        )?;
        for subject in subjects {
            insert_job_diagnostic_outcome(&transaction, &id, subject, outcome)?;
        }
        prune_old_jobs(&transaction)?;
        let job = JobRecord {
            id,
            kind: kind.to_string(),
            scope: scope.to_string(),
            status,
            started_at: finished_at.clone(),
            finished_at: Some(finished_at),
            summary: summary.map(str::to_string),
            error: error.map(str::to_string),
        };
        transaction.commit()?;
        Ok(job)
    }

    pub fn complete_job(&mut self, id: &str, summary: &str) -> Result<(), StateError> {
        self.complete_job_with_coverage(id, summary, &[])
    }

    pub fn complete_job_with_coverage(
        &mut self,
        id: &str,
        summary: &str,
        coverage: &[JobDiagnosticSubject],
    ) -> Result<(), StateError> {
        let finished_at = timestamp()?;

        let updated = self.transaction(|transaction| {
            let updated = transaction.execute(
                "UPDATE jobs SET status = ?1, finished_at = ?2, summary = ?3, error = NULL WHERE id = ?4",
                params![JobStatus::Succeeded.as_str(), finished_at, summary, id],
            )?;
            if updated > 0 {
                for subject in coverage {
                    insert_job_diagnostic_outcome(transaction, id, subject, "success")?;
                }
                prune_old_jobs(transaction)?;
            }

            Ok(updated)
        })?;
        if updated == 0 {
            return Err(StateError::JobNotFound { id: id.to_string() });
        }

        Ok(())
    }

    pub fn fail_job(&mut self, id: &str, error: &str) -> Result<(), StateError> {
        self.fail_job_with_optional_subject(id, error, None)
    }

    pub fn fail_job_with_subject(
        &mut self,
        id: &str,
        error: &str,
        subject: &JobDiagnosticSubject,
    ) -> Result<(), StateError> {
        self.fail_job_with_optional_subject(id, error, Some(subject))
    }

    fn fail_job_with_optional_subject(
        &mut self,
        id: &str,
        error: &str,
        subject: Option<&JobDiagnosticSubject>,
    ) -> Result<(), StateError> {
        let finished_at = timestamp()?;

        let updated = self.transaction(|transaction| {
            let identity = transaction
                .query_row(
                    "SELECT kind, scope FROM jobs WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            let updated = transaction.execute(
                "UPDATE jobs SET status = ?1, finished_at = ?2, error = ?3 WHERE id = ?4",
                params![JobStatus::Failed.as_str(), finished_at, error, id],
            )?;
            if let Some((kind, scope)) = identity {
                let subject = subject
                    .cloned()
                    .unwrap_or_else(|| JobDiagnosticSubject::from_job_identity(&kind, &scope));
                insert_job_diagnostic_outcome(transaction, id, &subject, "failure")?;
                prune_old_jobs(transaction)?;
            }

            Ok(updated)
        })?;
        if updated == 0 {
            return Err(StateError::JobNotFound { id: id.to_string() });
        }

        Ok(())
    }

    pub fn fail_running_jobs(&mut self, error: &str) -> Result<usize, StateError> {
        let finished_at = timestamp()?;

        let updated = self.transaction(|transaction| {
            let running_jobs = {
                let mut statement = transaction
                    .prepare("SELECT id, kind, scope FROM jobs WHERE status = ?1 ORDER BY id")?;
                let rows = statement.query_map(params![JobStatus::Running.as_str()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                let mut jobs = Vec::new();
                for row in rows {
                    jobs.push(row?);
                }
                jobs
            };
            let updated = running_jobs.len();
            if updated > 0 {
                for (id, kind, scope) in running_jobs {
                    transaction.execute(
                        "UPDATE jobs SET status = ?1, finished_at = ?2,
                         error = CASE WHEN kind = 'hooks' AND summary IS NOT NULL
                             THEN ?3 || '; ' || summary ELSE ?3 END WHERE id = ?4",
                        params![JobStatus::Failed.as_str(), finished_at, error, id],
                    )?;
                    let subject = JobDiagnosticSubject::from_job_identity(&kind, &scope);
                    insert_job_diagnostic_outcome(transaction, &id, &subject, "failure")?;
                }
                prune_old_jobs(transaction)?;
            }

            Ok(updated)
        })?;

        Ok(updated)
    }

    pub fn recent_jobs(&self) -> Result<Vec<JobRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT id, kind, scope, status, started_at, finished_at, summary, error FROM jobs ORDER BY started_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![RECENT_JOB_LIMIT], JobRecordRow::read)?;
        let mut jobs = Vec::new();

        for row in rows {
            jobs.push(row?.into_record()?);
        }

        Ok(jobs)
    }

    /// Reads a job by its accepted ID, including running jobs beyond the history display limit.
    pub fn job(&self, id: &str) -> Result<Option<JobRecord>, StateError> {
        self.connection.query_row(
            "SELECT id, kind, scope, status, started_at, finished_at, summary, error FROM jobs WHERE id = ?1",
            params![id], JobRecordRow::read,
        ).optional()?.map(JobRecordRow::into_record).transpose()
    }

    /// Queued daemon hook runs also have running rows, so terminal runs see them before execution.
    pub fn active_hook_job(&self, scope: &str) -> Result<Option<JobRecord>, StateError> {
        self.connection
            .query_row(
                "SELECT id, kind, scope, status, started_at, finished_at, summary, error FROM jobs
            WHERE kind = 'hooks' AND scope = ?1 AND status = 'running' ORDER BY id LIMIT 1",
                params![scope],
                JobRecordRow::read,
            )
            .optional()?
            .map(JobRecordRow::into_record)
            .transpose()
    }

    pub fn unresolved_job_failures(&self) -> Result<Vec<UnresolvedJobFailure>, StateError> {
        let jobs = self.recent_jobs()?;
        let outcomes = self.job_diagnostic_outcomes()?;
        let runtime_states = self.runtime_observed_states()?;
        let jobs_by_id = jobs
            .iter()
            .map(|job| (job.id.as_str(), job))
            .collect::<BTreeMap<_, _>>();
        let mut newer_successes = Vec::new();
        let mut visited_failures = BTreeSet::new();
        let mut recorded_failure_job_ids = BTreeSet::new();
        let mut unresolved = Vec::new();

        for outcome in outcomes {
            if outcome.outcome == "success" {
                newer_successes.push(outcome.subject);
                continue;
            }
            if outcome.outcome != "failure" {
                continue;
            }
            recorded_failure_job_ids.insert(outcome.job_id.clone());
            let Some(job) = jobs_by_id.get(outcome.job_id.as_str()) else {
                continue;
            };
            if !visited_failures.insert(outcome.subject.clone())
                || newer_successes
                    .iter()
                    .any(|coverage| coverage == &outcome.subject)
                || self.has_newer_healthy_observation(job, &outcome.subject, &runtime_states)?
            {
                continue;
            }
            if !self.hook_failure_is_linked(&outcome.subject)? {
                continue;
            }
            unresolved.push(UnresolvedJobFailure {
                job: (*job).clone(),
                subject: outcome.subject,
            });
        }
        drop(jobs_by_id);

        for job in jobs {
            if job.status != JobStatus::Failed || recorded_failure_job_ids.contains(&job.id) {
                continue;
            }
            let subject = JobDiagnosticSubject::from_job_identity(&job.kind, &job.scope);
            if !visited_failures.insert(subject.clone())
                || newer_successes.iter().any(|coverage| coverage == &subject)
                || self.has_newer_healthy_observation(&job, &subject, &runtime_states)?
            {
                continue;
            }
            if self.hook_failure_is_linked(&subject)? {
                unresolved.push(UnresolvedJobFailure { job, subject });
            }
        }

        Ok(unresolved)
    }

    fn hook_failure_is_linked(&self, subject: &JobDiagnosticSubject) -> Result<bool, StateError> {
        if let JobDiagnosticSubject::Other { kind, scope } = subject
            && kind == "hooks"
        {
            let components = scope.split(':').collect::<Vec<_>>();
            match components.as_slice() {
                ["project", project_id] => return Ok(self.project_by_id(project_id)?.is_some()),
                // A pre-link prepare failure only matters while its worktree waits to be linked.
                ["worktree", source_project_id, worktree_id] => {
                    let linked = self.discovered_projects()?.into_iter().any(|project| {
                        project.source_project_id == *source_project_id
                            && project.worktree_id == *worktree_id
                    });
                    return Ok(!linked && self.project_by_id(source_project_id)?.is_some());
                }
                _ => {}
            }
        }
        Ok(true)
    }

    fn job_diagnostic_outcomes(&self) -> Result<Vec<JobDiagnosticOutcome>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT job_id, subject_kind, subject_id, outcome
            FROM job_diagnostic_outcomes
            ORDER BY sequence DESC",
        )?;
        let rows = statement.query_map([], |row| {
            let job_id = row.get::<_, String>(0)?;
            let subject_kind = row.get::<_, String>(1)?;
            let subject_id = row.get::<_, String>(2)?;
            let outcome = row.get::<_, String>(3)?;

            Ok((job_id, subject_kind, subject_id, outcome))
        })?;
        let mut outcomes = Vec::new();
        for row in rows {
            let (job_id, subject_kind, subject_id, outcome) = row?;
            let subject = JobDiagnosticSubject::from_database(&subject_kind, &subject_id);
            outcomes.push(JobDiagnosticOutcome {
                job_id,
                subject,
                outcome,
            });
        }

        Ok(outcomes)
    }

    fn has_newer_healthy_observation(
        &self,
        job: &JobRecord,
        subject: &JobDiagnosticSubject,
        runtime_states: &[RuntimeObservedStateRecord],
    ) -> Result<bool, StateError> {
        let failure_at = job.finished_at.as_deref().unwrap_or(&job.started_at);
        let observed_at = match subject {
            JobDiagnosticSubject::GatewayRuntime => runtime_states.iter().find_map(|state| {
                (state.subject == RuntimeSubject::Gateway
                    && state.status == RuntimeObservedStatus::Running)
                    .then(|| state.observed_at.clone())
            }),
            JobDiagnosticSubject::Project { id } => self
                .project_env_observed_state(id)?
                .filter(|state| {
                    matches!(
                        state.status,
                        ProjectEnvObservedStatus::Rendered | ProjectEnvObservedStatus::Warning
                    )
                })
                .map(|state| state.observed_at),
            JobDiagnosticSubject::Resource { name, track } => {
                runtime_states.iter().find_map(|state| {
                    let matches_subject = matches!(
                        &state.subject,
                        RuntimeSubject::Resource {
                            name: actual_name,
                            track: actual_track,
                        } if actual_name == name && actual_track == track
                    );
                    (matches_subject
                        && matches!(
                            state.status,
                            RuntimeObservedStatus::Running | RuntimeObservedStatus::Stopped
                        ))
                    .then(|| state.observed_at.clone())
                })
            }
            JobDiagnosticSubject::SystemReconciliation
            | JobDiagnosticSubject::UpdateAssessment
            | JobDiagnosticSubject::Other { .. } => None,
        };

        Ok(observed_at.is_some_and(|observed_at| observed_at.as_str() > failure_at))
    }

    pub fn link_project(
        &mut self,
        input: LinkProjectInput,
    ) -> Result<LinkProjectResult, StateError> {
        self.link_project_with_mode(input, ProjectMode::Served)
    }

    pub fn link_project_with_mode(
        &mut self,
        mut input: LinkProjectInput,
        mode: ProjectMode,
    ) -> Result<LinkProjectResult, StateError> {
        validate_link_project_input(&input, mode)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = project_by_path_in_transaction(&transaction, &input.path)?;
        let project_id = match &existing {
            Some(project) => project.id.clone(),
            None => generate_project_id(&transaction)?,
        };
        let project_slug = match &existing {
            Some(project) => project.slug.clone(),
            None => generate_project_slug(&transaction, &project_slug_base(&input.path)?, false)?,
        };
        if mode == ProjectMode::ResourceOnly {
            input.primary_hostname = existing
                .as_ref()
                .and_then(|project| project.primary_hostname.clone())
                .unwrap_or_else(|| internal_project_hostname(&project_id));
        } else {
            validate_project_hostname_owner(&transaction, &project_id, &input.primary_hostname)?;
        }
        let status = match &existing {
            Some(project) if project_matches_input(project, &input, mode) => {
                LinkProjectStatus::Unchanged
            }
            Some(_) => LinkProjectStatus::Updated,
            None => LinkProjectStatus::Created,
        };

        match &existing {
            Some(project) => {
                update_project_in_transaction(&transaction, &project.id, &input, mode)?;
            }
            None => insert_project_in_transaction(
                &transaction,
                &project_id,
                &project_slug,
                &input,
                mode,
            )?,
        }
        if mode == ProjectMode::Served
            || existing
                .as_ref()
                .is_some_and(|project| project.primary_hostname.is_some())
        {
            insert_project_primary_hostname_in_transaction(
                &transaction,
                &project_id,
                &input.primary_hostname,
            )?;
        }
        let project =
            project_by_id_in_transaction(&transaction, &project_id)?.ok_or_else(|| {
                StateError::ProjectNotFound {
                    target: project_id.clone(),
                }
            })?;
        transaction.commit()?;

        Ok(LinkProjectResult { status, project })
    }

    /// Unlinks a Project at the user's request. Unlinking a discovered worktree Project also stops
    /// PV from discovering that worktree again, and unlinking a source unlinks its discovered
    /// Projects too.
    pub fn unlink_project(&mut self, project_id: &str) -> Result<ProjectRecord, StateError> {
        self.unlink_project_in_transaction(project_id, false)
    }

    /// Unlinks a discovered worktree Project whose Git worktree is gone, and lists every
    /// allocation object it owned, on any track, for deletion. Its slug and generated names stay
    /// reserved until each object is deleted.
    pub fn remove_discovered_project(
        &mut self,
        project_id: &str,
    ) -> Result<ProjectRecord, StateError> {
        self.unlink_project_in_transaction(project_id, true)
    }

    fn unlink_project_in_transaction(
        &mut self,
        project_id: &str,
        removed_by_git: bool,
    ) -> Result<ProjectRecord, StateError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let project = project_by_id_in_transaction(&transaction, project_id)?.ok_or_else(|| {
            StateError::ProjectNotFound {
                target: project_id.to_string(),
            }
        })?;
        if removed_by_git {
            // The allocation rows go with the Project, so this is the last chance to name them.
            transaction.execute(
                "INSERT OR IGNORE INTO pending_cleanups (
                    resource_name,
                    track,
                    generated_name,
                    project_slug,
                    created_at
                )
                SELECT resource_name, track, generated_name, ?2, ?3
                FROM resource_allocations
                WHERE project_id = ?1
                UNION
                SELECT resource_name, track, generated_name, ?2, ?3
                FROM retired_resource_allocations
                WHERE project_id = ?1",
                params![project_id, project.slug, timestamp()?],
            )?;
        } else {
            // A user unlinking a discovered Project opts its worktree out of discovery.
            transaction.execute(
                "INSERT OR IGNORE INTO worktree_opt_outs (source_project_id, worktree_id)
                SELECT source_project_id, worktree_id
                FROM projects
                WHERE id = ?1 AND source_project_id IS NOT NULL",
                params![project_id],
            )?;
        }
        // Deleting a source deletes its discovered Projects through the foreign key, but their
        // observed state is keyed by subject, so clear it here.
        transaction.execute(
            "DELETE FROM observed_states
            WHERE subject_kind = ?1
            AND (
                subject_id = ?2
                OR subject_id IN (SELECT id FROM projects WHERE source_project_id = ?2)
            )",
            params![PROJECT_ENV_OBSERVED_SUBJECT_KIND, project_id],
        )?;
        transaction.execute(
            "DELETE FROM observed_states WHERE subject_kind = ?1 AND subject_id = ?2",
            params![WORKTREE_DISCOVERY_SUBJECT_KIND, project_id],
        )?;
        let deleted =
            transaction.execute("DELETE FROM projects WHERE id = ?1", params![project_id])?;
        if deleted == 0 {
            return Err(StateError::ProjectNotFound {
                target: project_id.to_string(),
            });
        }
        recalculate_managed_resource_usage_counts_in_transaction(&transaction)?;
        transaction.commit()?;

        Ok(project)
    }

    /// Links a Git worktree of a source Project as its own Project. The slug is
    /// `<source-slug>-<worktree-name>` with the first numeric suffix that leaves both the slug and
    /// `<slug>.test` free, and a served Project's hostname is that `<slug>.test`.
    pub fn link_discovered_project(
        &mut self,
        input: LinkDiscoveredProjectInput,
    ) -> Result<ProjectRecord, StateError> {
        validate_project_path("path", &input.path)?;
        validate_project_path("config path", &input.config_path)?;
        validate_worktree_id(&input.worktree_id)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let source = project_by_id_in_transaction(&transaction, &input.source_project_id)?
            .ok_or_else(|| StateError::ProjectNotFound {
                target: input.source_project_id.clone(),
            })?;
        let project_id = generate_project_id(&transaction)?;
        let base = discovered_project_slug_base(&source, &input.worktree_name);
        let project_slug = generate_project_slug(&transaction, &base, true)?;
        let primary_hostname = match input.mode {
            ProjectMode::Served => {
                let hostname = format!("{project_slug}.test");
                validate_project_hostname_owner(&transaction, &project_id, &hostname)?;
                hostname
            }
            ProjectMode::ResourceOnly => internal_project_hostname(&project_id),
        };
        let link = LinkProjectInput {
            path: input.path.clone(),
            original_path: input.path,
            primary_hostname,
            config_path: input.config_path,
            desired_php_track: None,
        };
        insert_project_in_transaction(&transaction, &project_id, &project_slug, &link, input.mode)?;
        transaction.execute(
            "UPDATE projects SET source_project_id = ?1, worktree_id = ?2 WHERE id = ?3",
            params![input.source_project_id, input.worktree_id, project_id],
        )?;
        if input.mode == ProjectMode::Served {
            insert_project_primary_hostname_in_transaction(
                &transaction,
                &project_id,
                &link.primary_hostname,
            )?;
        }
        let project =
            project_by_id_in_transaction(&transaction, &project_id)?.ok_or_else(|| {
                StateError::ProjectNotFound {
                    target: project_id.clone(),
                }
            })?;
        transaction.commit()?;

        Ok(project)
    }

    /// Follows `git worktree move`: the discovered Project keeps its ID, slug, hostname, and
    /// Resource allocations at its new path.
    pub fn move_discovered_project(
        &mut self,
        project_id: &str,
        path: &Utf8Path,
        config_path: &Utf8Path,
    ) -> Result<(), StateError> {
        validate_project_path("path", path)?;
        validate_project_path("config path", config_path)?;
        let moved = self.connection.execute(
            "UPDATE projects
            SET path = ?1,
                original_path = ?1,
                config_path = ?2,
                updated_at = ?3
            WHERE id = ?4 AND source_project_id IS NOT NULL",
            params![
                path.as_str(),
                config_path.as_str(),
                timestamp()?,
                project_id
            ],
        )?;
        if moved == 0 {
            return Err(StateError::ProjectNotFound {
                target: project_id.to_string(),
            });
        }

        Ok(())
    }

    pub fn discovered_projects(&self) -> Result<Vec<DiscoveredProjectRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT id, source_project_id, worktree_id, path
            FROM projects
            WHERE source_project_id IS NOT NULL
            ORDER BY source_project_id, worktree_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(DiscoveredProjectRecord {
                project_id: row.get(0)?,
                source_project_id: row.get(1)?,
                worktree_id: row.get(2)?,
                path: Utf8PathBuf::from(row.get::<_, String>(3)?),
            })
        })?;

        rows.map(|row| Ok(row?)).collect()
    }

    pub fn worktree_opt_outs(&self) -> Result<Vec<WorktreeOptOutRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT source_project_id, worktree_id
            FROM worktree_opt_outs
            ORDER BY source_project_id, worktree_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(WorktreeOptOutRecord {
                source_project_id: row.get(0)?,
                worktree_id: row.get(1)?,
            })
        })?;

        rows.map(|row| Ok(row?)).collect()
    }

    /// Drops an opt-out once Git no longer registers its worktree.
    pub fn forget_worktree_opt_out(
        &mut self,
        source_project_id: &str,
        worktree_id: &str,
    ) -> Result<(), StateError> {
        self.connection.execute(
            "DELETE FROM worktree_opt_outs WHERE source_project_id = ?1 AND worktree_id = ?2",
            params![source_project_id, worktree_id],
        )?;

        Ok(())
    }

    /// The commands not yet approved for `folder`, in their order and without repeats.
    pub fn unapproved_hook_commands(
        &self,
        folder: &Utf8Path,
        commands: &[String],
    ) -> Result<Vec<String>, StateError> {
        let mut approved = self
            .connection
            .prepare("SELECT 1 FROM hook_approvals WHERE folder = ?1 AND command = ?2")?;
        let mut unapproved = Vec::new();
        for command in commands {
            if !unapproved.contains(command)
                && !approved.exists(params![folder.as_str(), command])?
            {
                unapproved.push(command.clone());
            }
        }

        Ok(unapproved)
    }

    /// Records approval of each exact command for `folder`. Existing approvals are kept.
    pub fn approve_hook_commands(
        &mut self,
        folder: &Utf8Path,
        commands: &[String],
    ) -> Result<(), StateError> {
        let approved_at = timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for command in commands {
            transaction.execute(
                "INSERT OR IGNORE INTO hook_approvals (folder, command, approved_at)
                VALUES (?1, ?2, ?3)",
                params![folder.as_str(), command, approved_at],
            )?;
        }
        transaction.commit()?;

        Ok(())
    }

    /// Allocation objects of removed worktree Projects that PV still has to delete.
    pub fn pending_cleanups(&self) -> Result<Vec<PendingCleanupRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT resource_name, track, generated_name, last_error
            FROM pending_cleanups
            ORDER BY resource_name, track, generated_name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(PendingCleanupRecord {
                resource_name: row.get(0)?,
                track: row.get(1)?,
                generated_name: row.get(2)?,
                last_error: row.get(3)?,
            })
        })?;

        rows.map(|row| Ok(row?)).collect()
    }

    /// Forgets cleanups whose names a linked Project owns again, on its current track or as a
    /// retired allocation, so cleanup never deletes that Project's object. Only a previous PV
    /// version, which ignores the list, hands one out.
    pub fn forget_reclaimed_cleanups(&mut self) -> Result<(), StateError> {
        self.connection.execute(
            "DELETE FROM pending_cleanups
            WHERE EXISTS (
                SELECT 1 FROM resource_allocations owned
                WHERE owned.resource_name = pending_cleanups.resource_name
                    AND owned.track = pending_cleanups.track
                    AND owned.generated_name = pending_cleanups.generated_name
                UNION ALL
                SELECT 1 FROM retired_resource_allocations owned
                WHERE owned.resource_name = pending_cleanups.resource_name
                    AND owned.track = pending_cleanups.track
                    AND owned.generated_name = pending_cleanups.generated_name
            )",
            [],
        )?;

        Ok(())
    }

    /// Forgets a cleanup whose object is deleted, which also frees its names.
    pub fn complete_cleanup(&mut self, cleanup: &PendingCleanupRecord) -> Result<(), StateError> {
        self.connection.execute(
            "DELETE FROM pending_cleanups
            WHERE resource_name = ?1 AND track = ?2 AND generated_name = ?3",
            params![cleanup.resource_name, cleanup.track, cleanup.generated_name],
        )?;

        Ok(())
    }

    pub fn record_cleanup_failure(
        &mut self,
        cleanup: &PendingCleanupRecord,
        error: &str,
    ) -> Result<(), StateError> {
        self.connection.execute(
            "UPDATE pending_cleanups
            SET last_error = ?4
            WHERE resource_name = ?1 AND track = ?2 AND generated_name = ?3",
            params![
                cleanup.resource_name,
                cleanup.track,
                cleanup.generated_name,
                error
            ],
        )?;

        Ok(())
    }

    pub fn validate_project_primary_hostname(
        &self,
        project_id: &str,
        primary_hostname: &str,
    ) -> Result<(), StateError> {
        validate_project_hostname_owner(&self.connection, project_id, primary_hostname)
    }

    pub fn validate_project_proxy_port(
        &self,
        project_id: &str,
        port: u16,
    ) -> Result<(), StateError> {
        validate_project_proxy_port_owner(&self.connection, project_id, port)
    }

    pub fn replace_project_desired_php_track(
        &mut self,
        project_id: &str,
        desired_php_track: Option<&str>,
    ) -> Result<ProjectRecord, StateError> {
        let runtime = desired_php_track.map(|track| ProjectPhpRuntimeInput {
            track: track.to_string(),
            requested_extensions: Vec::new(),
            loaded_extensions: Vec::new(),
            ignored_extensions: Vec::new(),
        });

        self.replace_project_php_runtime(project_id, runtime.as_ref())
    }

    pub fn replace_project_php_runtime(
        &mut self,
        project_id: &str,
        runtime: Option<&ProjectPhpRuntimeInput>,
    ) -> Result<ProjectRecord, StateError> {
        let runtime = project_php_runtime_database_values(runtime)?;
        replace_project_php_runtime_in_connection(&self.connection, project_id, &runtime)?;

        self.project_by_id(project_id)?
            .ok_or_else(|| StateError::ProjectNotFound {
                target: project_id.to_string(),
            })
    }

    /// Records a full Project apply and atomically admits setup on a discovered first success
    /// when `setup_hook_log` is supplied. Returns the committed setup job ID for runner handoff.
    pub fn finalize_project_reconciliation(
        &mut self,
        mut input: ProjectReconciliationStateInput,
    ) -> Result<(ProjectRecord, Option<String>), StateError> {
        let proxy_port = input
            .proxy_port
            .filter(|_| input.mode == ProjectMode::Served);
        if proxy_port.is_some() && input.php_runtime.is_some() {
            return Err(StateError::ProjectProxyRuntimeConflict {
                project_id: input.project_id,
            });
        }
        input.link.desired_php_track = input
            .php_runtime
            .as_ref()
            .map(|runtime| runtime.track.clone());
        validate_link_project_input(&input.link, input.mode)?;
        validate_project_env_observed_warnings(&input.env_warnings)?;
        let runtime = project_php_runtime_database_values(input.php_runtime.as_ref())?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let project =
            project_by_id_in_transaction(&transaction, &input.project_id)?.ok_or_else(|| {
                StateError::ProjectNotFound {
                    target: input.project_id.clone(),
                }
            })?;

        if input.mode == ProjectMode::ResourceOnly {
            input.link.primary_hostname = project
                .primary_hostname
                .clone()
                .unwrap_or_else(|| internal_project_hostname(&project.id));
        } else {
            validate_project_hostname_owner(
                &transaction,
                &project.id,
                &input.link.primary_hostname,
            )?;
        }
        update_project_in_transaction(&transaction, &project.id, &input.link, input.mode)?;
        if input.mode == ProjectMode::Served || project.primary_hostname.is_some() {
            insert_project_primary_hostname_in_transaction(
                &transaction,
                &project.id,
                &input.link.primary_hostname,
            )?;
        }
        replace_project_php_runtime_in_connection(&transaction, &project.id, &runtime)?;
        if let Some(port) = proxy_port {
            validate_project_proxy_port_owner(&transaction, &project.id, port)?;
        }
        transaction.execute(
            "UPDATE projects SET proxy_port = ?1 WHERE id = ?2",
            params![proxy_port, project.id],
        )?;
        record_project_env_observed_snapshot_in_transaction(
            &transaction,
            &project.id,
            input.env_status,
            input.env_message.as_deref(),
            &input.env_warnings,
        )?;
        // The first full success ends a discovered worktree's wait to be served.
        let first_reconciled = transaction.execute(
            "UPDATE projects
            SET first_reconciled_at = ?1
            WHERE id = ?2 AND first_reconciled_at IS NULL",
            params![timestamp()?, project.id],
        )? > 0;
        let setup_job = if first_reconciled
            && let Some(log) = input.setup_hook_log
            && transaction.query_row(
                "SELECT source_project_id IS NOT NULL FROM projects WHERE id = ?1",
                [&project.id],
                |row| row.get::<_, bool>(0),
            )? {
            Some(
                start_job_in_transaction(
                    &transaction,
                    "hooks",
                    &format!("project:{}", project.id),
                    Some(&format!("setup hooks queued (log: {log})")),
                    timestamp()?,
                )?
                .id,
            )
        } else {
            None
        };
        let project =
            project_by_id_in_transaction(&transaction, &project.id)?.ok_or_else(|| {
                StateError::ProjectNotFound {
                    target: input.project_id,
                }
            })?;
        transaction.commit()?;

        Ok((project, setup_job))
    }

    /// Discovered worktree Projects that haven't had a full reconciliation succeed yet. They get no
    /// Gateway route or PHP worker until one does.
    pub fn held_project_ids(&self) -> Result<BTreeSet<String>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT id
            FROM projects
            WHERE source_project_id IS NOT NULL
            AND first_reconciled_at IS NULL",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;

        rows.map(|row| Ok(row?)).collect()
    }

    pub fn project_by_id(&self, project_id: &str) -> Result<Option<ProjectRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT id, path, original_path, primary_hostname, config_path, desired_php_track, created_at, updated_at, project_slug, serves_http, proxy_port
            FROM projects
            WHERE id = ?1",
        )?;
        let mut rows = statement.query_map(params![project_id], project_from_row)?;

        match rows.next() {
            Some(row) => row?.into_record(&self.connection).map(Some),
            None => Ok(None),
        }
    }

    pub fn project_by_path(&self, path: &Utf8Path) -> Result<Option<ProjectRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT id, path, original_path, primary_hostname, config_path, desired_php_track, created_at, updated_at, project_slug, serves_http, proxy_port
            FROM projects
            WHERE path = ?1",
        )?;
        let mut rows = statement.query_map(params![path.as_str()], project_from_row)?;

        match rows.next() {
            Some(row) => row?.into_record(&self.connection).map(Some),
            None => Ok(None),
        }
    }

    pub fn project_by_hostname(&self, hostname: &str) -> Result<Option<ProjectRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT projects.id, projects.path, projects.original_path, projects.primary_hostname, projects.config_path, projects.desired_php_track, projects.created_at, projects.updated_at, projects.project_slug, projects.serves_http, projects.proxy_port
            FROM projects
            INNER JOIN project_hostnames ON project_hostnames.project_id = projects.id
            WHERE project_hostnames.hostname = ?1",
        )?;
        let mut rows = statement.query_map(params![hostname], project_from_row)?;

        match rows.next() {
            Some(row) => row?.into_record(&self.connection).map(Some),
            None => Ok(None),
        }
    }

    pub fn project_by_slug(&self, slug: &str) -> Result<Option<ProjectRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT id, path, original_path, primary_hostname, config_path, desired_php_track, created_at, updated_at, project_slug, serves_http, proxy_port
            FROM projects
            WHERE project_slug = ?1",
        )?;
        let mut rows = statement.query_map(params![slug], project_from_row)?;

        match rows.next() {
            Some(row) => row?.into_record(&self.connection).map(Some),
            None => Ok(None),
        }
    }

    /// The nearest linked Project at or above `path`, within the Git checkout holding `path`. A
    /// linked worktree, submodule or nested repository inside a linked Project never resolves to
    /// that Project.
    pub fn nearest_project_for_path(
        &self,
        path: &Utf8Path,
    ) -> Result<Option<ProjectRecord>, StateError> {
        let checkout_root = fs::git_checkout_root(path)?;

        Ok(self
            .projects()?
            .into_iter()
            .filter(|project| path.starts_with(&project.path))
            .filter(|project| checkout_root.is_none_or(|root| project.path.starts_with(root)))
            .max_by_key(|project| project.path.as_str().len()))
    }

    pub fn projects(&self) -> Result<Vec<ProjectRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT id, path, original_path, primary_hostname, config_path, desired_php_track, created_at, updated_at, project_slug, serves_http, proxy_port
            FROM projects
            ORDER BY project_slug",
        )?;
        let rows = statement.query_map([], project_from_row)?;
        let mut projects = Vec::new();

        for row in rows {
            projects.push(row?.into_record(&self.connection)?);
        }

        Ok(projects)
    }

    pub fn global_php_default_track(&self) -> Result<Option<String>, StateError> {
        let track = self
            .connection
            .query_row(
                "SELECT track FROM global_php_default_track WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        Ok(track)
    }

    pub fn record_global_php_default_track(&mut self, track: &str) -> Result<(), StateError> {
        validate_concrete_track(track)?;

        let updated_at = timestamp()?;
        self.connection.execute(
            "INSERT INTO global_php_default_track (id, track, updated_at)
            VALUES (1, ?1, ?2)
            ON CONFLICT(id) DO UPDATE SET
                track = excluded.track,
                updated_at = excluded.updated_at",
            params![track, updated_at],
        )?;

        Ok(())
    }

    pub fn replace_project_managed_resources(
        &mut self,
        project_id: &str,
        requirements: &[ProjectManagedResourceInput],
    ) -> Result<Vec<ProjectManagedResourceRecord>, StateError> {
        validate_project_managed_resource_inputs(requirements)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project_exists_in_transaction(&transaction, project_id)?;
        let updated_at = timestamp()?;

        for requirement in requirements {
            upsert_managed_resource_track_desired_in_transaction(
                &transaction,
                &requirement.resource_name,
                &requirement.track,
                &updated_at,
            )?;
            transaction.execute(
                "INSERT INTO project_managed_resources (
                    project_id,
                    resource_name,
                    track,
                    created_at,
                    updated_at
                )
                VALUES (?1, ?2, ?3, ?4, ?4)
                ON CONFLICT(project_id, resource_name) DO UPDATE SET
                    track = excluded.track,
                    updated_at = excluded.updated_at",
                params![
                    project_id,
                    requirement.resource_name.as_str(),
                    requirement.track.as_str(),
                    updated_at.as_str(),
                ],
            )?;
        }

        let desired_resources = requirements
            .iter()
            .map(|requirement| requirement.resource_name.as_str())
            .collect::<BTreeSet<_>>();
        let existing_resources =
            project_managed_resource_names_in_transaction(&transaction, project_id)?;
        for resource_name in existing_resources {
            if !desired_resources.contains(resource_name.as_str()) {
                transaction.execute(
                    "DELETE FROM project_managed_resources
                    WHERE project_id = ?1
                    AND resource_name = ?2",
                    params![project_id, resource_name.as_str()],
                )?;
            }
        }

        recalculate_managed_resource_usage_counts_in_transaction(&transaction)?;
        let records = project_managed_resources_in_transaction(&transaction, project_id)?;
        transaction.commit()?;

        Ok(records)
    }

    pub fn project_managed_resources(
        &self,
        project_id: &str,
    ) -> Result<Vec<ProjectManagedResourceRecord>, StateError> {
        project_managed_resources_in_connection(&self.connection, project_id)
    }

    pub fn projects_demanding_managed_resource_track(
        &self,
        resource_name: &str,
        track: &str,
    ) -> Result<Vec<ProjectRecord>, StateError> {
        validate_managed_resource_identity("name", resource_name)?;
        validate_concrete_track(track)?;
        let mut statement = self.connection.prepare(
            "SELECT projects.id, projects.path, projects.original_path, projects.primary_hostname, projects.config_path, projects.desired_php_track, projects.created_at, projects.updated_at, projects.project_slug, projects.serves_http, projects.proxy_port
            FROM projects
            INNER JOIN project_managed_resources
                ON project_managed_resources.project_id = projects.id
            WHERE project_managed_resources.resource_name = ?1
            AND project_managed_resources.track = ?2
            ORDER BY projects.project_slug",
        )?;
        let rows = statement.query_map(params![resource_name, track], project_from_row)?;
        let mut projects = Vec::new();

        for row in rows {
            projects.push(row?.into_record(&self.connection)?);
        }

        Ok(projects)
    }

    pub fn php_runtime_is_demanded(&self, runtime_key: &str) -> Result<bool, StateError> {
        validate_php_runtime_key(runtime_key)?;
        let mut statement = self.connection.prepare(
            "SELECT id, desired_php_track, desired_php_loaded_extensions_json
            FROM projects
            WHERE serves_http = 1
            AND proxy_port IS NULL
            AND desired_php_track IS NOT NULL
            AND NOT (source_project_id IS NOT NULL AND first_reconciled_at IS NULL)",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;

        for row in rows {
            let (project_id, track, loaded_extensions_json) = row?;
            let loaded_extensions =
                parse_runtime_extension_json(&project_id, "loaded", &loaded_extensions_json)?;
            if php_runtime_key(&track, &loaded_extensions)? == runtime_key {
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub fn record_managed_resource_track_desired(
        &mut self,
        resource_name: &str,
        track: &str,
        desired_state: ManagedResourceDesiredState,
    ) -> Result<ManagedResourceTrackRecord, StateError> {
        validate_managed_resource_identity("name", resource_name)?;
        validate_concrete_track(track)?;

        let updated_at = timestamp()?;
        self.connection.execute(
            "INSERT INTO managed_resource_tracks (
                resource_name,
                track,
                desired_state,
                removal_prune,
                removal_force,
                updated_at
            )
            VALUES (?1, ?2, ?3, 0, 0, ?4)
            ON CONFLICT(resource_name, track) DO UPDATE SET
                desired_state = excluded.desired_state,
                removal_prune = 0,
                removal_force = 0,
                updated_at = excluded.updated_at",
            params![resource_name, track, desired_state.as_str(), updated_at],
        )?;

        self.managed_resource_track(resource_name, track)
    }

    pub fn record_managed_resource_tracks_desired(
        &mut self,
        inputs: &[ManagedResourceTrackDesiredInput<'_>],
    ) -> Result<Vec<ManagedResourceTrackRecord>, StateError> {
        for input in inputs {
            validate_managed_resource_identity("name", input.resource_name)?;
            validate_concrete_track(input.track)?;
        }

        let updated_at = timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for input in inputs {
            upsert_managed_resource_track_desired_in_transaction(
                &transaction,
                input.resource_name,
                input.track,
                &updated_at,
            )?;
        }
        let records = inputs
            .iter()
            .map(|input| {
                managed_resource_track_in_connection(&transaction, input.resource_name, input.track)
            })
            .collect::<Result<Vec<_>, _>>()?;
        transaction.commit()?;

        Ok(records)
    }

    pub fn record_managed_resource_track_removal_intent(
        &mut self,
        resource_name: &str,
        track: &str,
        prune: bool,
        force: bool,
    ) -> Result<ManagedResourceTrackRecord, StateError> {
        validate_managed_resource_identity("name", resource_name)?;
        validate_concrete_track(track)?;

        let updated_at = timestamp()?;
        self.connection.execute(
            "INSERT INTO managed_resource_tracks (
                resource_name,
                track,
                desired_state,
                removal_prune,
                removal_force,
                updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(resource_name, track) DO UPDATE SET
                desired_state = excluded.desired_state,
                removal_prune = excluded.removal_prune,
                removal_force = excluded.removal_force,
                updated_at = excluded.updated_at",
            params![
                resource_name,
                track,
                ManagedResourceDesiredState::Removed.as_str(),
                prune,
                force,
                updated_at
            ],
        )?;

        self.managed_resource_track(resource_name, track)
    }

    pub fn record_managed_resource_tracks_removal_intent(
        &mut self,
        removals: &[ManagedResourceTrackRemovalInput<'_>],
    ) -> Result<Vec<ManagedResourceTrackRecord>, StateError> {
        for removal in removals {
            validate_managed_resource_identity("name", removal.resource_name)?;
            validate_concrete_track(removal.track)?;
        }

        let updated_at = timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for removal in removals {
            upsert_managed_resource_track_removal_intent_in_transaction(
                &transaction,
                removal,
                &updated_at,
            )?;
        }
        transaction.commit()?;

        removals
            .iter()
            .map(|removal| self.managed_resource_track(removal.resource_name, removal.track))
            .collect()
    }

    pub fn record_managed_resource_track_installed(
        &mut self,
        resource_name: &str,
        track: &str,
        installed_version: &str,
        current_artifact_path: &Utf8Path,
    ) -> Result<ManagedResourceTrackRecord, StateError> {
        validate_managed_resource_identity("name", resource_name)?;
        validate_concrete_track(track)?;
        validate_managed_resource_identity("artifact version", installed_version)?;

        let updated_at = timestamp()?;
        self.connection.execute(
            "INSERT INTO managed_resource_tracks (
                resource_name,
                track,
                desired_state,
                installed_version,
                current_artifact_path,
                updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(resource_name, track) DO UPDATE SET
                installed_version = excluded.installed_version,
                current_artifact_path = excluded.current_artifact_path,
                updated_at = excluded.updated_at",
            params![
                resource_name,
                track,
                ManagedResourceDesiredState::Installed.as_str(),
                installed_version,
                current_artifact_path.as_str(),
                updated_at,
            ],
        )?;

        self.managed_resource_track(resource_name, track)
    }

    pub fn record_managed_resource_tracks_desired_and_installed(
        &mut self,
        installs: &[ManagedResourceTrackInstallInput<'_>],
    ) -> Result<Vec<ManagedResourceTrackRecord>, StateError> {
        for install in installs {
            validate_managed_resource_identity("name", install.resource_name)?;
            validate_concrete_track(install.track)?;
            validate_managed_resource_identity("artifact version", install.installed_version)?;
        }

        let updated_at = timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for install in installs {
            upsert_managed_resource_track_desired_and_installed_in_transaction(
                &transaction,
                install,
                &updated_at,
            )?;
        }
        transaction.commit()?;

        installs
            .iter()
            .map(|install| self.managed_resource_track(install.resource_name, install.track))
            .collect()
    }

    pub fn record_managed_resource_track_env_context(
        &mut self,
        resource_name: &str,
        track: &str,
        env: &EnvContextValues,
    ) -> Result<ManagedResourceTrackRecord, StateError> {
        validate_managed_resource_identity("name", resource_name)?;
        validate_concrete_track(track)?;
        let context = format!("managed resource {resource_name:?} track {track:?}");
        let env_json = serialize_env_context(&context, env)?;
        let updated_at = timestamp()?;

        self.connection.execute(
            "INSERT INTO managed_resource_tracks (
                resource_name,
                track,
                desired_state,
                env_json,
                removal_prune,
                removal_force,
                updated_at
            )
            VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)
            ON CONFLICT(resource_name, track) DO UPDATE SET
                env_json = excluded.env_json,
                updated_at = excluded.updated_at",
            params![
                resource_name,
                track,
                ManagedResourceDesiredState::Installed.as_str(),
                env_json,
                updated_at,
            ],
        )?;

        self.managed_resource_track(resource_name, track)
    }

    pub fn managed_resource_tracks(&self) -> Result<Vec<ManagedResourceTrackRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT resource_name, track, desired_state, installed_version, current_artifact_path, env_json, usage_count, removal_prune, removal_force, updated_at
            FROM managed_resource_tracks
            ORDER BY resource_name, track",
        )?;
        let rows = statement.query_map([], managed_resource_track_from_row)?;
        let mut tracks = Vec::new();

        for row in rows {
            tracks.push(row?.into_record()?);
        }

        Ok(tracks)
    }

    pub fn replace_postgres_track_preload_libraries(
        &mut self,
        track: &str,
        libraries: &[String],
    ) -> Result<Vec<PostgresPreloadLibrary>, StateError> {
        validate_concrete_track(track)?;
        let libraries = libraries
            .iter()
            .map(|library| PostgresPreloadLibrary::from_name(track, library))
            .collect::<Result<BTreeSet<_>, _>>()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        transaction.execute(
            "DELETE FROM postgres_track_preload_libraries WHERE track = ?1",
            params![track],
        )?;
        for library in &libraries {
            transaction.execute(
                "INSERT INTO postgres_track_preload_libraries (track, library) VALUES (?1, ?2)",
                params![track, library.as_str()],
            )?;
        }
        transaction.commit()?;

        Ok(libraries.into_iter().collect())
    }

    pub fn postgres_track_preload_libraries(
        &self,
        track: &str,
    ) -> Result<Vec<PostgresPreloadLibrary>, StateError> {
        validate_concrete_track(track)?;
        let mut statement = self
            .connection
            .prepare("SELECT library FROM postgres_track_preload_libraries WHERE track = ?1")?;
        let rows = statement.query_map(params![track], |row| row.get::<_, String>(0))?;
        let mut libraries = BTreeSet::new();

        for row in rows {
            libraries.insert(PostgresPreloadLibrary::from_name(track, &row?)?);
        }

        Ok(libraries.into_iter().collect())
    }

    pub fn replace_project_resource_allocations(
        &mut self,
        project_id: &str,
        resource_name: &str,
        track: &str,
        allocations: &[ResourceAllocationInput],
    ) -> Result<Vec<ResourceAllocationRecord>, StateError> {
        validate_resource_allocation_group(resource_name, track, allocations)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project_exists_in_transaction(&transaction, project_id)?;
        let updated_at = timestamp()?;
        let existing_allocations = resource_allocations_for_project_resource_in_transaction(
            &transaction,
            project_id,
            resource_name,
        )?;
        let existing_by_name = existing_allocations
            .into_iter()
            .map(|allocation| (allocation.allocation_name.clone(), allocation))
            .collect::<BTreeMap<_, _>>();
        let desired_allocation_names = allocations
            .iter()
            .map(|allocation| allocation.allocation_name.as_str())
            .collect::<BTreeSet<_>>();

        for allocation in allocations {
            if let Some(existing) = existing_by_name.get(&allocation.allocation_name) {
                if existing.track != track {
                    // Moving back to a track reconnects to this Project's own object there. Any
                    // other owner of the name on the new track, active or retired, is a collision:
                    // two Project slugs and allocation names can generate the same name.
                    transaction.execute(
                        "DELETE FROM retired_resource_allocations
                        WHERE project_id = ?1
                        AND resource_name = ?2
                        AND track = ?3
                        AND generated_name = ?4",
                        params![
                            project_id,
                            resource_name,
                            track,
                            existing.generated_name.as_str(),
                        ],
                    )?;
                    if resource_allocation_generated_name_exists_in_transaction(
                        &transaction,
                        resource_name,
                        track,
                        &existing.generated_name,
                    )? {
                        return Err(StateError::ResourceAllocationGeneratedNameCollision {
                            resource: resource_name.to_string(),
                            track: track.to_string(),
                            generated: existing.generated_name.clone(),
                        });
                    }
                    // The object on the previous track stays in place, so keep a record of it
                    // for cleanup.
                    transaction.execute(
                        "INSERT INTO retired_resource_allocations (
                            project_id,
                            resource_name,
                            track,
                            generated_name,
                            retired_at
                        )
                        VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            project_id,
                            resource_name,
                            existing.track.as_str(),
                            existing.generated_name.as_str(),
                            updated_at.as_str(),
                        ],
                    )?;
                }
                let status = if existing.track == track
                    && existing.status == ResourceAllocationStatus::Ready
                {
                    ResourceAllocationStatus::Ready
                } else {
                    ResourceAllocationStatus::Desired
                };
                transaction.execute(
                    "UPDATE resource_allocations
                    SET track = ?1,
                        status = ?2,
                        updated_at = ?3
                    WHERE id = ?4",
                    params![
                        track,
                        status.as_str(),
                        updated_at.as_str(),
                        existing.id.as_str()
                    ],
                )?;
            } else {
                if resource_allocation_generated_name_exists_in_transaction(
                    &transaction,
                    resource_name,
                    track,
                    &allocation.generated_name,
                )? {
                    return Err(StateError::ResourceAllocationGeneratedNameCollision {
                        resource: resource_name.to_string(),
                        track: track.to_string(),
                        generated: allocation.generated_name.clone(),
                    });
                }

                let id = next_resource_allocation_id(&transaction)?;
                transaction.execute(
                    "INSERT INTO resource_allocations (
                        id,
                        project_id,
                        resource_name,
                        track,
                        allocation_name,
                        generated_name,
                        env_json,
                        status,
                        created_at,
                        updated_at
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', ?7, ?8, ?8)",
                    params![
                        id,
                        project_id,
                        resource_name,
                        track,
                        allocation.allocation_name.as_str(),
                        allocation.generated_name.as_str(),
                        ResourceAllocationStatus::Desired.as_str(),
                        updated_at.as_str(),
                    ],
                )?;
            }
        }

        for existing in existing_by_name.values() {
            if !desired_allocation_names.contains(existing.allocation_name.as_str())
                && existing.status != ResourceAllocationStatus::Inactive
            {
                transaction.execute(
                    "UPDATE resource_allocations
                    SET status = ?1,
                        updated_at = ?2
                    WHERE id = ?3",
                    params![
                        ResourceAllocationStatus::Inactive.as_str(),
                        updated_at.as_str(),
                        existing.id.as_str(),
                    ],
                )?;
            }
        }

        let records = resource_allocations_for_project_resource_in_transaction(
            &transaction,
            project_id,
            resource_name,
        )?
        .into_iter()
        .filter(|allocation| desired_allocation_names.contains(allocation.allocation_name.as_str()))
        .collect::<Vec<_>>();
        transaction.commit()?;

        Ok(records)
    }

    pub fn invalidate_project_resource_allocation_readiness(
        &mut self,
        project_id: &str,
        resource_name: &str,
        track: &str,
    ) -> Result<(), StateError> {
        validate_resource_allocation_identity("resource", resource_name)?;
        validate_concrete_track(track)?;
        let updated_at = timestamp()?;
        self.transaction(|transaction| {
            transaction.execute(
                "UPDATE resource_allocations SET status = ?1, updated_at = ?2
                 WHERE project_id = ?3 AND resource_name = ?4 AND track = ?5 AND status = ?6",
                params![
                    ResourceAllocationStatus::Desired.as_str(),
                    updated_at,
                    project_id,
                    resource_name,
                    track,
                    ResourceAllocationStatus::Ready.as_str(),
                ],
            )?;
            Ok(())
        })
    }

    pub fn mark_resource_allocation_ready(
        &mut self,
        project_id: &str,
        resource_name: &str,
        track: &str,
        allocation_name: &str,
        env: &EnvContextValues,
    ) -> Result<ResourceAllocationRecord, StateError> {
        validate_resource_allocation_identity("resource", resource_name)?;
        validate_concrete_track(track)?;
        validate_resource_allocation_name(allocation_name)?;
        let context = format!(
            "resource allocation {project_id:?}/{resource_name:?}/{track:?}/{allocation_name:?}"
        );
        let env_json = serialize_env_context(&context, env)?;
        let updated_at = timestamp()?;
        let updated = self.connection.execute(
            "UPDATE resource_allocations
            SET status = ?1,
                env_json = ?2,
                updated_at = ?3
            WHERE project_id = ?4
            AND resource_name = ?5
            AND track = ?6
            AND allocation_name = ?7
            AND status = ?8",
            params![
                ResourceAllocationStatus::Ready.as_str(),
                env_json,
                updated_at,
                project_id,
                resource_name,
                track,
                allocation_name,
                ResourceAllocationStatus::Desired.as_str(),
            ],
        )?;
        if updated == 0 {
            resource_allocation_by_key(
                &self.connection,
                project_id,
                resource_name,
                allocation_name,
            )?;
            return Err(StateError::ResourceAllocationNotDesired {
                project_id: project_id.to_string(),
                resource: resource_name.to_string(),
                track: track.to_string(),
                allocation: allocation_name.to_string(),
            });
        }

        resource_allocation_by_key(&self.connection, project_id, resource_name, allocation_name)
    }

    pub fn record_resource_allocation_env_context(
        &mut self,
        project_id: &str,
        resource_name: &str,
        track: &str,
        allocation_name: &str,
        env: &EnvContextValues,
    ) -> Result<ResourceAllocationRecord, StateError> {
        validate_resource_allocation_identity("resource", resource_name)?;
        validate_concrete_track(track)?;
        validate_resource_allocation_name(allocation_name)?;
        let context = format!(
            "resource allocation {project_id:?}/{resource_name:?}/{track:?}/{allocation_name:?}"
        );
        let env_json = serialize_env_context(&context, env)?;
        let updated_at = timestamp()?;
        let updated = self.connection.execute(
            "UPDATE resource_allocations
            SET env_json = ?1,
                updated_at = ?2
            WHERE project_id = ?3
            AND resource_name = ?4
            AND track = ?5
            AND allocation_name = ?6
            AND status = ?7",
            params![
                env_json,
                updated_at,
                project_id,
                resource_name,
                track,
                allocation_name,
                ResourceAllocationStatus::Ready.as_str(),
            ],
        )?;
        if updated == 0 {
            resource_allocation_by_key(
                &self.connection,
                project_id,
                resource_name,
                allocation_name,
            )?;
            return Err(StateError::ResourceAllocationNotDesired {
                project_id: project_id.to_string(),
                resource: resource_name.to_string(),
                track: track.to_string(),
                allocation: allocation_name.to_string(),
            });
        }

        resource_allocation_by_key(&self.connection, project_id, resource_name, allocation_name)
    }

    pub fn resource_allocations(
        &self,
        project_id: &str,
        resource_name: &str,
    ) -> Result<Vec<ResourceAllocationRecord>, StateError> {
        resource_allocations_for_project_resource_in_connection(
            &self.connection,
            project_id,
            resource_name,
        )
    }

    pub fn retired_resource_allocations(
        &self,
        project_id: &str,
    ) -> Result<Vec<RetiredResourceAllocationRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT resource_name, track, generated_name
            FROM retired_resource_allocations
            WHERE project_id = ?1
            ORDER BY resource_name, track, generated_name",
        )?;
        let rows = statement.query_map(params![project_id], |row| {
            Ok(RetiredResourceAllocationRecord {
                resource_name: row.get(0)?,
                track: row.get(1)?,
                generated_name: row.get(2)?,
            })
        })?;

        rows.map(|row| Ok(row?)).collect()
    }

    pub fn project_env_context(
        &self,
        project_id: &str,
    ) -> Result<ProjectEnvStateContext, StateError> {
        let project =
            self.project_by_id(project_id)?
                .ok_or_else(|| StateError::ProjectNotFound {
                    target: project_id.to_string(),
                })?;
        let requirements = self.project_managed_resources(project_id)?;
        let mut resources = BTreeMap::new();

        for requirement in requirements {
            let track =
                self.managed_resource_track(&requirement.resource_name, &requirement.track)?;
            let allocations = ready_allocation_env_contexts(
                &self.connection,
                project_id,
                &requirement.resource_name,
                &requirement.track,
            )?;

            resources.insert(
                requirement.resource_name,
                ProjectEnvResourceContext {
                    track: requirement.track,
                    values: track.env,
                    allocations,
                },
            );
        }

        Ok(ProjectEnvStateContext {
            project_id: project.id,
            primary_hostname: project.primary_hostname,
            resources,
        })
    }

    pub fn record_project_env_observed_snapshot(
        &mut self,
        project_id: &str,
        status: ProjectEnvObservedStatus,
        message: Option<&str>,
        warnings: &[ProjectEnvObservedWarningInput],
    ) -> Result<ProjectEnvObservedStateRecord, StateError> {
        validate_project_env_observed_warnings(warnings)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project_exists_in_transaction(&transaction, project_id)?;
        record_project_env_observed_snapshot_in_transaction(
            &transaction,
            project_id,
            status,
            message,
            warnings,
        )?;
        transaction.commit()?;

        self.project_env_observed_state(project_id)?
            .ok_or_else(|| StateError::ProjectNotFound {
                target: project_id.to_string(),
            })
    }

    pub fn project_env_observed_state(
        &self,
        project_id: &str,
    ) -> Result<Option<ProjectEnvObservedStateRecord>, StateError> {
        let row = self
            .connection
            .query_row(
                "SELECT subject_id, status, message, observed_at
                FROM observed_states
                WHERE subject_kind = ?1
                AND subject_id = ?2",
                params![PROJECT_ENV_OBSERVED_SUBJECT_KIND, project_id],
                project_env_observed_state_from_row,
            )
            .optional()?;

        match row {
            Some(row) => row.into_record(&self.connection).map(Some),
            None => Ok(None),
        }
    }

    pub fn project_env_observed_warnings(
        &self,
        project_id: &str,
    ) -> Result<Vec<ProjectEnvObservedWarningRecord>, StateError> {
        project_env_observed_warnings_in_connection(&self.connection, project_id)
    }

    pub fn worktree_discovery_observations(
        &self,
    ) -> Result<Vec<WorktreeDiscoveryObservation>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT projects.id, projects.project_slug, projects.primary_hostname, observations.status,
                observations.message, observations.observed_at
            FROM observed_states AS observations
            JOIN projects ON projects.id = observations.subject_id
            WHERE observations.subject_kind = ?1
            ORDER BY projects.project_slug, projects.id",
        )?;
        let mut rows = statement.query(params![WORKTREE_DISCOVERY_SUBJECT_KIND])?;
        let mut observations = Vec::new();
        while let Some(row) = rows.next()? {
            let source_project_id: String = row.get(0)?;
            let invalid = || StateError::InvalidWorktreeDiscovery {
                project_id: source_project_id.clone(),
            };
            let status = match row.get::<_, String>(3)?.as_str() {
                "partial" => WorktreeDiscoveryStatus::Partial,
                "blocked" => WorktreeDiscoveryStatus::Blocked,
                _ => return Err(invalid()),
            };
            let message: WorktreeDiscoveryMessage =
                serde_json::from_str(&row.get::<_, String>(4)?).map_err(|_| invalid())?;
            let hostname: String = row.get(2)?;
            observations.push(WorktreeDiscoveryObservation {
                source_project_id,
                slug: row.get(1)?,
                hostname: (!is_internal_project_hostname(&hostname)).then_some(hostname),
                checkout: message.checkout,
                status,
                issues: message.issues,
                observed_at: row.get(5)?,
            });
        }
        Ok(observations)
    }

    /// Records a changed discovery result while its source is still linked.
    pub fn record_worktree_discovery(
        &mut self,
        source_project_id: &str,
        checkout: &Utf8Path,
        status: WorktreeDiscoveryStatus,
        issues: Vec<WorktreeDiscoveryIssue>,
    ) -> Result<bool, StateError> {
        let observed_at = timestamp()?;
        let message = serde_json::to_string(&WorktreeDiscoveryMessage {
            checkout: checkout.to_owned(),
            issues: issues
                .into_iter()
                .map(|issue| WorktreeDiscoveryIssueRecord {
                    issue,
                    observed_at: observed_at.clone(),
                })
                .collect(),
        })
        .map_err(|_| StateError::InvalidWorktreeDiscovery {
            project_id: source_project_id.to_owned(),
        })?;
        let recorded = self.connection.execute(
            "INSERT INTO observed_states (subject_kind, subject_id, status, message, observed_at)
            SELECT ?1, id, ?3, ?4, ?5 FROM projects WHERE id = ?2 AND source_project_id IS NULL
            ON CONFLICT(subject_kind, subject_id) DO UPDATE SET
                status = excluded.status,
                message = excluded.message,
                observed_at = excluded.observed_at",
            params![
                WORKTREE_DISCOVERY_SUBJECT_KIND,
                source_project_id,
                status.as_str(),
                message,
                observed_at,
            ],
        )?;
        Ok(recorded != 0)
    }

    pub fn clear_worktree_discovery(&mut self, source_project_id: &str) -> Result<(), StateError> {
        self.connection.execute(
            "DELETE FROM observed_states WHERE subject_kind = ?1 AND subject_id = ?2",
            params![WORKTREE_DISCOVERY_SUBJECT_KIND, source_project_id],
        )?;
        Ok(())
    }

    pub fn record_runtime_observed_snapshot(
        &mut self,
        subject: RuntimeSubject,
        status: RuntimeObservedStatus,
        message: Option<&str>,
    ) -> Result<RuntimeObservedStateRecord, StateError> {
        let subject_kind = subject.subject_kind();
        let subject_id = subject.subject_id()?;
        let observed_at = timestamp()?;
        self.connection.execute(
            "INSERT INTO observed_states (
                subject_kind,
                subject_id,
                status,
                message,
                observed_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(subject_kind, subject_id) DO UPDATE SET
                status = excluded.status,
                message = excluded.message,
                observed_at = excluded.observed_at",
            params![
                subject_kind,
                subject_id.as_str(),
                status.as_str(),
                message,
                observed_at.as_str(),
            ],
        )?;

        Ok(RuntimeObservedStateRecord {
            subject,
            status,
            message: message.map(str::to_string),
            observed_at,
        })
    }

    pub fn runtime_observed_states(&self) -> Result<Vec<RuntimeObservedStateRecord>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT subject_kind, subject_id, status, message, observed_at
            FROM observed_states
            WHERE subject_kind IN (?1, ?2)
            ORDER BY subject_kind, subject_id",
        )?;
        let rows = statement.query_map(
            params![
                RUNTIME_OBSERVED_SUBJECT_KIND,
                PHP_RUNTIME_WORKER_OBSERVED_SUBJECT_KIND,
            ],
            runtime_observed_state_from_row,
        )?;
        let mut states = Vec::new();

        for row in rows {
            states.push(row?.into_record()?);
        }

        Ok(states)
    }

    pub fn assign_port(
        &mut self,
        request: PortRequest,
        mut is_available: impl FnMut(u16) -> bool,
    ) -> Result<PortAssignment, StateError> {
        let identity = request.owner.identity()?;
        let request_name = identity.display_name();
        let candidates = request.candidates();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some(existing) = port_assignment_in_transaction(&transaction, &identity)? {
            transaction.commit()?;

            return Ok(existing);
        }

        let assigned_ports = assigned_port_numbers_except_in_transaction(&transaction, &identity)?;

        for candidate in candidates.iter().copied() {
            if assigned_ports.contains(&candidate) || !is_available(candidate) {
                continue;
            }

            let updated_at = timestamp()?;
            upsert_port_in_transaction(&transaction, &identity, candidate, &updated_at)?;
            transaction.commit()?;

            return Ok(PortAssignment {
                owner: request.owner,
                port: candidate,
                updated_at,
            });
        }

        Err(StateError::NoAvailablePort {
            name: request_name,
            preferred_port: request.preferred_port,
            fallback_start: request.fallback_start,
            fallback_end: request.fallback_end,
            attempts: candidates.len(),
        })
    }

    /// Moves `request`'s owner to `port` in one transaction, unless another owner holds it.
    pub fn move_port(
        &mut self,
        request: PortRequest,
        port: u16,
    ) -> Result<PortAssignment, StateError> {
        let identity = request.owner.identity()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if assigned_port_numbers_except_in_transaction(&transaction, &identity)?.contains(&port) {
            return Err(StateError::NoAvailablePort {
                name: identity.display_name(),
                preferred_port: port,
                fallback_start: port,
                fallback_end: port,
                attempts: 1,
            });
        }
        let updated_at = timestamp()?;
        upsert_port_in_transaction(&transaction, &identity, port, &updated_at)?;
        transaction.commit()?;

        Ok(PortAssignment {
            owner: request.owner,
            port,
            updated_at,
        })
    }

    pub fn assign_php_worker_port(
        &mut self,
        php_runtime_key: impl Into<String>,
        mut is_available: impl FnMut(u16) -> bool,
    ) -> Result<PortAssignment, StateError> {
        let php_runtime_key = php_runtime_key.into();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut assigned_ports = assigned_port_numbers_in_transaction(&transaction)?;
        let assignment = assign_port_in_transaction(
            &transaction,
            PortRequest::php_worker(
                php_runtime_key.clone(),
                RUNTIME_PORT_FALLBACK_START,
                RUNTIME_PORT_FALLBACK_START,
                RUNTIME_PORT_FALLBACK_END,
            ),
            &mut assigned_ports,
            &mut is_available,
        )?;
        transaction.commit()?;

        Ok(assignment)
    }

    pub fn release_port(&mut self, owner: PortOwner) -> Result<bool, StateError> {
        let identity = owner.identity()?;
        let deleted = if identity.uses_resource_ports_table() {
            self.connection.execute(
                "DELETE FROM resource_ports
                WHERE resource_name = ?1
                AND track = ?2
                AND port_name = ?3",
                params![
                    identity.owner_id.as_str(),
                    identity.owner_track.as_str(),
                    identity.owner_port.as_str(),
                ],
            )?
        } else {
            self.connection.execute(
                "DELETE FROM ports
                WHERE owner_kind = ?1
                AND owner_id = ?2
                AND owner_track = ?3",
                params![
                    identity.owner_kind,
                    identity.owner_id.as_str(),
                    identity.owner_track.as_str(),
                ],
            )?
        };

        Ok(deleted > 0)
    }

    pub fn assigned_ports(&self) -> Result<Vec<PortAssignment>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT
                owner_kind,
                owner_id,
                owner_track,
                CASE owner_kind WHEN 'resource' THEN 'default' ELSE '' END AS owner_port,
                port,
                updated_at
            FROM ports
            UNION ALL
            SELECT
                'resource' AS owner_kind,
                resource_name AS owner_id,
                track AS owner_track,
                port_name AS owner_port,
                port,
                updated_at
            FROM resource_ports
            ORDER BY owner_kind, owner_id, owner_track, owner_port",
        )?;
        let rows = statement.query_map([], port_assignment_from_row)?;
        let mut assignments = Vec::new();

        for row in rows {
            assignments.push(row?.into_assignment()?);
        }

        Ok(assignments)
    }

    pub fn project_config_watches(&self) -> Result<Vec<ProjectConfigWatch>, StateError> {
        let mut statement = self
            .connection
            .prepare("SELECT id, path, source_project_id IS NOT NULL FROM projects ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok(ProjectConfigWatch {
                project_id: row.get(0)?,
                project_path: Utf8PathBuf::from(row.get::<_, String>(1)?),
                discovered: row.get(2)?,
            })
        })?;
        let mut watches = Vec::new();

        for row in rows {
            watches.push(row?);
        }

        Ok(watches)
    }

    pub(crate) fn transaction<T>(
        &mut self,
        operation: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, StateError> {
        let transaction = self.connection.transaction()?;
        let output = operation(&transaction)?;
        transaction.commit()?;

        Ok(output)
    }

    pub(crate) fn query_i64(&self, sql: &str) -> Result<i64, StateError> {
        Ok(self.connection.query_row(sql, [], |row| row.get(0))?)
    }

    fn pragma_bool(&self, pragma: &str) -> Result<bool, StateError> {
        Ok(self.pragma_i64(pragma)? == 1)
    }

    fn pragma_i64(&self, pragma: &str) -> Result<i64, StateError> {
        Ok(self
            .connection
            .pragma_query_value(None, pragma, |row| row.get(0))?)
    }

    fn pragma_string(&self, pragma: &str) -> Result<String, StateError> {
        Ok(self
            .connection
            .pragma_query_value(None, pragma, |row| row.get(0))?)
    }

    fn applied_migration_names(&self) -> Result<Vec<String>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT printf('%03d:%s', version, name) FROM pv_migrations ORDER BY version",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut migrations = Vec::new();

        for row in rows {
            migrations.push(row?);
        }

        Ok(migrations)
    }

    fn table_names(&self) -> Result<Vec<String>, StateError> {
        let mut statement = self.connection.prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut tables = Vec::new();

        for row in rows {
            tables.push(row?);
        }

        Ok(tables)
    }

    pub fn managed_resource_track(
        &self,
        resource_name: &str,
        track: &str,
    ) -> Result<ManagedResourceTrackRecord, StateError> {
        managed_resource_track_in_connection(&self.connection, resource_name, track)
    }
}

fn managed_resource_track_in_connection(
    connection: &Connection,
    resource_name: &str,
    track: &str,
) -> Result<ManagedResourceTrackRecord, StateError> {
    let mut statement = connection.prepare(
        "SELECT resource_name, track, desired_state, installed_version, current_artifact_path, env_json, usage_count, removal_prune, removal_force, updated_at
        FROM managed_resource_tracks
        WHERE resource_name = ?1 AND track = ?2",
    )?;
    let row = statement.query_row(
        params![resource_name, track],
        managed_resource_track_from_row,
    )?;

    row.into_record()
}

struct ProjectPhpRuntimeDatabaseValues {
    track: Option<String>,
    requested_extensions_json: String,
    loaded_extensions_json: String,
    ignored_extensions_json: String,
}

fn project_php_runtime_database_values(
    runtime: Option<&ProjectPhpRuntimeInput>,
) -> Result<ProjectPhpRuntimeDatabaseValues, StateError> {
    match runtime {
        Some(runtime) => {
            validate_project_php_track(&runtime.track)?;

            Ok(ProjectPhpRuntimeDatabaseValues {
                track: Some(runtime.track.clone()),
                requested_extensions_json: user_extension_json(&runtime.requested_extensions)?,
                loaded_extensions_json: runtime_extension_json(&runtime.loaded_extensions)?,
                ignored_extensions_json: user_extension_json(&runtime.ignored_extensions)?,
            })
        }
        None => Ok(ProjectPhpRuntimeDatabaseValues {
            track: None,
            requested_extensions_json: "[]".to_string(),
            loaded_extensions_json: "[]".to_string(),
            ignored_extensions_json: "[]".to_string(),
        }),
    }
}

fn replace_project_php_runtime_in_connection(
    connection: &Connection,
    project_id: &str,
    runtime: &ProjectPhpRuntimeDatabaseValues,
) -> Result<(), StateError> {
    let updated_at = timestamp()?;
    let updated = connection.execute(
        "UPDATE projects
        SET desired_php_track = ?2,
            desired_php_requested_extensions_json = ?3,
            desired_php_loaded_extensions_json = ?4,
            desired_php_ignored_extensions_json = ?5,
            updated_at = ?6
        WHERE id = ?1",
        params![
            project_id,
            runtime.track.as_deref(),
            runtime.requested_extensions_json.as_str(),
            runtime.loaded_extensions_json.as_str(),
            runtime.ignored_extensions_json.as_str(),
            updated_at,
        ],
    )?;
    if updated == 0 {
        return Err(StateError::ProjectNotFound {
            target: project_id.to_string(),
        });
    }

    Ok(())
}

fn record_project_env_observed_snapshot_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
    status: ProjectEnvObservedStatus,
    message: Option<&str>,
    warnings: &[ProjectEnvObservedWarningInput],
) -> Result<(), StateError> {
    let observed_at = timestamp()?;
    transaction.execute(
        "INSERT INTO observed_states (
            subject_kind,
            subject_id,
            status,
            message,
            observed_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5)
        ON CONFLICT(subject_kind, subject_id) DO UPDATE SET
            status = excluded.status,
            message = excluded.message,
            observed_at = excluded.observed_at",
        params![
            PROJECT_ENV_OBSERVED_SUBJECT_KIND,
            project_id,
            status.as_str(),
            message,
            observed_at,
        ],
    )?;
    transaction.execute(
        "DELETE FROM project_env_observed_warnings WHERE project_id = ?1",
        params![project_id],
    )?;

    for warning in warnings {
        transaction.execute(
            "INSERT INTO project_env_observed_warnings (
                project_id,
                warning_kind,
                message,
                observed_at
            )
            VALUES (?1, ?2, ?3, ?4)",
            params![
                project_id,
                warning.kind.as_str(),
                warning.message.as_str(),
                observed_at.as_str(),
            ],
        )?;
    }

    Ok(())
}

impl ManagedResourceDesiredState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Removed => "removed",
        }
    }

    fn from_database(desired_state: String) -> Result<Self, StateError> {
        match desired_state.as_str() {
            "installed" => Ok(Self::Installed),
            "removed" => Ok(Self::Removed),
            _ => Err(StateError::UnknownManagedResourceDesiredState { desired_state }),
        }
    }
}

impl PortRequest {
    pub fn dns(preferred_port: u16, fallback_start: u16, fallback_end: u16) -> Self {
        Self::new(PortOwner::Dns, preferred_port, fallback_start, fallback_end)
    }

    pub fn pv_dns() -> Self {
        Self::dns(
            DNS_PREFERRED_PORT,
            RUNTIME_PORT_FALLBACK_START,
            RUNTIME_PORT_FALLBACK_END,
        )
    }

    pub fn php_worker(
        php_runtime_key: impl Into<String>,
        preferred_port: u16,
        fallback_start: u16,
        fallback_end: u16,
    ) -> Self {
        Self::new(
            PortOwner::PhpWorker {
                php_runtime_key: php_runtime_key.into(),
            },
            preferred_port,
            fallback_start,
            fallback_end,
        )
    }

    pub fn resource(
        name: impl Into<String>,
        track: impl Into<String>,
        preferred_port: u16,
        fallback_start: u16,
        fallback_end: u16,
    ) -> Self {
        Self::resource_port(
            name,
            track,
            "default",
            preferred_port,
            fallback_start,
            fallback_end,
        )
    }

    pub fn resource_port(
        name: impl Into<String>,
        track: impl Into<String>,
        port: impl Into<String>,
        preferred_port: u16,
        fallback_start: u16,
        fallback_end: u16,
    ) -> Self {
        Self::new(
            PortOwner::Resource {
                name: name.into(),
                track: track.into(),
                port: port.into(),
            },
            preferred_port,
            fallback_start,
            fallback_end,
        )
    }

    pub fn new(
        owner: PortOwner,
        preferred_port: u16,
        fallback_start: u16,
        fallback_end: u16,
    ) -> Self {
        Self {
            owner,
            preferred_port,
            fallback_start,
            fallback_end,
        }
    }

    pub fn name(&self) -> String {
        self.owner.display_name()
    }

    /// The ports to try, in order: the preferred port, then the fallback range.
    pub fn candidates(&self) -> Vec<u16> {
        let mut candidates = vec![self.preferred_port];

        for port in self.fallback_start..=self.fallback_end {
            if port != self.preferred_port {
                candidates.push(port);
            }
        }

        candidates
    }
}

impl PortOwner {
    fn identity(&self) -> Result<PortIdentity, StateError> {
        match self {
            Self::Dns => Ok(PortIdentity {
                owner_kind: "dns",
                owner_id: "dns".to_string(),
                owner_track: String::new(),
                owner_port: String::new(),
            }),
            Self::PhpWorker { php_runtime_key } => {
                validate_php_runtime_key(php_runtime_key)?;

                Ok(PortIdentity {
                    owner_kind: "php_worker",
                    owner_id: "php".to_string(),
                    owner_track: php_runtime_key.clone(),
                    owner_port: String::new(),
                })
            }
            Self::Resource { name, track, port } => {
                validate_managed_resource_identity("name", name)?;
                validate_concrete_track(track)?;
                validate_managed_resource_identity("port", port)?;

                Ok(PortIdentity {
                    owner_kind: "resource",
                    owner_id: name.clone(),
                    owner_track: track.clone(),
                    owner_port: port.clone(),
                })
            }
        }
    }

    fn from_database(
        owner_kind: String,
        owner_id: String,
        owner_track: String,
        owner_port: String,
    ) -> Result<Self, StateError> {
        match owner_kind.as_str() {
            "dns" if owner_id == "dns" && owner_track.is_empty() && owner_port.is_empty() => {
                Ok(Self::Dns)
            }
            "dns" => Err(StateError::InvalidPortOwner {
                owner: describe_port_identity(&owner_kind, &owner_id, &owner_track, &owner_port),
                reason: "dns ports must use owner id `dns` with empty owner track and port",
            }),
            "php_worker"
                if owner_id == "php" && !owner_track.is_empty() && owner_port.is_empty() =>
            {
                let owner = Self::PhpWorker {
                    php_runtime_key: owner_track,
                };
                owner.identity()?;

                Ok(owner)
            }
            "php_worker" => Err(StateError::InvalidPortOwner {
                owner: describe_port_identity(&owner_kind, &owner_id, &owner_track, &owner_port),
                reason: "php worker ports must use owner id `php`, include a php runtime key, and use an empty owner port",
            }),
            "resource"
                if !owner_id.is_empty() && !owner_track.is_empty() && !owner_port.is_empty() =>
            {
                let owner = Self::Resource {
                    name: owner_id,
                    track: owner_track,
                    port: owner_port,
                };
                owner.identity()?;

                Ok(owner)
            }
            "resource" => Err(StateError::InvalidPortOwner {
                owner: describe_port_identity(&owner_kind, &owner_id, &owner_track, &owner_port),
                reason: "resource ports must include a resource name, track, and port",
            }),
            _ => Err(StateError::UnknownPortOwnerKind { owner_kind }),
        }
    }

    fn display_name(&self) -> String {
        match self {
            Self::Dns => "dns".to_string(),
            Self::PhpWorker { php_runtime_key } => {
                format!("php worker {php_runtime_key:?}")
            }
            Self::Resource { name, track, port } => {
                format!("resource {name:?} track {track:?} port {port:?}")
            }
        }
    }
}

impl PortAssignmentRow {
    fn into_assignment(self) -> Result<PortAssignment, StateError> {
        let owner = PortOwner::from_database(
            self.owner_kind,
            self.owner_id,
            self.owner_track,
            self.owner_port,
        )?;

        Ok(PortAssignment {
            owner,
            port: self.port,
            updated_at: self.updated_at,
        })
    }
}

impl ManagedResourceTrackRow {
    fn into_record(self) -> Result<ManagedResourceTrackRecord, StateError> {
        validate_managed_resource_identity("name", &self.resource_name)?;
        validate_managed_resource_identity("track", &self.track)?;
        if let Some(installed_version) = &self.installed_version {
            validate_managed_resource_identity("artifact version", installed_version)?;
        }
        let context = format!(
            "managed resource {:?} track {:?}",
            self.resource_name, self.track
        );

        Ok(ManagedResourceTrackRecord {
            resource_name: self.resource_name,
            track: self.track,
            desired_state: ManagedResourceDesiredState::from_database(self.desired_state)?,
            installed_version: self.installed_version,
            current_artifact_path: self.current_artifact_path.map(Utf8PathBuf::from),
            env: parse_env_context(&context, &self.env_json)?,
            usage_count: self.usage_count,
            removal_prune: self.removal_prune,
            removal_force: self.removal_force,
            updated_at: self.updated_at,
        })
    }
}

impl ProjectManagedResourceRow {
    fn into_record(self) -> Result<ProjectManagedResourceRecord, StateError> {
        validate_managed_resource_identity("name", &self.resource_name)?;
        validate_managed_resource_identity("track", &self.track)?;

        Ok(ProjectManagedResourceRecord {
            project_id: self.project_id,
            resource_name: self.resource_name,
            track: self.track,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

impl ResourceAllocationStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Desired => "desired",
            Self::Ready => "ready",
            Self::Inactive => "inactive",
            Self::Failed => "failed",
        }
    }

    fn from_database(status: String) -> Result<Self, StateError> {
        match status.as_str() {
            "desired" => Ok(Self::Desired),
            "ready" => Ok(Self::Ready),
            "inactive" => Ok(Self::Inactive),
            "failed" => Ok(Self::Failed),
            _ => Err(StateError::UnknownResourceAllocationStatus { status }),
        }
    }
}

impl ResourceAllocationRow {
    fn into_record(self) -> Result<ResourceAllocationRecord, StateError> {
        validate_resource_allocation_identity("resource", &self.resource_name)?;
        validate_concrete_track(&self.track)?;
        validate_resource_allocation_name(&self.allocation_name)?;
        validate_resource_allocation_identity("generated name", &self.generated_name)?;
        let context = format!(
            "resource allocation {:?}/{:?}/{:?}",
            self.project_id, self.resource_name, self.allocation_name
        );

        Ok(ResourceAllocationRecord {
            id: self.id,
            project_id: self.project_id,
            resource_name: self.resource_name,
            track: self.track,
            allocation_name: self.allocation_name,
            generated_name: self.generated_name,
            env: parse_env_context(&context, &self.env_json)?,
            status: ResourceAllocationStatus::from_database(self.status)?,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

impl ProjectEnvObservedStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Rendered => "rendered",
            Self::Warning => "warning",
            Self::Failed => "failed",
        }
    }

    fn from_database(status: String) -> Result<Self, StateError> {
        match status.as_str() {
            "pending" => Ok(Self::Pending),
            "rendered" => Ok(Self::Rendered),
            "warning" => Ok(Self::Warning),
            "failed" => Ok(Self::Failed),
            _ => Err(StateError::UnknownProjectEnvObservedStatus { status }),
        }
    }
}

impl ProjectEnvObservedStateRow {
    fn into_record(
        self,
        connection: &Connection,
    ) -> Result<ProjectEnvObservedStateRecord, StateError> {
        let warnings = project_env_observed_warnings_in_connection(connection, &self.project_id)?;

        Ok(ProjectEnvObservedStateRecord {
            project_id: self.project_id,
            status: ProjectEnvObservedStatus::from_database(self.status)?,
            message: self.message,
            observed_at: self.observed_at,
            warnings,
        })
    }
}

impl ProjectEnvObservedWarningRow {
    fn into_record(self) -> Result<ProjectEnvObservedWarningRecord, StateError> {
        validate_project_env_observed_warning_component("kind", &self.kind)?;
        validate_project_env_observed_warning_component("message", &self.message)?;

        Ok(ProjectEnvObservedWarningRecord {
            project_id: self.project_id,
            kind: self.kind,
            message: self.message,
            observed_at: self.observed_at,
        })
    }
}

impl RuntimeSubject {
    fn subject_kind(&self) -> &'static str {
        match self {
            Self::PhpRuntimeWorker { .. } => PHP_RUNTIME_WORKER_OBSERVED_SUBJECT_KIND,
            Self::Gateway | Self::PhpWorker { .. } | Self::Resource { .. } => {
                RUNTIME_OBSERVED_SUBJECT_KIND
            }
        }
    }

    fn subject_id(&self) -> Result<String, StateError> {
        match self {
            Self::Gateway => Ok("gateway".to_string()),
            Self::PhpWorker { php_track } => {
                validate_runtime_php_track(php_track)?;

                Ok(format!("php_worker:{php_track}"))
            }
            Self::PhpRuntimeWorker { php_runtime_key } => {
                validate_php_runtime_key(php_runtime_key)?;

                Ok(php_runtime_key.clone())
            }
            Self::Resource { name, track } => {
                validate_managed_resource_identity("name", name)?;
                validate_concrete_track(track)?;

                Ok(format!("resource:{name}:{track}"))
            }
        }
    }

    fn from_database(subject_kind: String, subject_id: String) -> Result<Self, StateError> {
        match subject_kind.as_str() {
            RUNTIME_OBSERVED_SUBJECT_KIND => Self::from_runtime_subject_id(subject_id),
            PHP_RUNTIME_WORKER_OBSERVED_SUBJECT_KIND => {
                validate_php_runtime_key(&subject_id)?;

                Ok(Self::PhpRuntimeWorker {
                    php_runtime_key: subject_id,
                })
            }
            _ => Err(StateError::InvalidRuntimeSubject {
                kind: "subject_kind",
                value: subject_kind,
            }),
        }
    }

    fn from_runtime_subject_id(subject_id: String) -> Result<Self, StateError> {
        if subject_id == "gateway" {
            return Ok(Self::Gateway);
        }

        if let Some(php_track) = subject_id.strip_prefix("php_worker:") {
            validate_runtime_php_track(php_track)?;

            return Ok(Self::PhpWorker {
                php_track: php_track.to_string(),
            });
        }

        if let Some(resource) = subject_id.strip_prefix("resource:")
            && let Some((name, track)) = resource.split_once(':')
        {
            validate_managed_resource_identity("name", name)?;
            validate_concrete_track(track)?;

            return Ok(Self::Resource {
                name: name.to_string(),
                track: track.to_string(),
            });
        }

        Err(StateError::InvalidRuntimeSubject {
            kind: "subject_id",
            value: subject_id,
        })
    }
}

impl RuntimeObservedStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    fn from_database(status: String) -> Result<Self, StateError> {
        match status.as_str() {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "degraded" => Ok(Self::Degraded),
            "failed" => Ok(Self::Failed),
            "stopped" => Ok(Self::Stopped),
            _ => Err(StateError::UnknownRuntimeObservedStatus { status }),
        }
    }
}

impl RuntimeObservedStateRow {
    fn into_record(self) -> Result<RuntimeObservedStateRecord, StateError> {
        Ok(RuntimeObservedStateRecord {
            subject: RuntimeSubject::from_database(self.subject_kind, self.subject_id)?,
            status: RuntimeObservedStatus::from_database(self.status)?,
            message: self.message,
            observed_at: self.observed_at,
        })
    }
}

impl ProjectRow {
    fn into_record(self, connection: &Connection) -> Result<ProjectRecord, StateError> {
        let php_runtime =
            project_php_runtime_for_project(connection, &self.id, self.desired_php_track.clone())?;
        let path = Utf8PathBuf::from(self.path);
        let original_path = self
            .original_path
            .map(Utf8PathBuf::from)
            .unwrap_or_else(|| path.clone());
        let config_path = self
            .config_path
            .map(Utf8PathBuf::from)
            .unwrap_or_else(|| path.join("pv.yml"));
        let slug = self
            .project_slug
            .ok_or_else(|| StateError::ProjectSlugMissing {
                project_id: self.id.clone(),
            })?;
        let mode = ProjectMode::from_database(self.serves_http)?;
        let primary_hostname = (!is_internal_project_hostname(&self.primary_hostname))
            .then_some(self.primary_hostname);

        Ok(ProjectRecord {
            id: self.id,
            slug,
            mode,
            proxy_port: self.proxy_port.filter(|_| mode == ProjectMode::Served),
            path,
            original_path,
            primary_hostname,
            config_path,
            desired_php_track: self.desired_php_track,
            php_runtime,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

impl PortIdentity {
    fn uses_resource_ports_table(&self) -> bool {
        self.owner_kind == "resource" && self.owner_port != "default"
    }

    fn display_name(&self) -> String {
        describe_port_identity(
            self.owner_kind,
            &self.owner_id,
            &self.owner_track,
            &self.owner_port,
        )
    }
}

fn project_by_path_in_transaction(
    transaction: &Transaction<'_>,
    path: &Utf8Path,
) -> Result<Option<ProjectRecord>, StateError> {
    let row = transaction
        .query_row(
            "SELECT id, path, original_path, primary_hostname, config_path, desired_php_track, created_at, updated_at, project_slug, serves_http, proxy_port
            FROM projects
            WHERE path = ?1",
            params![path.as_str()],
            project_from_row,
        )
        .optional()?;

    match row {
        Some(row) => row.into_record(transaction).map(Some),
        None => Ok(None),
    }
}

fn project_by_id_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
) -> Result<Option<ProjectRecord>, StateError> {
    let row = transaction
        .query_row(
            "SELECT id, path, original_path, primary_hostname, config_path, desired_php_track, created_at, updated_at, project_slug, serves_http, proxy_port
            FROM projects
            WHERE id = ?1",
            params![project_id],
            project_from_row,
        )
        .optional()?;

    match row {
        Some(row) => row.into_record(transaction).map(Some),
        None => Ok(None),
    }
}

fn ensure_project_exists_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
) -> Result<(), StateError> {
    let count = transaction.query_row(
        "SELECT COUNT(*) FROM projects WHERE id = ?1",
        params![project_id],
        |row| row.get::<_, i64>(0),
    )?;
    if count == 0 {
        return Err(StateError::ProjectNotFound {
            target: project_id.to_string(),
        });
    }

    Ok(())
}

fn validate_project_managed_resource_inputs(
    requirements: &[ProjectManagedResourceInput],
) -> Result<(), StateError> {
    let mut resource_names = BTreeSet::new();

    for requirement in requirements {
        validate_managed_resource_identity("name", &requirement.resource_name)?;
        validate_concrete_track(&requirement.track)?;
        if !resource_names.insert(requirement.resource_name.as_str()) {
            return Err(StateError::InvalidManagedResourceIdentity {
                kind: "name",
                value: requirement.resource_name.clone(),
            });
        }
    }

    Ok(())
}

fn upsert_managed_resource_track_desired_in_transaction(
    transaction: &Transaction<'_>,
    resource_name: &str,
    track: &str,
    updated_at: &str,
) -> Result<(), StateError> {
    transaction.execute(
        "INSERT INTO managed_resource_tracks (
            resource_name,
            track,
            desired_state,
            removal_prune,
            removal_force,
            updated_at
        )
        VALUES (?1, ?2, ?3, 0, 0, ?4)
        ON CONFLICT(resource_name, track) DO UPDATE SET
            desired_state = CASE
                WHEN managed_resource_tracks.desired_state = 'removed'
                THEN managed_resource_tracks.desired_state
                ELSE excluded.desired_state
            END,
            removal_prune = CASE
                WHEN managed_resource_tracks.desired_state = 'removed'
                THEN managed_resource_tracks.removal_prune
                ELSE 0
            END,
            removal_force = CASE
                WHEN managed_resource_tracks.desired_state = 'removed'
                THEN managed_resource_tracks.removal_force
                ELSE 0
            END,
            updated_at = excluded.updated_at",
        params![
            resource_name,
            track,
            ManagedResourceDesiredState::Installed.as_str(),
            updated_at,
        ],
    )?;

    Ok(())
}

fn upsert_managed_resource_track_desired_and_installed_in_transaction(
    transaction: &Transaction<'_>,
    install: &ManagedResourceTrackInstallInput<'_>,
    updated_at: &str,
) -> Result<(), StateError> {
    transaction.execute(
        "INSERT INTO managed_resource_tracks (
            resource_name,
            track,
            desired_state,
            installed_version,
            current_artifact_path,
            removal_prune,
            removal_force,
            updated_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, ?6)
        ON CONFLICT(resource_name, track) DO UPDATE SET
            desired_state = excluded.desired_state,
            installed_version = excluded.installed_version,
            current_artifact_path = excluded.current_artifact_path,
            removal_prune = 0,
            removal_force = 0,
            updated_at = excluded.updated_at",
        params![
            install.resource_name,
            install.track,
            ManagedResourceDesiredState::Installed.as_str(),
            install.installed_version,
            install.current_artifact_path.as_str(),
            updated_at,
        ],
    )?;

    Ok(())
}

fn upsert_managed_resource_track_removal_intent_in_transaction(
    transaction: &Transaction<'_>,
    removal: &ManagedResourceTrackRemovalInput<'_>,
    updated_at: &str,
) -> Result<(), StateError> {
    transaction.execute(
        "INSERT INTO managed_resource_tracks (
            resource_name,
            track,
            desired_state,
            removal_prune,
            removal_force,
            updated_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(resource_name, track) DO UPDATE SET
            desired_state = excluded.desired_state,
            removal_prune = excluded.removal_prune,
            removal_force = excluded.removal_force,
            updated_at = excluded.updated_at",
        params![
            removal.resource_name,
            removal.track,
            ManagedResourceDesiredState::Removed.as_str(),
            removal.prune,
            removal.force,
            updated_at
        ],
    )?;

    Ok(())
}

fn project_managed_resource_names_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
) -> Result<Vec<String>, StateError> {
    let mut statement = transaction.prepare(
        "SELECT resource_name
        FROM project_managed_resources
        WHERE project_id = ?1
        ORDER BY resource_name",
    )?;
    let rows = statement.query_map(params![project_id], |row| row.get::<_, String>(0))?;
    let mut resource_names = Vec::new();

    for row in rows {
        resource_names.push(row?);
    }

    Ok(resource_names)
}

fn project_managed_resources_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
) -> Result<Vec<ProjectManagedResourceRecord>, StateError> {
    project_managed_resources_in_connection(transaction, project_id)
}

fn project_managed_resources_in_connection(
    connection: &Connection,
    project_id: &str,
) -> Result<Vec<ProjectManagedResourceRecord>, StateError> {
    let mut statement = connection.prepare(
        "SELECT project_id, resource_name, track, created_at, updated_at
        FROM project_managed_resources
        WHERE project_id = ?1
        ORDER BY resource_name",
    )?;
    let rows = statement.query_map(params![project_id], project_managed_resource_from_row)?;
    let mut records = Vec::new();

    for row in rows {
        records.push(row?.into_record()?);
    }

    Ok(records)
}

fn recalculate_managed_resource_usage_counts_in_transaction(
    transaction: &Transaction<'_>,
) -> Result<(), StateError> {
    transaction.execute(
        "UPDATE managed_resource_tracks
        SET usage_count = (
            SELECT COUNT(*)
            FROM project_managed_resources
            WHERE project_managed_resources.resource_name = managed_resource_tracks.resource_name
            AND project_managed_resources.track = managed_resource_tracks.track
        )",
        [],
    )?;

    Ok(())
}

fn validate_resource_allocation_group(
    resource_name: &str,
    track: &str,
    allocations: &[ResourceAllocationInput],
) -> Result<(), StateError> {
    validate_resource_allocation_identity("resource", resource_name)?;
    validate_concrete_track(track)?;
    let mut allocation_names = BTreeSet::new();
    let mut generated_names = BTreeSet::new();

    for allocation in allocations {
        validate_resource_allocation_name(&allocation.allocation_name)?;
        validate_resource_allocation_identity("generated name", &allocation.generated_name)?;
        if !allocation_names.insert(allocation.allocation_name.as_str()) {
            return Err(StateError::InvalidResourceAllocationIdentity {
                kind: "allocation",
                value: allocation.allocation_name.clone(),
            });
        }
        if !generated_names.insert(allocation.generated_name.as_str()) {
            return Err(StateError::InvalidResourceAllocationIdentity {
                kind: "generated name",
                value: allocation.generated_name.clone(),
            });
        }
    }

    Ok(())
}

fn resource_allocations_for_project_resource_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
    resource_name: &str,
) -> Result<Vec<ResourceAllocationRecord>, StateError> {
    resource_allocations_for_project_resource_in_connection(transaction, project_id, resource_name)
}

fn resource_allocations_for_project_resource_in_connection(
    connection: &Connection,
    project_id: &str,
    resource_name: &str,
) -> Result<Vec<ResourceAllocationRecord>, StateError> {
    let mut statement = connection.prepare(
        "SELECT id, project_id, resource_name, track, allocation_name, generated_name, env_json, status, created_at, updated_at
        FROM resource_allocations
        WHERE project_id = ?1
        AND resource_name = ?2
        ORDER BY allocation_name",
    )?;
    let rows = statement.query_map(
        params![project_id, resource_name],
        resource_allocation_from_row,
    )?;
    let mut allocations = Vec::new();

    for row in rows {
        allocations.push(row?.into_record()?);
    }

    Ok(allocations)
}

fn ready_resource_allocations_for_project_resource_track_in_connection(
    connection: &Connection,
    project_id: &str,
    resource_name: &str,
    track: &str,
) -> Result<Vec<ResourceAllocationRecord>, StateError> {
    let mut statement = connection.prepare(
        "SELECT id, project_id, resource_name, track, allocation_name, generated_name, env_json, status, created_at, updated_at
        FROM resource_allocations
        WHERE project_id = ?1
        AND resource_name = ?2
        AND track = ?3
        AND status = ?4
        ORDER BY allocation_name",
    )?;
    let rows = statement.query_map(
        params![
            project_id,
            resource_name,
            track,
            ResourceAllocationStatus::Ready.as_str()
        ],
        resource_allocation_from_row,
    )?;
    let mut allocations = Vec::new();

    for row in rows {
        allocations.push(row?.into_record()?);
    }

    Ok(allocations)
}

fn resource_allocation_generated_name_exists_in_transaction(
    transaction: &Transaction<'_>,
    resource_name: &str,
    track: &str,
    generated_name: &str,
) -> Result<bool, StateError> {
    let exists = transaction.query_row(
        "SELECT EXISTS(
            SELECT 1
            FROM resource_allocations
            WHERE resource_name = ?1
            AND track = ?2
            AND generated_name = ?3
        ) OR EXISTS(
            SELECT 1
            FROM retired_resource_allocations
            WHERE resource_name = ?1
            AND track = ?2
            AND generated_name = ?3
        ) OR EXISTS(
            SELECT 1
            FROM pending_cleanups
            WHERE resource_name = ?1
            AND track = ?2
            AND generated_name = ?3
        )",
        params![resource_name, track, generated_name],
        |row| row.get::<_, bool>(0),
    )?;

    Ok(exists)
}

fn resource_allocation_by_key(
    connection: &Connection,
    project_id: &str,
    resource_name: &str,
    allocation_name: &str,
) -> Result<ResourceAllocationRecord, StateError> {
    let row = connection
        .query_row(
            "SELECT id, project_id, resource_name, track, allocation_name, generated_name, env_json, status, created_at, updated_at
            FROM resource_allocations
            WHERE project_id = ?1
            AND resource_name = ?2
            AND allocation_name = ?3",
            params![project_id, resource_name, allocation_name],
            resource_allocation_from_row,
        )
        .optional()?;

    row.ok_or_else(|| StateError::ResourceAllocationNotFound {
        project_id: project_id.to_string(),
        resource: resource_name.to_string(),
        allocation: allocation_name.to_string(),
    })?
    .into_record()
}

fn ready_allocation_env_contexts(
    connection: &Connection,
    project_id: &str,
    resource_name: &str,
    track: &str,
) -> Result<BTreeMap<String, ProjectEnvAllocationContext>, StateError> {
    let allocations = ready_resource_allocations_for_project_resource_track_in_connection(
        connection,
        project_id,
        resource_name,
        track,
    )?;
    let mut contexts = BTreeMap::new();

    for allocation in allocations {
        contexts.insert(
            allocation.allocation_name,
            ProjectEnvAllocationContext {
                generated_name: allocation.generated_name,
                values: allocation.env,
            },
        );
    }

    Ok(contexts)
}

fn project_env_observed_warnings_in_connection(
    connection: &Connection,
    project_id: &str,
) -> Result<Vec<ProjectEnvObservedWarningRecord>, StateError> {
    let mut statement = connection.prepare(
        "SELECT project_id, warning_kind, message, observed_at
        FROM project_env_observed_warnings
        WHERE project_id = ?1
        ORDER BY warning_kind, message",
    )?;
    let rows = statement.query_map(params![project_id], project_env_observed_warning_from_row)?;
    let mut warnings = Vec::new();

    for row in rows {
        warnings.push(row?.into_record()?);
    }

    Ok(warnings)
}

fn validate_project_env_observed_warnings(
    warnings: &[ProjectEnvObservedWarningInput],
) -> Result<(), StateError> {
    let mut identities = BTreeSet::new();

    for warning in warnings {
        validate_project_env_observed_warning_component("kind", &warning.kind)?;
        validate_project_env_observed_warning_component("message", &warning.message)?;
        if !identities.insert((warning.kind.as_str(), warning.message.as_str())) {
            return Err(StateError::InvalidProjectEnvObservedWarning {
                kind: "warning",
                value: format!("{}:{}", warning.kind, warning.message),
            });
        }
    }

    Ok(())
}

fn validate_link_project_input(
    input: &LinkProjectInput,
    mode: ProjectMode,
) -> Result<(), StateError> {
    validate_project_path("path", &input.path)?;
    validate_original_project_path(&input.original_path)?;
    validate_project_path("config path", &input.config_path)?;
    if mode == ProjectMode::Served {
        validate_project_hostname(&input.primary_hostname)?;
    }
    if let Some(track) = &input.desired_php_track {
        validate_project_php_track(track)?;
    }

    Ok(())
}

fn validate_project_php_track(track: &str) -> Result<(), StateError> {
    validate_concrete_track(track).map_err(|_error| StateError::InvalidProjectTrack {
        track: track.to_string(),
    })
}

fn validate_runtime_php_track(php_track: &str) -> Result<(), StateError> {
    validate_concrete_track(php_track).map_err(|_error| invalid_php_runtime(php_track))
}

fn validate_php_runtime_key(php_runtime: &str) -> Result<(), StateError> {
    let mut parts = php_runtime.split('+');
    let Some(track) = parts.next() else {
        return Err(invalid_php_runtime(php_runtime));
    };

    validate_concrete_track(track).map_err(|_error| invalid_php_runtime(php_runtime))?;
    for extension in parts {
        validate_php_extension_identity(extension)
            .map_err(|_error| invalid_php_runtime(php_runtime))?;
    }

    Ok(())
}

fn invalid_php_runtime(php_runtime: &str) -> StateError {
    StateError::InvalidRuntimeSubject {
        kind: "php_runtime",
        value: php_runtime.to_string(),
    }
}

fn validate_php_extension_list(extensions: &[String]) -> Result<(), StateError> {
    for extension in extensions {
        validate_php_extension_identity(extension)?;
    }

    Ok(())
}

fn validate_requested_php_extension_list(extensions: &[String]) -> Result<(), StateError> {
    for extension in extensions {
        validate_requested_php_extension(extension)?;
    }

    Ok(())
}

fn validate_requested_php_extension(extension: &str) -> Result<(), StateError> {
    if !extension.trim().is_empty() {
        return Ok(());
    }

    Err(StateError::InvalidRuntimeSubject {
        kind: "php_extension",
        value: extension.to_string(),
    })
}

fn validate_php_extension_identity(extension: &str) -> Result<(), StateError> {
    let is_valid = !extension.is_empty()
        && extension
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');

    if is_valid {
        Ok(())
    } else {
        Err(StateError::InvalidRuntimeSubject {
            kind: "php_extension",
            value: extension.to_string(),
        })
    }
}

fn validate_original_project_path(path: &Utf8Path) -> Result<(), StateError> {
    if !path.is_absolute() {
        return Err(StateError::InvalidProjectPath {
            kind: "original path",
            path: path.to_path_buf(),
            reason: "path must be absolute",
        });
    }

    Ok(())
}

fn validate_project_path(kind: &'static str, path: &Utf8Path) -> Result<(), StateError> {
    if !path.is_absolute() {
        return Err(StateError::InvalidProjectPath {
            kind,
            path: path.to_path_buf(),
            reason: "path must be absolute",
        });
    }

    if path
        .components()
        .any(|component| matches!(component, Utf8Component::CurDir | Utf8Component::ParentDir))
    {
        return Err(StateError::InvalidProjectPath {
            kind,
            path: path.to_path_buf(),
            reason: "path must be canonical",
        });
    }

    Ok(())
}

fn validate_project_hostname(hostname: &str) -> Result<(), StateError> {
    if hostname.is_empty() {
        return Err(StateError::InvalidProjectHostname {
            hostname: hostname.to_string(),
            reason: "hostname must not be empty",
        });
    }
    if hostname != hostname.to_ascii_lowercase() {
        return Err(StateError::InvalidProjectHostname {
            hostname: hostname.to_string(),
            reason: "hostname must be normalized lowercase",
        });
    }
    if hostname == RESERVED_HOSTNAME {
        return Err(StateError::InvalidProjectHostname {
            hostname: hostname.to_string(),
            reason: "`pv.test` is reserved",
        });
    }
    if !hostname.ends_with(".test") {
        return Err(StateError::InvalidProjectHostname {
            hostname: hostname.to_string(),
            reason: "hostname must end in `.test`",
        });
    }
    if hostname.len() > MAX_HOSTNAME_LENGTH {
        return Err(StateError::InvalidProjectHostname {
            hostname: hostname.to_string(),
            reason: "hostname must be at most 253 bytes",
        });
    }

    for label in hostname.split('.') {
        validate_project_hostname_label(hostname, label)?;
    }

    Ok(())
}

fn validate_project_hostname_label(hostname: &str, label: &str) -> Result<(), StateError> {
    if label.is_empty() {
        return Err(StateError::InvalidProjectHostname {
            hostname: hostname.to_string(),
            reason: "hostname labels must not be empty",
        });
    }
    if label.len() > MAX_DNS_LABEL_LENGTH {
        return Err(StateError::InvalidProjectHostname {
            hostname: hostname.to_string(),
            reason: "hostname labels must be at most 63 bytes",
        });
    }

    let is_valid = label
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-');

    if is_valid {
        Ok(())
    } else {
        Err(StateError::InvalidProjectHostname {
            hostname: hostname.to_string(),
            reason: "hostname labels must contain only lowercase letters, numbers, or interior hyphens",
        })
    }
}

fn project_matches_input(
    project: &ProjectRecord,
    input: &LinkProjectInput,
    mode: ProjectMode,
) -> bool {
    project.path == input.path
        && project.original_path == input.original_path
        && project.primary_hostname.as_deref()
            == (!is_internal_project_hostname(&input.primary_hostname))
                .then_some(input.primary_hostname.as_str())
        && project.mode == mode
        && project.config_path == input.config_path
        && project.desired_php_track == input.desired_php_track
}

fn insert_project_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
    project_slug: &str,
    input: &LinkProjectInput,
    mode: ProjectMode,
) -> Result<(), StateError> {
    let created_at = timestamp()?;
    transaction.execute(
        "INSERT INTO projects (id, project_slug, serves_http, path, original_path, primary_hostname, config_path, desired_php_track, created_at, updated_at)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![
            project_id,
            project_slug,
            mode.as_database(),
            input.path.as_str(),
            input.original_path.as_str(),
            input.primary_hostname.as_str(),
            input.config_path.as_str(),
            input.desired_php_track.as_deref(),
            created_at,
        ],
    )?;

    Ok(())
}

fn update_project_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
    input: &LinkProjectInput,
    mode: ProjectMode,
) -> Result<(), StateError> {
    let previous_desired_php_track = transaction.query_row(
        "SELECT desired_php_track FROM projects WHERE id = ?1",
        params![project_id],
        |row| row.get::<_, Option<String>>(0),
    )?;
    let should_clear_runtime_extensions = previous_desired_php_track != input.desired_php_track;
    let updated_at = timestamp()?;
    transaction.execute(
        "UPDATE projects
        SET primary_hostname = ?1,
            serves_http = ?2,
            original_path = ?3,
            config_path = ?4,
            desired_php_track = ?5,
            updated_at = ?6
        WHERE id = ?7",
        params![
            input.primary_hostname.as_str(),
            mode.as_database(),
            input.original_path.as_str(),
            input.config_path.as_str(),
            input.desired_php_track.as_deref(),
            updated_at,
            project_id,
        ],
    )?;

    if should_clear_runtime_extensions && project_php_runtime_columns_exist(transaction)? {
        transaction.execute(
            "UPDATE projects
            SET desired_php_requested_extensions_json = '[]',
                desired_php_loaded_extensions_json = '[]',
                desired_php_ignored_extensions_json = '[]'
            WHERE id = ?1",
            params![project_id],
        )?;
    }

    Ok(())
}

fn insert_project_primary_hostname_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
    hostname: &str,
) -> Result<(), StateError> {
    transaction.execute(
        "INSERT OR IGNORE INTO project_hostnames (hostname, project_id, is_primary, created_at)
        VALUES (?1, ?2, 1, ?3)",
        params![hostname, project_id, timestamp()?],
    )?;

    Ok(())
}

fn validate_project_proxy_port_owner(
    connection: &Connection,
    project_id: &str,
    port: u16,
) -> Result<(), StateError> {
    if matches!(port, 80 | 443) {
        return Err(StateError::ProjectProxyPortReserved {
            port,
            owner: "the Gateway".to_owned(),
        });
    }
    let managed_owner = connection
        .query_row(
            "SELECT owner_id FROM ports WHERE port = ?1
            UNION ALL
            SELECT resource_name FROM resource_ports WHERE port = ?1",
            [port],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(owner) = managed_owner {
        return Err(StateError::ProjectProxyPortReserved { port, owner });
    }
    let owner = connection
        .query_row(
            "SELECT primary_hostname FROM projects WHERE proxy_port = ?1 AND id != ?2",
            params![port, project_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(hostname) = owner {
        return Err(StateError::ProjectProxyPortCollision { port, hostname });
    }
    Ok(())
}

fn validate_project_hostname_owner(
    connection: &Connection,
    project_id: &str,
    hostname: &str,
) -> Result<(), StateError> {
    validate_project_hostname(hostname)?;
    if let Some(owner) = project_owner_for_hostname(connection, hostname)?
        && owner != project_id
    {
        return Err(StateError::ProjectHostnameCollision {
            hostname: hostname.to_string(),
            project_id: owner,
        });
    }

    Ok(())
}

fn project_owner_for_hostname(
    connection: &Connection,
    hostname: &str,
) -> Result<Option<String>, StateError> {
    Ok(connection
        .query_row(
            "SELECT project_id FROM project_hostnames WHERE hostname = ?1",
            params![hostname],
            |row| row.get(0),
        )
        .optional()?)
}

fn generate_project_id(transaction: &Transaction<'_>) -> Result<String, StateError> {
    let mut rng = fastrand::Rng::new();

    for _attempt in 0..PROJECT_ID_ATTEMPTS {
        let id = random_project_id(&mut rng);
        let count = transaction.query_row(
            "SELECT COUNT(*) FROM projects WHERE id = ?1",
            params![id.as_str()],
            |row| row.get::<_, i64>(0),
        )?;

        if count == 0 {
            return Ok(id);
        }
    }

    Err(StateError::ProjectIdExhausted {
        attempts: PROJECT_ID_ATTEMPTS,
    })
}

/// The first free slug from `base`, adding `-1`, `-2`, and so on. With `hostname_free`, the slug's
/// `.test` hostname must also be free.
fn generate_project_slug(
    transaction: &Transaction<'_>,
    base: &str,
    hostname_free: bool,
) -> Result<String, StateError> {
    for attempt in 0..PROJECT_SLUG_ATTEMPTS {
        let slug = if attempt == 0 {
            base.to_string()
        } else {
            let suffix = format!("-{attempt}");
            let maximum_base_length = MAX_DNS_LABEL_LENGTH - suffix.len();
            let base_length = base.len().min(maximum_base_length);
            let shortened_base = base[..base_length].trim_end_matches('-');

            format!("{shortened_base}{suffix}")
        };
        // A slug whose allocation objects are waiting for deletion stays taken.
        let count = transaction.query_row(
            "SELECT
                (SELECT COUNT(*) FROM projects WHERE project_slug = ?1)
                + (SELECT COUNT(*) FROM pending_cleanups WHERE project_slug = ?1)",
            params![slug.as_str()],
            |row| row.get::<_, i64>(0),
        )?;
        if count == 0
            && (!hostname_free
                || project_owner_for_hostname(transaction, &format!("{slug}.test"))?.is_none())
        {
            return Ok(slug);
        }
    }

    Err(StateError::ProjectSlugExhausted {
        attempts: PROJECT_SLUG_ATTEMPTS,
    })
}

fn project_slug_base(project_path: &Utf8Path) -> Result<String, StateError> {
    let Some(file_name) = project_path.file_name() else {
        return Err(StateError::InvalidProjectSlug {
            name: project_path.to_string(),
        });
    };
    let slug = slugify(file_name);

    if slug.is_empty() || slug.len() > MAX_DNS_LABEL_LENGTH {
        return Err(StateError::InvalidProjectSlug {
            name: file_name.to_string(),
        });
    }

    Ok(slug)
}

/// `<source-slug>-<worktree-name>`, shortened to one DNS label. A source linked before slugs
/// existed has its Project ID as slug, so it uses its directory name instead. A worktree name with
/// no usable characters becomes `worktree`.
fn discovered_project_slug_base(source: &ProjectRecord, worktree_name: &str) -> String {
    let source_slug = match source.path.file_name().map(slugify) {
        Some(directory_name) if source.slug == source.id && !directory_name.is_empty() => {
            directory_name
        }
        _ => source.slug.clone(),
    };
    let name = match slugify(worktree_name) {
        name if name.is_empty() => "worktree".to_string(),
        name => name,
    };
    let base = format!("{source_slug}-{name}");
    let length = base.len().min(MAX_DNS_LABEL_LENGTH);

    base[..length].trim_end_matches('-').to_string()
}

/// Lowercase ASCII letters and digits, with each run of other characters turned into one `-`.
fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut previous_was_hyphen = false;

    for character in name.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
            previous_was_hyphen = false;
        } else if !previous_was_hyphen && !slug.is_empty() {
            slug.push('-');
            previous_was_hyphen = true;
        }
    }

    while slug.ends_with('-') {
        slug.pop();
    }

    slug
}

/// PV writes worktree IDs itself, but they're read back from the user's `.git` directory.
pub fn validate_worktree_id(worktree_id: &str) -> Result<(), StateError> {
    if worktree_id.is_empty()
        || worktree_id.len() > MAX_DNS_LABEL_LENGTH
        || !worktree_id.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(StateError::InvalidWorktreeId {
            worktree_id: worktree_id.to_string(),
        });
    }

    Ok(())
}

fn internal_project_hostname(project_id: &str) -> String {
    format!("{project_id}.invalid")
}

fn is_internal_project_hostname(hostname: &str) -> bool {
    hostname.ends_with(".invalid")
}

fn random_project_id(rng: &mut fastrand::Rng) -> String {
    let mut id = String::with_capacity(PROJECT_ID_LENGTH);

    for _index in 0..PROJECT_ID_LENGTH {
        let character_index = rng.usize(..PROJECT_ID_ALPHABET.len());
        id.push(PROJECT_ID_ALPHABET[character_index] as char);
    }

    id
}

fn project_php_runtime_for_project(
    connection: &Connection,
    project_id: &str,
    track: Option<String>,
) -> Result<ProjectPhpRuntimeRecord, StateError> {
    if !project_php_runtime_columns_exist(connection)? {
        return Ok(ProjectPhpRuntimeRecord {
            track,
            ..ProjectPhpRuntimeRecord::default()
        });
    }

    let row = connection
        .query_row(
            "SELECT
                desired_php_requested_extensions_json,
                desired_php_loaded_extensions_json,
                desired_php_ignored_extensions_json
            FROM projects
            WHERE id = ?1",
            params![project_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;

    let Some((requested, loaded, ignored)) = row else {
        return Err(StateError::ProjectNotFound {
            target: project_id.to_string(),
        });
    };

    Ok(ProjectPhpRuntimeRecord {
        track,
        requested_extensions: parse_user_extension_json(project_id, "requested", &requested)?,
        loaded_extensions: parse_runtime_extension_json(project_id, "loaded", &loaded)?,
        ignored_extensions: parse_user_extension_json(project_id, "ignored", &ignored)?,
    })
}

fn project_php_runtime_columns_exist(connection: &Connection) -> Result<bool, StateError> {
    let count = connection.query_row(
        "SELECT COUNT(*)
        FROM pragma_table_info('projects')
        WHERE name = 'desired_php_requested_extensions_json'",
        [],
        |row| row.get::<_, i64>(0),
    )?;

    Ok(count > 0)
}

fn port_assignment_in_transaction(
    transaction: &Transaction<'_>,
    identity: &PortIdentity,
) -> Result<Option<PortAssignment>, StateError> {
    if identity.uses_resource_ports_table() {
        let mut statement = transaction.prepare(
            "SELECT
                'resource' AS owner_kind,
                resource_name AS owner_id,
                track AS owner_track,
                port_name AS owner_port,
                port,
                updated_at
            FROM resource_ports
            WHERE resource_name = ?1
            AND track = ?2
            AND port_name = ?3",
        )?;
        let mut rows = statement.query_map(
            params![
                identity.owner_id.as_str(),
                identity.owner_track.as_str(),
                identity.owner_port.as_str(),
            ],
            port_assignment_from_row,
        )?;

        return match rows.next() {
            Some(row) => Ok(Some(row?.into_assignment()?)),
            None => Ok(None),
        };
    }

    let mut statement = transaction.prepare(
        "SELECT
            owner_kind,
            owner_id,
            owner_track,
            CASE owner_kind WHEN 'resource' THEN 'default' ELSE '' END AS owner_port,
            port,
            updated_at
        FROM ports
        WHERE owner_kind = ?1
        AND owner_id = ?2
        AND owner_track = ?3",
    )?;
    let mut rows = statement.query_map(
        params![
            identity.owner_kind,
            identity.owner_id.as_str(),
            identity.owner_track.as_str(),
        ],
        port_assignment_from_row,
    )?;

    match rows.next() {
        Some(row) => Ok(Some(row?.into_assignment()?)),
        None => Ok(None),
    }
}

fn assign_port_in_transaction(
    transaction: &Transaction<'_>,
    request: PortRequest,
    assigned_ports: &mut BTreeSet<u16>,
    is_available: &mut impl FnMut(u16) -> bool,
) -> Result<PortAssignment, StateError> {
    let identity = request.owner.identity()?;
    let request_name = request.name();
    let candidates = request.candidates();

    if let Some(existing) = port_assignment_in_transaction(transaction, &identity)? {
        assigned_ports.insert(existing.port);
        return Ok(existing);
    }

    for candidate in candidates.iter().copied() {
        if assigned_ports.contains(&candidate) || !is_available(candidate) {
            continue;
        }

        let updated_at = timestamp()?;
        upsert_port_in_transaction(transaction, &identity, candidate, &updated_at)?;
        assigned_ports.insert(candidate);

        return Ok(PortAssignment {
            owner: request.owner,
            port: candidate,
            updated_at,
        });
    }

    Err(StateError::NoAvailablePort {
        name: request_name,
        preferred_port: request.preferred_port,
        fallback_start: request.fallback_start,
        fallback_end: request.fallback_end,
        attempts: candidates.len(),
    })
}

fn assigned_port_numbers_in_transaction(
    transaction: &Transaction<'_>,
) -> Result<BTreeSet<u16>, StateError> {
    let mut statement = transaction.prepare(
        "SELECT port FROM ports
        UNION
        SELECT port FROM resource_ports
        UNION
        SELECT proxy_port FROM projects WHERE proxy_port IS NOT NULL",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, u16>(0))?;
    let mut assigned_ports = BTreeSet::new();

    for row in rows {
        assigned_ports.insert(row?);
    }

    Ok(assigned_ports)
}

fn assigned_port_numbers_except_in_transaction(
    transaction: &Transaction<'_>,
    identity: &PortIdentity,
) -> Result<BTreeSet<u16>, StateError> {
    let mut ports = assigned_port_numbers_in_transaction(transaction)?;

    if let Some(existing) = port_assignment_in_transaction(transaction, identity)? {
        ports.remove(&existing.port);
    }

    Ok(ports)
}

fn upsert_port_in_transaction(
    transaction: &Transaction<'_>,
    identity: &PortIdentity,
    port: u16,
    updated_at: &str,
) -> rusqlite::Result<()> {
    if identity.uses_resource_ports_table() {
        transaction.execute(
            "INSERT INTO resource_ports (resource_name, track, port_name, port, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(resource_name, track, port_name) DO UPDATE SET
                port = excluded.port,
                updated_at = excluded.updated_at",
            params![
                identity.owner_id.as_str(),
                identity.owner_track.as_str(),
                identity.owner_port.as_str(),
                port,
                updated_at,
            ],
        )?;
    } else {
        transaction.execute(
            "INSERT INTO ports (owner_kind, owner_id, owner_track, port, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(owner_kind, owner_id, owner_track) DO UPDATE SET
                port = excluded.port,
                updated_at = excluded.updated_at",
            params![
                identity.owner_kind,
                identity.owner_id.as_str(),
                identity.owner_track.as_str(),
                port,
                updated_at,
            ],
        )?;
    }

    Ok(())
}

fn port_assignment_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PortAssignmentRow> {
    Ok(PortAssignmentRow {
        owner_kind: row.get(0)?,
        owner_id: row.get(1)?,
        owner_track: row.get(2)?,
        owner_port: row.get(3)?,
        port: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn managed_resource_track_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ManagedResourceTrackRow> {
    Ok(ManagedResourceTrackRow {
        resource_name: row.get(0)?,
        track: row.get(1)?,
        desired_state: row.get(2)?,
        installed_version: row.get(3)?,
        current_artifact_path: row.get(4)?,
        env_json: row.get(5)?,
        usage_count: row.get(6)?,
        removal_prune: row.get(7)?,
        removal_force: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn project_managed_resource_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ProjectManagedResourceRow> {
    Ok(ProjectManagedResourceRow {
        project_id: row.get(0)?,
        resource_name: row.get(1)?,
        track: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

fn resource_allocation_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ResourceAllocationRow> {
    Ok(ResourceAllocationRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        resource_name: row.get(2)?,
        track: row.get(3)?,
        allocation_name: row.get(4)?,
        generated_name: row.get(5)?,
        env_json: row.get(6)?,
        status: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn project_env_observed_state_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ProjectEnvObservedStateRow> {
    Ok(ProjectEnvObservedStateRow {
        project_id: row.get(0)?,
        status: row.get(1)?,
        message: row.get(2)?,
        observed_at: row.get(3)?,
    })
}

fn project_env_observed_warning_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ProjectEnvObservedWarningRow> {
    Ok(ProjectEnvObservedWarningRow {
        project_id: row.get(0)?,
        kind: row.get(1)?,
        message: row.get(2)?,
        observed_at: row.get(3)?,
    })
}

fn runtime_observed_state_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<RuntimeObservedStateRow> {
    Ok(RuntimeObservedStateRow {
        subject_kind: row.get(0)?,
        subject_id: row.get(1)?,
        status: row.get(2)?,
        message: row.get(3)?,
        observed_at: row.get(4)?,
    })
}

fn project_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectRow> {
    Ok(ProjectRow {
        id: row.get(0)?,
        path: row.get(1)?,
        original_path: row.get(2)?,
        primary_hostname: row.get(3)?,
        config_path: row.get(4)?,
        desired_php_track: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        project_slug: row.get(8)?,
        serves_http: row.get(9)?,
        proxy_port: row.get(10)?,
    })
}

fn validate_managed_resource_identity(kind: &'static str, value: &str) -> Result<(), StateError> {
    let is_valid = !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));

    if is_valid {
        Ok(())
    } else {
        Err(StateError::InvalidManagedResourceIdentity {
            kind,
            value: value.to_string(),
        })
    }
}

fn validate_concrete_track(track: &str) -> Result<(), StateError> {
    validate_managed_resource_identity("track", track)?;
    if track == RESERVED_TRACK_NAME {
        return Err(StateError::ReservedConcreteTrack {
            track: track.to_string(),
        });
    }

    Ok(())
}

fn validate_resource_allocation_name(value: &str) -> Result<(), StateError> {
    let mut bytes = value.bytes();
    let Some(first_byte) = bytes.next() else {
        return Err(StateError::InvalidResourceAllocationIdentity {
            kind: "allocation",
            value: value.to_string(),
        });
    };
    let is_valid = first_byte.is_ascii_lowercase()
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        });

    if is_valid {
        Ok(())
    } else {
        Err(StateError::InvalidResourceAllocationIdentity {
            kind: "allocation",
            value: value.to_string(),
        })
    }
}

fn validate_resource_allocation_identity(
    kind: &'static str,
    value: &str,
) -> Result<(), StateError> {
    let is_valid = !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));

    if is_valid {
        Ok(())
    } else {
        Err(StateError::InvalidResourceAllocationIdentity {
            kind,
            value: value.to_string(),
        })
    }
}

fn validate_project_env_observed_warning_component(
    kind: &'static str,
    value: &str,
) -> Result<(), StateError> {
    if value.trim().is_empty() {
        return Err(StateError::InvalidProjectEnvObservedWarning {
            kind,
            value: value.to_string(),
        });
    }

    Ok(())
}

fn user_extension_json(extensions: &[String]) -> Result<String, StateError> {
    validate_requested_php_extension_list(extensions)?;
    serialize_extension_json(extensions)
}

fn runtime_extension_json(extensions: &[String]) -> Result<String, StateError> {
    validate_php_extension_list(extensions)?;
    serialize_extension_json(extensions)
}

fn serialize_extension_json(extensions: &[String]) -> Result<String, StateError> {
    serde_json::to_string(extensions).map_err(|source| StateError::InvalidEnvJson {
        context: "Project PHP runtime extensions".to_string(),
        reason: source.to_string(),
    })
}

fn parse_user_extension_json(
    project_id: &str,
    extension_kind: &str,
    extension_json: &str,
) -> Result<Vec<String>, StateError> {
    let extensions = parse_extension_json(project_id, extension_kind, extension_json)?;
    validate_requested_php_extension_list(&extensions)?;

    Ok(extensions)
}

fn parse_runtime_extension_json(
    project_id: &str,
    extension_kind: &str,
    extension_json: &str,
) -> Result<Vec<String>, StateError> {
    let extensions = parse_extension_json(project_id, extension_kind, extension_json)?;
    validate_php_extension_list(&extensions)?;

    Ok(extensions)
}

fn parse_extension_json(
    project_id: &str,
    extension_kind: &str,
    extension_json: &str,
) -> Result<Vec<String>, StateError> {
    serde_json::from_str::<Vec<String>>(extension_json).map_err(|source| {
        StateError::InvalidEnvJson {
            context: format!("Project {project_id:?} PHP {extension_kind} extensions"),
            reason: source.to_string(),
        }
    })
}

fn serialize_env_context(context: &str, env: &EnvContextValues) -> Result<String, StateError> {
    validate_env_context(context, env)?;
    serde_json::to_string(env).map_err(|source| StateError::InvalidEnvJson {
        context: context.to_string(),
        reason: source.to_string(),
    })
}

fn parse_env_context(context: &str, env_json: &str) -> Result<EnvContextValues, StateError> {
    let env = serde_json::from_str::<EnvContextValues>(env_json).map_err(|source| {
        StateError::InvalidEnvJson {
            context: context.to_string(),
            reason: source.to_string(),
        }
    })?;
    validate_env_context(context, &env)?;

    Ok(env)
}

fn validate_env_context(context: &str, env: &EnvContextValues) -> Result<(), StateError> {
    for key in env.keys() {
        if key.is_empty() {
            return Err(StateError::InvalidEnvContext {
                context: context.to_string(),
                reason: "env keys must not be empty".to_string(),
            });
        }
    }

    Ok(())
}

fn describe_port_identity(
    owner_kind: &str,
    owner_id: &str,
    owner_track: &str,
    owner_port: &str,
) -> String {
    if !owner_port.is_empty() {
        return format!("{owner_kind} {owner_id:?} track {owner_track:?} port {owner_port:?}");
    }
    if owner_track.is_empty() {
        return format!("{owner_kind} {owner_id:?}");
    }

    format!("{owner_kind} {owner_id:?} track {owner_track:?}")
}

fn configure_connection(connection: &Connection) -> Result<(), StateError> {
    configure_read_connection(connection)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    keep_wal_files_on_close(connection)
}

/// Keeps `pv.db-wal` and `pv.db-shm` when the last connection closes, instead of letting SQLite
/// delete them. A read-only connection that can't create them, as inside an agent sandbox, can
/// only open the database while they exist. Dropping a read-write [`Database`] empties the WAL.
fn keep_wal_files_on_close(connection: &Connection) -> Result<(), StateError> {
    let mut persist: c_int = 1;
    // SAFETY: `handle` returns the live `sqlite3` pointer of `connection`, which stays borrowed and
    // open for this call. The schema name is a NUL-terminated literal. `SQLITE_FCNTL_PERSIST_WAL`
    // reads and writes one `c_int` through the last argument, which points at `persist` for the
    // whole call.
    let code = unsafe {
        ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&raw mut persist).cast(),
        )
    };
    if code != ffi::SQLITE_OK {
        return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None).into());
    }

    Ok(())
}

fn configure_read_connection(connection: &Connection) -> Result<(), StateError> {
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "foreign_keys", "ON")?;

    Ok(())
}

fn next_job_id(transaction: &Transaction<'_>) -> rusqlite::Result<String> {
    let next_number = transaction.query_row(
        "SELECT COALESCE(MAX(CAST(SUBSTR(id, 5) AS INTEGER)), 0) + 1 FROM jobs WHERE id GLOB 'job_[0-9]*'",
        [],
        |row| row.get::<_, i64>(0),
    )?;

    Ok(format!("job_{next_number:06}"))
}

fn next_resource_allocation_id(transaction: &Transaction<'_>) -> rusqlite::Result<String> {
    let next_number = transaction.query_row(
        "SELECT COALESCE(MAX(CAST(SUBSTR(id, 12) AS INTEGER)), 0) + 1 FROM resource_allocations WHERE id GLOB 'allocation_[0-9]*'",
        [],
        |row| row.get::<_, i64>(0),
    )?;

    Ok(format!("allocation_{next_number:06}"))
}

fn prune_old_jobs(transaction: &Transaction<'_>) -> rusqlite::Result<()> {
    transaction.execute(
        "DELETE FROM jobs WHERE status != ?1 AND id NOT IN (
            SELECT id FROM jobs WHERE status != ?1 ORDER BY started_at DESC, id DESC LIMIT ?2
        )",
        params![JobStatus::Running.as_str(), RECENT_JOB_LIMIT],
    )?;

    Ok(())
}

fn insert_job_diagnostic_outcome(
    transaction: &Transaction<'_>,
    job_id: &str,
    subject: &JobDiagnosticSubject,
    outcome: &str,
) -> rusqlite::Result<()> {
    let (subject_kind, subject_id) = subject.database_identity();
    transaction.execute(
        "INSERT OR IGNORE INTO job_diagnostic_outcomes (
            job_id,
            subject_kind,
            subject_id,
            outcome
        ) VALUES (?1, ?2, ?3, ?4)",
        params![job_id, subject_kind, subject_id, outcome],
    )?;

    Ok(())
}

fn start_job_in_transaction(
    transaction: &Transaction<'_>,
    kind: &str,
    scope: &str,
    summary: Option<&str>,
    started_at: String,
) -> rusqlite::Result<JobRecord> {
    let id = next_job_id(transaction)?;
    transaction.execute("INSERT INTO jobs (id, kind, scope, status, started_at, summary) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![id, kind, scope, JobStatus::Running.as_str(), started_at, summary])?;
    Ok(JobRecord {
        id,
        kind: kind.to_string(),
        scope: scope.to_string(),
        status: JobStatus::Running,
        started_at,
        finished_at: None,
        summary: summary.map(str::to_string),
        error: None,
    })
}

fn timestamp() -> Result<String, StateError> {
    let format =
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");

    Ok(time::OffsetDateTime::now_utc().format(format)?)
}
