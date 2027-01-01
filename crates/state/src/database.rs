use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_int;
use std::iter;
use std::ops::RangeInclusive;
use std::time::Duration;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use indexmap::IndexSet;
use rusqlite::{
    Connection, MAIN_DB, OpenFlags, OptionalExtension, Params, Row, Transaction,
    TransactionBehavior, ffi, params, types::FromSql,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use self::ManagedResourceDesiredState::{Installed, Removed};
use crate::cleanup::{MISSING_PROJECT_PERIOD, MISSING_WORKTREE_PERIOD};
use crate::identity::{self, MAX_DNS_LABEL_LENGTH, slugify};
use crate::{
    CleanupDelay, CleanupReason, PendingCleanupRecord, PvPaths, Result, StateError,
    UNLINKED_CLEANUP_DELAY, format_timestamp, fs, hook_approval_folder, migrations,
    parse_timestamp, timestamp,
};

const BUSY_TIMEOUT: Duration = Duration::from_millis(250);
const RECENT_JOB_LIMIT: i64 = 100;
pub const DNS_PREFERRED_PORT: u16 = 15353;
pub const RUNTIME_PORTS: RangeInclusive<u16> = 15000..=18999;
const PROJECT_ID_LENGTH: usize = 10;
const PROJECT_ID_ATTEMPTS: usize = 16;
const PROJECT_ID_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
const PROJECT_SLUG_ATTEMPTS: usize = 10_000;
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
    pub fn at(self, entry_dir: impl Into<Utf8PathBuf>) -> WorktreeDiscoveryIssue {
        WorktreeDiscoveryIssue {
            entry_dir: entry_dir.into(),
            kind: self,
            worktree_path: None,
            worktree_id: None,
        }
    }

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

// The stored message includes the scan timestamp on each issue. Callers use the
// observation timestamp and compare only the issues across scans.
#[derive(Deserialize, Serialize)]
struct WorktreeDiscoveryIssueRecord {
    #[serde(flatten)]
    issue: WorktreeDiscoveryIssue,
    observed_at: String,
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
    pub issues: Vec<WorktreeDiscoveryIssue>,
    pub observed_at: String,
}

// The database and JSON reports use the same status names.
macro_rules! stored_status {
    ($name:ident, $error:ident { $field:ident }, $($variant:ident => $value:literal),+ $(,)?) => {
        #[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize)]
        pub enum $name {
            $(#[serde(rename = $value)] $variant),+
        }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $value),+
                }
            }

            fn from_database($field: String) -> Result<Self> {
                match $field.as_str() {
                    $($value => Ok(Self::$variant),)+
                    _ => Err(StateError::$error { $field }),
                }
            }
        }
    };
}

stored_status!(
    JobStatus, UnknownJobStatus { status },
    Running => "running",
    Succeeded => "succeeded",
    Failed => "failed",
);

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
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

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum JobDiagnosticSubject {
    SystemReconciliation,
    GatewayRuntime,
    Project(String),
    Resource(ResourceTrack),
    UpdateAssessment,
    Other { kind: String, scope: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnresolvedJobFailure {
    pub job: JobRecord,
    pub subject: JobDiagnosticSubject,
}

impl JobDiagnosticSubject {
    pub fn hooks(scope: &str) -> Self {
        Self::Other {
            kind: "hooks".to_owned(),
            scope: scope.to_owned(),
        }
    }

    pub fn from_job_identity(kind: &str, scope: &str) -> Self {
        let components = scope.split(':').collect::<Vec<_>>();
        match (kind, components.as_slice()) {
            ("update", ["system"]) => Self::UpdateAssessment,
            ("reconcile", ["system"]) => Self::SystemReconciliation,
            ("reconcile", ["project", id]) if !id.is_empty() => Self::Project((*id).to_owned()),
            ("reconcile", ["resource", "caddy", _]) => Self::GatewayRuntime,
            ("reconcile", ["resource", "php" | "frankenphp", _]) => Self::SystemReconciliation,
            ("reconcile" | "restart", ["resource", name, track])
                if !name.is_empty() && !track.is_empty() =>
            {
                Self::Resource(ResourceTrack::new(*name, *track))
            }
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
            Self::Project(id) => ("project".to_owned(), id.clone()),
            Self::Resource(resource) => (
                "resource".to_owned(),
                format!("{}:{}", resource.resource_name, resource.track),
            ),
            Self::UpdateAssessment => ("update_assessment".to_owned(), String::new()),
            Self::Other { kind, scope } => (format!("other:{kind}"), scope.clone()),
        }
    }

    fn from_database(subject_kind: String, subject_id: String) -> Self {
        match subject_kind.as_str() {
            "system_reconciliation" => Self::SystemReconciliation,
            "gateway_runtime" => Self::GatewayRuntime,
            "project" => Self::Project(subject_id),
            "update_assessment" => Self::UpdateAssessment,
            "resource" if let Some((name, track)) = subject_id.split_once(':') => {
                Self::Resource(ResourceTrack::new(name, track))
            }
            _ => Self::Other {
                kind: subject_kind
                    .strip_prefix("other:")
                    .unwrap_or(&subject_kind)
                    .to_owned(),
                scope: subject_id,
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortRequest {
    owner: PortOwner,
    preferred_port: u16,
    fallback: RangeInclusive<u16>,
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

stored_status!(
    ManagedResourceDesiredState, UnknownManagedResourceDesiredState { desired_state },
    Installed => "installed",
    Removed => "removed",
);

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

impl ManagedResourceTrackRecord {
    pub fn key(&self) -> (&str, &str) {
        (&self.resource_name, &self.track)
    }

    pub fn find<'a>(tracks: &'a [Self], resource_name: &str, track: &str) -> Option<&'a Self> {
        tracks
            .iter()
            .find(|record| record.key() == (resource_name, track))
    }

    pub fn has_desired_artifact(&self) -> bool {
        self.desired_state == Installed && self.current_artifact_path.is_some()
    }

    pub fn installed<'a>(tracks: &'a [Self], resource_name: &str, track: &str) -> Option<&'a Self> {
        Self::find(tracks, resource_name, track).filter(|record| record.is_installed())
    }

    /// The database records both the version and release of an installed track.
    /// Callers still validate the files before launching the executable.
    pub fn is_installed(&self) -> bool {
        self.has_desired_artifact() && self.installed_version.is_some()
    }
}

pub fn installed_release<'a>(
    tracks: &'a [ManagedResourceTrackRecord],
    resource_name: &str,
    track: &str,
) -> Option<&'a Utf8Path> {
    ManagedResourceTrackRecord::installed(tracks, resource_name, track)?
        .current_artifact_path
        .as_deref()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagedResourceTrackInstallInput<'a> {
    pub resource_name: &'a str,
    pub track: &'a str,
    pub installed_version: &'a str,
    pub current_artifact_path: &'a Utf8Path,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkProjectInput {
    pub path: Utf8PathBuf,
    pub original_path: Utf8PathBuf,
    /// None links a resource-only Project and keeps any existing hostname reserved.
    pub serve_as: Option<String>,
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

/// The Git registration of a discovered Project, scoped to its source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredWorktree {
    pub source_project_id: String,
    pub worktree_id: String,
    first_reconciliation_pending: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkProjectResult {
    pub status: LinkProjectStatus,
    pub project: ProjectRecord,
    /// Where the Project was linked, if this link followed its moved folder.
    pub moved_from: Option<Utf8PathBuf>,
    /// The data an unlinked Project left behind, if this link took it back.
    pub restored: Option<RestoredData>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoredData {
    /// Where the unlinked Project was. It differs from the new path when the folder moved.
    pub path: Utf8PathBuf,
    pub objects: usize,
}

/// A Project that is no longer linked, and how many allocation objects it left for deletion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnlinkedProject {
    pub project: ProjectRecord,
    pub objects: usize,
}

/// A Project that is no longer linked and whose data PV can still give back. Its slug stays
/// reserved, so the slug identifies it.
struct WaitingProject {
    slug: String,
    path: Utf8PathBuf,
    /// The Git worktree and source slug of a discovered Project.
    worktree: Option<(String, String)>,
    /// The user unlinked it, rather than PV removing its worktree.
    unlinked: bool,
}

struct WaitingObject {
    resource_name: String,
    track: String,
    generated_name: String,
    /// `None` for an object the Project left on a previous track.
    allocation_name: Option<String>,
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

    fn from_database(serves_http: i64) -> Result<Self> {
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
    pub php_runtime: ProjectPhpRuntimeRecord,
    pub worktree: Option<DiscoveredWorktree>,
    /// When PV removes the Project unless its missing folder comes back.
    pub removal_at: Option<OffsetDateTime>,
    pub created_at: String,
    pub updated_at: String,
}

impl ProjectRecord {
    /// A discovered worktree gets no Gateway route or PHP worker until its first full success.
    pub fn is_held(&self) -> bool {
        self.worktree
            .as_ref()
            .is_some_and(|worktree| worktree.first_reconciliation_pending)
    }

    /// A Project that has never been served takes its first hostname from its immutable slug.
    pub fn hostname_or_default(&self) -> String {
        self.primary_hostname
            .clone()
            .unwrap_or_else(|| format!("{}.test", self.slug))
    }

    pub fn served_hostname(&self) -> Result<&str> {
        self.primary_hostname
            .as_deref()
            .ok_or_else(|| StateError::ProjectNotServed {
                project_id: self.id.clone(),
            })
    }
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

/// A PHP runtime with no ignored extensions, including a plain track selection.
pub fn php_runtime_input(track: &str, extensions: &[&str]) -> ProjectPhpRuntimeInput {
    let loaded_extensions: Vec<_> = extensions.iter().map(|name| (*name).to_owned()).collect();
    ProjectPhpRuntimeInput {
        track: track.to_owned(),
        requested_extensions: loaded_extensions.clone(),
        loaded_extensions,
        ignored_extensions: Vec::new(),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectReconciliationStateInput {
    /// Requests a queued setup job on a discovered Project's first apply, retaining its log path.
    pub setup_hook_log: Option<Utf8PathBuf>,
    pub project_id: String,
    pub config_path: Utf8PathBuf,
    pub mode: ProjectMode,
    pub proxy_port: Option<u16>,
    pub php_runtime: Option<ProjectPhpRuntimeInput>,
    pub env_status: ProjectEnvObservedStatus,
    pub env_message: Option<String>,
    pub env_warnings: Vec<ProjectEnvWarning>,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ResourceTrack {
    #[serde(rename = "resource")]
    pub resource_name: String,
    pub track: String,
}

impl std::fmt::Display for ResourceTrack {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {}", self.resource_name, self.track)
    }
}

impl ResourceTrack {
    pub fn key(&self) -> (&str, &str) {
        (&self.resource_name, &self.track)
    }

    pub fn new(resource_name: impl Into<String>, track: impl Into<String>) -> Self {
        Self {
            resource_name: resource_name.into(),
            track: track.into(),
        }
    }
}

stored_status!(
    ResourceAllocationStatus, UnknownResourceAllocationStatus { status },
    Desired => "desired",
    Ready => "ready",
    Inactive => "inactive",
    Failed => "failed",
);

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

impl ResourceAllocationRecord {
    pub fn into_env_context(self) -> (String, ProjectEnvAllocationContext) {
        (
            self.allocation_name,
            ProjectEnvAllocationContext {
                generated_name: self.generated_name,
                values: self.env,
            },
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvStateContext {
    pub project_id: String,
    pub primary_hostname: Option<String>,
    pub resources: BTreeMap<String, ProjectEnvResourceContext>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectEnvResourceContext {
    pub values: EnvContextValues,
    pub allocations: BTreeMap<String, ProjectEnvAllocationContext>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectEnvAllocationContext {
    pub generated_name: String,
    pub values: EnvContextValues,
}

stored_status!(
    ProjectEnvObservedStatus, UnknownProjectEnvObservedStatus { status },
    Pending => "pending",
    Rendered => "rendered",
    Warning => "warning",
    Failed => "failed",
);

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ProjectEnvWarning {
    pub kind: String,
    pub message: String,
}

impl ProjectEnvWarning {
    fn validate(&self) -> Result<()> {
        for (kind, value) in [("kind", &self.kind), ("message", &self.message)] {
            if value.trim().is_empty() {
                return Err(StateError::InvalidProjectEnvObservedWarning {
                    kind,
                    value: value.clone(),
                });
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvIssue {
    pub mode: ProjectMode,
    pub slug: String,
    pub primary_hostname: Option<String>,
    pub path: Utf8PathBuf,
    pub is_worktree: bool,
    /// When PV removes the Project unless its missing folder comes back.
    pub removal_at: Option<OffsetDateTime>,
    pub observed: Option<ProjectEnvObservedStateRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectEnvObservedStateRecord {
    pub project_id: String,
    pub status: ProjectEnvObservedStatus,
    pub message: Option<String>,
    pub observed_at: String,
    pub warnings: Vec<ProjectEnvWarning>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RuntimeSubject {
    Gateway,
    PhpWorker { php_track: String },
    PhpRuntimeWorker { php_runtime_key: String },
    Resource { name: String, track: String },
}

stored_status!(
    RuntimeObservedStatus, UnknownRuntimeObservedStatus { status },
    Pending => "pending",
    Running => "running",
    Degraded => "degraded",
    Failed => "failed",
    Stopped => "stopped",
);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeObservedStateRecord {
    pub subject: RuntimeSubject,
    pub status: RuntimeObservedStatus,
    pub message: Option<String>,
    pub observed_at: String,
}

pub fn php_runtime_key(track: &str, loaded_extensions: &[String]) -> Result<String> {
    validate_project_php_track(track)?;
    PhpExtensions::Loaded.validate(loaded_extensions)?;
    let mut names: Vec<_> = loaded_extensions.iter().map(String::as_str).collect();
    names.sort_unstable();
    names.dedup();

    let mut key = track.to_owned();
    for name in names {
        key.push('+');
        key.push_str(name);
    }
    Ok(key)
}

enum ExistingPort {
    Reuse,
    Replace,
}

// The default port shares the DNS and PHP worker table. Only named resource ports use
// the (resource_name, track, port_name) primary key in resource_ports.
#[derive(Clone, Copy)]
enum PortKey<'a> {
    Default([&'a str; 3]),
    Named([&'a str; 3]),
}

// Keep the projection paired with project_from_row. Each lookup reads the track and its
// extension lists from the same SQLite row, including when selecting through a join.
macro_rules! select_projects {
    ($clause:literal) => {
        concat!(
            "SELECT projects.id, projects.path, projects.original_path, projects.primary_hostname,
                projects.config_path, projects.desired_php_track, projects.created_at,
                projects.updated_at, projects.project_slug, projects.serves_http, projects.proxy_port,
                projects.desired_php_requested_extensions_json, projects.desired_php_loaded_extensions_json,
                projects.desired_php_ignored_extensions_json,
                projects.source_project_id, projects.worktree_id, projects.first_reconciled_at IS NULL,
                projects.missing_since
             FROM projects ",
            $clause
        )
    };
}

// All three reads decode the same columns in resource_allocation_from_row.
// Filter by track and readiness before decoding env_json for an env render.
macro_rules! select_allocations {
    ($clause:literal) => {
        concat!(
            "SELECT id, project_id, resource_name, track, allocation_name, generated_name,
                    env_json, status, created_at, updated_at
             FROM resource_allocations WHERE project_id = ?1 AND resource_name = ?2 ",
            $clause
        )
    };
}

// Keep the projection paired with pending_cleanup_from_row. Only a missing track leaves an
// error without an attempt time. Once it has its desired artifact, that error no longer
// applies to either `pv status` or the daemon's next scan.
macro_rules! select_pending_cleanups {
    ($clause:literal) => {
        concat!(
            "SELECT resource_name, track, generated_name, project_slug, reason, created_at,
                requested,
                CASE WHEN last_error IS NOT NULL AND last_failed_at IS NULL AND EXISTS (
                    SELECT 1 FROM managed_resource_tracks
                    WHERE resource_name = pending_cleanups.resource_name
                        AND track = pending_cleanups.track
                        AND desired_state = 'installed' AND current_artifact_path IS NOT NULL
                ) THEN NULL ELSE last_error END,
                iif(started, NULL, worktree_id), source_slug, last_failed_at
            FROM pending_cleanups ",
            $clause
        )
    };
}

// Every name PV has recorded for an object on a track: current, retired or waiting for cleanup.
macro_rules! select_recorded_names {
    ($clause:literal) => {
        concat!(
            "SELECT generated_name FROM (
                SELECT resource_name, track, generated_name FROM resource_allocations
                UNION ALL
                SELECT resource_name, track, generated_name FROM retired_resource_allocations
                UNION ALL
                SELECT resource_name, track, generated_name FROM pending_cleanups
             ) WHERE resource_name = ?1 AND track = ?2 ",
            $clause
        )
    };
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReleaseChannel {
    #[default]
    Stable,
    Beta,
}

impl ReleaseChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    pub fn load(paths: &PvPaths) -> Result<Self> {
        let Some(database) = Database::open_current_read_only(paths)? else {
            return Ok(Self::Stable);
        };
        let channel: Option<String> = database
            .connection
            .query_row(
                "SELECT channel FROM release_channel WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match channel.as_deref() {
            Some("beta") => Self::Beta,
            _ => Self::Stable,
        })
    }

    pub fn save(self, paths: &PvPaths) -> Result<()> {
        Database::open(paths)?.connection.execute(
            "INSERT INTO release_channel (id, channel) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET channel = excluded.channel",
            [self.as_str()],
        )?;
        Ok(())
    }
}

impl std::str::FromStr for ReleaseChannel {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "stable" => Ok(Self::Stable),
            "beta" => Ok(Self::Beta),
            _ => Err("expected stable or beta"),
        }
    }
}

impl Database {
    pub fn open(paths: &PvPaths) -> Result<Self> {
        Self::open_with_migrations(paths, migrations::DEFAULT_MIGRATIONS)
    }

    pub fn open_read_only(paths: &PvPaths) -> Result<Option<Self>> {
        if !paths.db().exists() {
            return Ok(None);
        }

        let connection = Connection::open_with_flags(paths.db(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_read_connection(&connection)?;

        Ok(Some(Self { connection }))
    }

    /// Opens `pv.db` read-only when it exists and has every migration applied, so a command that
    /// only reads state writes nothing, including where `~/.pv` is read-only. `None` means the
    /// caller must use [`Database::open`] to create or migrate it.
    pub fn open_current_read_only(paths: &PvPaths) -> Result<Option<Self>> {
        let Some(database) = Self::open_read_only(paths)? else {
            return Ok(None);
        };
        if !migrations::pending(&database.connection, migrations::DEFAULT_MIGRATIONS)?.is_empty() {
            return Ok(None);
        }

        Ok(Some(database))
    }

    pub(crate) fn open_with_migrations(
        paths: &PvPaths,
        migrations: &[migrations::Migration],
    ) -> Result<Self> {
        fs::ensure_layout(paths)?;

        let database_existed = paths.db().exists();
        let mut connection = Connection::open(paths.db())?;
        fs::secure_database_files(paths)?;
        configure_connection(&connection)?;
        migrations::run(paths, &mut connection, migrations, database_existed)?;
        fs::secure_database_files(paths)?;

        Ok(Self { connection })
    }

    pub fn inspect(&self) -> Result<DatabaseInspection> {
        Ok(DatabaseInspection {
            busy_timeout_ms: self.pragma("busy_timeout")?,
            foreign_keys_enabled: self.pragma("foreign_keys")?,
            journal_mode: self.pragma("journal_mode")?,
            migrations: self.query_all(
                "SELECT printf('%03d:%s', version, name) FROM pv_migrations ORDER BY version",
                |row| Ok(row.get(0)?),
            )?,
            tables: self.query_all(
                "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
                |row| Ok(row.get(0)?),
            )?,
        })
    }

    pub fn start_job(&mut self, kind: &str, scope: &str) -> Result<JobRecord> {
        self.start_job_with_summary(kind, scope, None)
    }

    pub fn start_job_with_summary(
        &mut self,
        kind: &str,
        scope: &str,
        summary: Option<&str>,
    ) -> Result<JobRecord> {
        let started_at = timestamp()?;
        let transaction = self.begin_write()?;
        let job = start_job_in_transaction(&transaction, kind, scope, summary, started_at)?;
        transaction.commit()?;
        Ok(job)
    }

    /// Inserts a hook run with its terminal status and diagnostic outcome atomically.
    /// A skipped or partial success must not resolve an earlier failure.
    pub fn record_hook_run(
        &mut self,
        scope: &str,
        result: std::result::Result<&str, &str>,
        verified: bool,
    ) -> Result<String> {
        let finished_at = timestamp()?;
        let (status, outcome) = terminal_job_status(result);
        let transaction = self.begin_write()?;
        let id = next_job_id(&transaction)?;
        transaction.execute(
            "INSERT INTO jobs (id, kind, scope, status, started_at, finished_at, summary, error)
             VALUES (?1, 'hooks', ?2, ?3, ?4, ?4, ?5, ?6)",
            params![
                id,
                scope,
                status.as_str(),
                finished_at,
                result.ok(),
                result.err()
            ],
        )?;
        let subject = (result.is_err() || verified).then(|| JobDiagnosticSubject::hooks(scope));
        let diagnostic = subject.as_ref().map(|subject| (id.as_str(), subject));
        commit_jobs(transaction, diagnostic, outcome)?;
        Ok(id)
    }

    pub fn complete_job(&mut self, id: &str, summary: &str) -> Result<()> {
        self.finish_job(id, Ok(summary), &[])
    }

    pub fn fail_job(&mut self, id: &str, error: &str) -> Result<()> {
        self.finish_job(id, Err(error), &[])
    }

    /// A failure without an explicit subject uses the job's kind and scope.
    /// Only successful work on the supplied subjects resolves prior failures.
    pub fn finish_job(
        &mut self,
        id: &str,
        result: std::result::Result<&str, &str>,
        subjects: &[JobDiagnosticSubject],
    ) -> Result<()> {
        let (status, outcome) = terminal_job_status(result);
        let finished_at = timestamp()?;
        let transaction = self.connection.transaction()?;
        // Failed hooks keep the log path recorded when the job started.
        let Some(inferred) = query_optional(
            &transaction,
            "UPDATE jobs SET status = ?1, finished_at = ?2,
             summary = COALESCE(?3, summary), error = ?4 WHERE id = ?5
             RETURNING kind, scope",
            params![status.as_str(), finished_at, result.ok(), result.err(), id],
            |row| match result {
                Ok(_) => Ok(None),
                Err(_) => Ok(Some(job_subject_from_row(row)?)),
            },
        )?
        else {
            return Err(StateError::JobNotFound { id: id.to_owned() });
        };
        let subjects = if subjects.is_empty() {
            inferred.as_slice()
        } else {
            subjects
        };
        let diagnostics = subjects.iter().map(|subject| (id, subject));
        commit_jobs(transaction, diagnostics, outcome)
    }

    pub fn fail_running_jobs(&mut self, error: &str) -> Result<usize> {
        // Keep idle startup read-only. Read the actual list under the writer
        // lock so a job completed in the meantime keeps its result.
        const RUNNING: &str = "SELECT id, kind, scope FROM jobs WHERE status = ?1 ORDER BY id";
        let running = JobStatus::Running.as_str();
        if !self.connection.prepare_cached(RUNNING)?.exists([running])? {
            return Ok(0);
        }
        let transaction = self.begin_write()?;
        let jobs = transaction
            .prepare_cached(RUNNING)?
            .query_map([running], |row| {
                Ok((row.get::<_, String>(0)?, job_subject_from_row(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if jobs.is_empty() {
            return Ok(0);
        }
        transaction.execute(
            "UPDATE jobs SET status = ?1, finished_at = ?2,
             error = CASE WHEN kind = 'hooks' AND summary IS NOT NULL
                 THEN ?3 || '; ' || summary ELSE ?3 END WHERE status = ?4",
            params![JobStatus::Failed.as_str(), timestamp()?, error, running],
        )?;
        let diagnostics = jobs.iter().map(|(id, subject)| (id.as_str(), subject));
        commit_jobs(transaction, diagnostics, "failure")?;
        Ok(jobs.len())
    }

    pub fn recent_jobs(&self) -> Result<Vec<JobRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT id, kind, scope, status, started_at, finished_at, summary, error FROM jobs ORDER BY started_at DESC, id DESC LIMIT ?1",
        )?;
        statement
            .query_and_then([RECENT_JOB_LIMIT], job_from_row)?
            .collect()
    }

    /// Reads a job by its accepted ID, including running jobs beyond the history display limit.
    pub fn job(&self, id: &str) -> Result<Option<JobRecord>> {
        query_optional(
            &self.connection,
            "SELECT id, kind, scope, status, started_at, finished_at, summary, error FROM jobs WHERE id = ?1",
            [id],
            job_from_row,
        )
    }

    /// Queued daemon hook runs also have running rows, so terminal runs see them before execution.
    pub fn active_hook_job(&self, scope: &str) -> Result<Option<JobRecord>> {
        query_optional(
            &self.connection,
            "SELECT id, kind, scope, status, started_at, finished_at, summary, error FROM jobs
             WHERE kind = 'hooks' AND scope = ?1 AND status = 'running' ORDER BY id LIMIT 1",
            [scope],
            job_from_row,
        )
    }

    pub fn unresolved_job_failures(&self) -> Result<Vec<UnresolvedJobFailure>> {
        // A single successful system job can cover every Project. Start with failures in
        // the history window and look up later successes by subject, even outside that window.
        let mut statement = self.connection.prepare(
            "WITH recent AS (
                SELECT id, kind, scope, status, started_at, finished_at, summary, error
                FROM jobs ORDER BY started_at DESC, id DESC LIMIT ?1
             )
             SELECT recent.*, failure.sequence, failure.subject_kind, failure.subject_id
             FROM recent LEFT JOIN job_diagnostic_outcomes AS failure
                 ON failure.job_id = recent.id AND failure.outcome = 'failure'
             WHERE recent.status = 'failed'
             ORDER BY failure.sequence DESC, recent.started_at DESC, recent.id DESC",
        )?;
        let runtime_states = self.runtime_observed_states()?;
        let mut success = self.connection.prepare(
            "SELECT 1 FROM job_diagnostic_outcomes
             WHERE subject_kind = ?1 AND subject_id = ?2 AND outcome = 'success' AND sequence > ?3",
        )?;
        let mut unresolved = Vec::new();
        // Read the recovery checks while the failure cursor still holds its SQLite snapshot.
        let mut seen = IndexSet::new();
        let mut rows = statement.query([RECENT_JOB_LIMIT])?;
        while let Some(row) = rows.next()? {
            let job = job_from_row(row)?;
            let sequence: Option<i64> = row.get(8)?;
            // Unsequenced failures follow all recorded outcomes, in recent-job order.
            let subject = if sequence.is_some() {
                JobDiagnosticSubject::from_database(row.get(9)?, row.get(10)?)
            } else {
                JobDiagnosticSubject::from_job_identity(&job.kind, &job.scope)
            };
            if !seen.insert(subject.clone()) {
                continue;
            }
            let (kind, id) = subject.database_identity();
            if !success.exists(params![kind, id, sequence.unwrap_or(0)])?
                && !self.has_newer_healthy_observation(&job, &subject, &runtime_states)?
                && self.failed_project_is_linked(&subject)?
            {
                unresolved.push(UnresolvedJobFailure { job, subject });
            }
        }
        Ok(unresolved)
    }

    /// Whether the Project a failure is about is still linked. After it is unlinked, no later job
    /// could resolve the failure.
    fn failed_project_is_linked(&self, subject: &JobDiagnosticSubject) -> Result<bool> {
        if let JobDiagnosticSubject::Project(project_id) = subject {
            return Ok(self.project_by_id(project_id)?.is_some());
        }
        if let JobDiagnosticSubject::Other { kind, scope } = subject
            && kind == "hooks"
        {
            let components = scope.split(':').collect::<Vec<_>>();
            match components.as_slice() {
                ["project", project_id] => return Ok(self.project_by_id(project_id)?.is_some()),
                // A pre-link prepare failure only matters while its worktree waits to be linked.
                ["worktree", source_project_id, worktree_id] => {
                    let linked = self.connection.prepare(
                        "SELECT 1 FROM projects WHERE source_project_id = ?1 AND worktree_id = ?2",
                    )?.exists([source_project_id, worktree_id])?;
                    return Ok(!linked && self.project_by_id(source_project_id)?.is_some());
                }
                _ => {}
            }
        }
        Ok(true)
    }

    fn has_newer_healthy_observation(
        &self,
        job: &JobRecord,
        subject: &JobDiagnosticSubject,
        runtime_states: &[RuntimeObservedStateRecord],
    ) -> Result<bool> {
        let failure_at = job.finished_at.as_deref().unwrap_or(&job.started_at);
        let healthy_runtime = |runtime: RuntimeSubject| {
            runtime.observation_in(runtime_states).is_some_and(|state| {
                state.observed_at.as_str() > failure_at
                    && (state.status == RuntimeObservedStatus::Running
                        || (runtime != RuntimeSubject::Gateway
                            && state.status == RuntimeObservedStatus::Stopped))
            })
        };
        Ok(match subject {
            JobDiagnosticSubject::GatewayRuntime => healthy_runtime(RuntimeSubject::Gateway),
            JobDiagnosticSubject::Resource(resource) => healthy_runtime(RuntimeSubject::resource(
                &resource.resource_name,
                &resource.track,
            )),
            JobDiagnosticSubject::Project(id) => self
                .connection
                .prepare_cached(
                    "SELECT 1 FROM observed_states
                 WHERE subject_kind = ?1 AND subject_id = ?2 AND observed_at > ?3
                 AND status IN (?4, ?5)",
                )?
                .exists([
                    PROJECT_ENV_OBSERVED_SUBJECT_KIND,
                    id,
                    failure_at,
                    ProjectEnvObservedStatus::Rendered.as_str(),
                    ProjectEnvObservedStatus::Warning.as_str(),
                ])?,
            JobDiagnosticSubject::SystemReconciliation
            | JobDiagnosticSubject::UpdateAssessment
            | JobDiagnosticSubject::Other { .. } => false,
        })
    }

    /// Links a Project. A new Project takes back the slug and data of the Project unlinked at the
    /// same path, or of one whose folder moved here.
    pub fn link_project(&mut self, input: LinkProjectInput) -> Result<LinkProjectResult> {
        validate_link_project_input(&input)?;
        let transaction = self.begin_write()?;
        renew_hook_approvals(&transaction, &input.path)?;
        let mut existing = project_by_path_in_connection(&transaction, &input.path)?;
        let path = input.path.clone();
        let mut moved_from = None;
        if existing.is_none() {
            existing = moved_project_in_connection(&transaction, &path)?;
            if let Some(project) = &existing {
                transaction.execute(
                    "UPDATE projects SET path = ?1 WHERE id = ?2",
                    [path.as_str(), &project.id],
                )?;
                // A repository put at the old path later must be approved again.
                expire_hook_approvals(&transaction, [&project.path])?;
                moved_from = Some(project.path.clone());
            }
        }
        let (project_id, status, restored) = if let Some(project) = existing {
            let status = update_project_link(&transaction, &project, input, None)?;
            (project.id, status, None)
        } else {
            let id = generate_project_id(&transaction)?;
            let base = project_slug_base(&input.path)?;
            let waiting = waiting_projects(&transaction)?;
            let previous = waiting_project_at(&waiting, &input.path);
            let (slug, objects) = take_back(&transaction, previous, &base, false)?;
            insert_project(&transaction, &id, &slug, input, None)?;
            restore_allocations(&transaction, &id, &objects)?;
            restart_cleanup_period(&transaction, &slug)?;
            let restored = previous.map(|previous| RestoredData {
                path: previous.path.clone(),
                objects: objects.len(),
            });
            (id, LinkProjectStatus::Created, restored)
        };
        // The folder is there now, whichever drive held it before.
        transaction.execute(
            "UPDATE projects SET mount_point = ?1, missing_since = NULL WHERE id = ?2",
            params![fs::mount_point(&path).map(Utf8Path::as_str), project_id],
        )?;
        let project = require_project(&transaction, &project_id)?;
        transaction.commit()?;

        Ok(LinkProjectResult {
            status,
            project,
            moved_from,
            restored,
        })
    }

    /// Starts the waiting period over for the data that linking `path` takes back, and for that of
    /// its worktrees, so it outlasts the hooks that run before the link.
    pub fn restart_cleanup_period(&mut self, path: &Utf8Path) -> Result<()> {
        let transaction = self.begin_write()?;
        let waiting = waiting_projects(&transaction)?;
        let slug = match waiting_project_at(&waiting, path) {
            Some(previous) => previous.slug.clone(),
            // Its worktrees may still have left data, which they find by the slug the link picks.
            None => generate_project_slug(&transaction, &project_slug_base(path)?, false)?,
        };
        restart_cleanup_period(&transaction, &slug)?;

        Ok(transaction.commit()?)
    }

    /// Unlinks a Project at the user's request, and with a source also its discovered Projects.
    /// Every allocation object they owned, on any track, waits on the cleanup list, where linking
    /// the Project again takes it back. Unlinking a discovered worktree Project also stops PV from
    /// discovering that worktree again. Lists the unlinked Projects, the chosen one first.
    pub fn unlink_project(&mut self, project_id: &str) -> Result<Vec<UnlinkedProject>> {
        let transaction = self.begin_write()?;
        let project = require_project(&transaction, project_id)?;
        if let Some(worktree) = &project.worktree {
            transaction.execute(
                "INSERT OR IGNORE INTO worktree_opt_outs (source_project_id, worktree_id)
                VALUES (?1, ?2)",
                params![worktree.source_project_id, worktree.worktree_id],
            )?;
        }
        let mut unlinked = Vec::new();
        for project in
            iter::once(project).chain(discovered_projects_in_connection(&transaction, project_id)?)
        {
            let objects = queue_cleanups(&transaction, &project, CleanupReason::Unlinked)?;
            unlinked.push(UnlinkedProject { project, objects });
        }
        delete_project(&transaction, project_id)?;
        let paths = unlinked.iter().map(|unlinked| &unlinked.project.path);
        expire_hook_approvals(&transaction, paths)?;
        transaction.commit()?;

        Ok(unlinked)
    }

    /// Keeps a linked Project linked until the guard is dropped. The guard holds the database's one
    /// write lock, so drop it soon.
    pub fn hold_linked(&mut self, project_id: &str) -> Result<impl Sized> {
        let transaction = self.begin_write()?;
        require_project(&transaction, project_id)?;
        Ok(transaction)
    }

    /// Unlinks a discovered worktree Project whose Git worktree is gone, and lists every
    /// allocation object it owned, on any track, for deletion. Its slug and generated names stay
    /// reserved until each object is deleted.
    pub fn remove_discovered_project(&mut self, project_id: &str) -> Result<()> {
        let transaction = self.begin_write()?;
        let project = require_project(&transaction, project_id)?;
        queue_cleanups(&transaction, &project, CleanupReason::WorktreeRemoved)?;
        delete_project(&transaction, project_id)?;
        Ok(transaction.commit()?)
    }

    /// Links a Git worktree of a source Project as its own Project. The slug is
    /// `<source-slug>-<worktree-name>` with the first numeric suffix that leaves both the slug and
    /// `<slug>.test` free, and a served Project's hostname is that `<slug>.test`. A worktree whose
    /// Project was unlinked with its source, or removed while its checkout was missing, takes back
    /// its slug and data instead.
    pub fn link_discovered_project(
        &mut self,
        input: LinkDiscoveredProjectInput,
    ) -> Result<ProjectRecord> {
        validate_project_path("path", &input.path)?;
        validate_project_path("config path", &input.config_path)?;
        validate_worktree_id(&input.worktree_id)?;
        let transaction = self.begin_write()?;
        let source = require_project(&transaction, &input.source_project_id)?;
        let project_id = generate_project_id(&transaction)?;
        let base = discovered_project_slug_base(&source, &input.worktree_name);
        let waiting = waiting_projects(&transaction)?;
        // Git can register another worktree at a removed one's path, but never with its ID: Git
        // deletes the ID with the entry.
        let registered = |previous: &&WaitingProject| {
            previous
                .worktree
                .as_ref()
                .is_some_and(|(worktree_id, source_slug)| {
                    *worktree_id == input.worktree_id && *source_slug == source.slug
                })
        };
        // The same folder may also have been linked by hand and unlinked again.
        let previous = waiting.iter().find(registered).or_else(|| {
            waiting
                .iter()
                .find(|previous| previous.worktree.is_none() && previous.path == input.path)
        });
        let (project_slug, objects) = take_back(&transaction, previous, &base, true)?;
        renew_hook_approvals(&transaction, &input.path)?;
        let link = LinkProjectInput {
            path: input.path.clone(),
            original_path: input.path,
            serve_as: (input.mode == ProjectMode::Served).then(|| format!("{project_slug}.test")),
            config_path: input.config_path,
            desired_php_track: None,
        };
        insert_project(
            &transaction,
            &project_id,
            &project_slug,
            link,
            Some((&input.source_project_id, &input.worktree_id)),
        )?;
        restore_allocations(&transaction, &project_id, &objects)?;
        let project = require_project(&transaction, &project_id)?;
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
    ) -> Result<()> {
        validate_project_path("path", path)?;
        validate_project_path("config path", config_path)?;
        // The new folder may be on another drive.
        let moved = self.connection.execute(
            "UPDATE projects
            SET path = ?1,
                original_path = ?1,
                config_path = ?2,
                mount_point = NULL,
                updated_at = ?3
            WHERE id = ?4 AND source_project_id IS NOT NULL",
            params![
                path.as_str(),
                config_path.as_str(),
                timestamp()?,
                project_id
            ],
        )?;
        require_project_match(project_id, moved != 0)
    }

    /// The linked Project whose folder moved to `path`, which linking `path` follows.
    pub fn moved_project(&self, path: &Utf8Path) -> Result<Option<ProjectRecord>> {
        moved_project_in_connection(&self.connection, path)
    }

    /// Records when a Project's folder went missing, or `None` once that no longer holds.
    pub fn record_missing_since(
        &mut self,
        project_id: &str,
        since: Option<OffsetDateTime>,
    ) -> Result<()> {
        let recorded = self.connection.execute(
            "UPDATE projects SET missing_since = ?1 WHERE id = ?2",
            params![since.map(format_timestamp).transpose()?, project_id],
        )?;
        require_project_match(project_id, recorded != 0)
    }

    /// Remembers where the drive holding a Project's folder is mounted. While the folder is missing
    /// or that drive isn't mounted, the last known place stays: a Project at the top of a drive may
    /// leave an empty mount folder at its path.
    pub fn record_mount_point(&mut self, project: &ProjectRecord) -> Result<()> {
        if let Some(mount_point) = fs::mount_point(&project.path) {
            let mounted = drive_is_mounted_in_connection(&self.connection, &project.id)?;
            self.connection.execute(
                "UPDATE projects SET mount_point = ?1
                WHERE id = ?2 AND mount_point IS NOT ?1 AND (mount_point IS NULL OR ?3)",
                params![mount_point.as_str(), project.id, mounted],
            )?;
        }

        Ok(())
    }

    /// Whether the drive that held a Project's folder is mounted, so a missing folder was deleted or
    /// moved. PV can't tell for a Project whose folder it never saw.
    pub fn drive_is_mounted(&self, project_id: &str) -> Result<bool> {
        drive_is_mounted_in_connection(&self.connection, project_id)
    }

    pub fn discovered_projects(&self, source_project_id: &str) -> Result<Vec<ProjectRecord>> {
        discovered_projects_in_connection(&self.connection, source_project_id)
    }

    /// Worktrees the user unlinked. Discovery skips them until Git drops them.
    pub fn worktree_opt_outs(&self) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let mut statement = self
            .connection
            .prepare("SELECT source_project_id, worktree_id FROM worktree_opt_outs")?;
        let mut opt_outs = BTreeMap::<_, BTreeSet<_>>::new();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            opt_outs.entry(row.get(0)?).or_default().insert(row.get(1)?);
        }
        Ok(opt_outs)
    }

    /// Drops an opt-out once Git no longer registers its worktree.
    pub fn forget_worktree_opt_out(
        &mut self,
        source_project_id: &str,
        worktree_id: &str,
    ) -> Result<()> {
        self.connection.execute(
            "DELETE FROM worktree_opt_outs WHERE source_project_id = ?1 AND worktree_id = ?2",
            params![source_project_id, worktree_id],
        )?;

        Ok(())
    }

    /// The commands not yet approved for `folder`, in their order and without repeats. Approvals
    /// that expired after their last Project was unlinked don't count.
    pub fn unapproved_hook_commands<'a>(
        &self,
        folder: &Utf8Path,
        commands: impl IntoIterator<Item = &'a String>,
    ) -> Result<Vec<String>> {
        let mut approved = self.connection.prepare(
            "SELECT 1 FROM hook_approvals
            WHERE folder = ?1 AND command = ?2 AND (unlinked_at IS NULL OR unlinked_at > ?3)",
        )?;
        let expired = expired_hook_approval_timestamp()?;
        let mut unapproved = Vec::new();
        for command in commands {
            if !unapproved.contains(command)
                && !approved.exists(params![folder.as_str(), command, expired])?
            {
                unapproved.push(command.clone());
            }
        }

        Ok(unapproved)
    }

    /// Records approval of each exact command for `folder`. Existing approvals are kept, and stop
    /// expiring.
    pub fn approve_hook_commands<'a>(
        &mut self,
        folder: &Utf8Path,
        commands: impl IntoIterator<Item = &'a String>,
    ) -> Result<()> {
        let approved_at = timestamp()?;
        let transaction = self.begin_write()?;
        for command in commands {
            transaction.execute(
                "INSERT INTO hook_approvals (folder, command, approved_at)
                VALUES (?1, ?2, ?3)
                ON CONFLICT(folder, command) DO UPDATE SET unlinked_at = NULL",
                params![folder.as_str(), command, approved_at],
            )?;
        }
        transaction.commit()?;

        Ok(())
    }

    /// Allocation objects no linked Project owns that PV still has to delete, due or not. The latest
    /// failure is last, so objects PV can't delete don't use up every job.
    pub fn pending_cleanups(&self) -> Result<Vec<PendingCleanupRecord>> {
        self.query_all(
            select_pending_cleanups!(
                "ORDER BY last_failed_at, resource_name, track, generated_name"
            ),
            pending_cleanup_from_row,
        )
    }

    pub fn cleanup_delay(&self) -> Result<CleanupDelay> {
        cleanup_delay_in_connection(&self.connection)
    }

    pub fn record_cleanup_delay(&mut self, delay: CleanupDelay) -> Result<()> {
        let minutes = match delay {
            CleanupDelay::Minutes(minutes) => Some(minutes),
            CleanupDelay::Never => None,
        };
        self.connection.execute(
            "INSERT INTO cleanup_delay (id, minutes) VALUES (1, ?1)
            ON CONFLICT(id) DO UPDATE SET minutes = excluded.minutes",
            [minutes],
        )?;
        Ok(())
    }

    /// Makes the given entries due now, and returns how many that is. An entry that is gone, or was
    /// queued again since it was read, is left alone: the user agreed to delete what they were
    /// shown. A past failure is forgotten, so each object gets a new attempt.
    pub fn request_cleanups(&mut self, cleanups: &[PendingCleanupRecord]) -> Result<usize> {
        let transaction = self.begin_write()?;
        let mut requested = 0;
        for cleanup in cleanups {
            requested += transaction
                .prepare_cached(
                    "UPDATE pending_cleanups
                    SET requested = requested + 1, last_error = NULL, last_failed_at = NULL
                    WHERE resource_name = ?1 AND track = ?2 AND generated_name = ?3
                        AND created_at = ?4",
                )?
                .execute(params![
                    cleanup.resource_name,
                    cleanup.track,
                    cleanup.generated_name,
                    format_timestamp(cleanup.queued_at)?,
                ])?;
        }
        transaction.commit()?;
        Ok(requested)
    }

    /// Claims a listed object right before PV deletes it. From then on nothing may hand the object
    /// back to a Project, even if the deletion fails partway. Returns `None` if the entry is
    /// gone, was queued again or is no longer due. The returned entry covers every manual
    /// request up to this claim, including those made while the track was starting.
    pub fn begin_cleanup(
        &mut self,
        cleanup: &PendingCleanupRecord,
        now: OffsetDateTime,
    ) -> Result<Option<PendingCleanupRecord>> {
        let key = [
            &cleanup.resource_name,
            &cleanup.track,
            &cleanup.generated_name,
        ];
        let transaction = self.begin_write()?;
        let delay = cleanup_delay_in_connection(&transaction)?;
        let due = transaction
            .prepare_cached(select_pending_cleanups!(
                "WHERE resource_name = ?1 AND track = ?2 AND generated_name = ?3"
            ))?
            .query_and_then(key, pending_cleanup_from_row)?
            .next()
            .transpose()?
            .filter(|current| current.queued_at == cleanup.queued_at && current.is_due(delay, now));
        if due.is_some() {
            transaction.execute(
                "UPDATE pending_cleanups SET started = 1
                WHERE resource_name = ?1 AND track = ?2 AND generated_name = ?3",
                key,
            )?;
            transaction.commit()?;
        }
        Ok(due)
    }

    /// Forgets cleanups whose names a linked Project owns again, on its current track or as a
    /// retired allocation, so cleanup never deletes that Project's object. Only a previous PV
    /// version, which ignores the list, hands one out.
    pub fn forget_reclaimed_cleanups(&mut self) -> Result<()> {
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

    /// The names of every other object PV has recorded on the cleanup's track. A test copy or a
    /// Redis key can match the cleanup's name and still belong to one of these.
    pub fn other_recorded_names(&self, cleanup: &PendingCleanupRecord) -> Result<Vec<String>> {
        Ok(self
            .connection
            .prepare_cached(select_recorded_names!(
                "AND generated_name <> ?3 ORDER BY generated_name"
            ))?
            .query_map(
                [
                    &cleanup.resource_name,
                    &cleanup.track,
                    &cleanup.generated_name,
                ],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Forgets a cleanup whose object is deleted, which also frees its names.
    pub fn complete_cleanup(&mut self, cleanup: &PendingCleanupRecord) -> Result<()> {
        self.connection.execute(
            "DELETE FROM pending_cleanups
            WHERE resource_name = ?1 AND track = ?2 AND generated_name = ?3",
            params![cleanup.resource_name, cleanup.track, cleanup.generated_name],
        )?;

        Ok(())
    }

    /// Records a failure only while it still belongs to the same entry and manual request.
    /// A missing track has no attempt time, so installing it lets PV try immediately.
    pub fn record_cleanup_failure(
        &mut self,
        cleanup: &PendingCleanupRecord,
        error: &str,
        tried_at: Option<OffsetDateTime>,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE pending_cleanups
            SET last_error = ?4, last_failed_at = ?5
            WHERE resource_name = ?1 AND track = ?2 AND generated_name = ?3
                AND created_at = ?6 AND requested = ?7",
            params![
                cleanup.resource_name,
                cleanup.track,
                cleanup.generated_name,
                error,
                tried_at.map(format_timestamp).transpose()?,
                format_timestamp(cleanup.queued_at)?,
                cleanup.request_version,
            ],
        )?;

        Ok(())
    }

    pub fn validate_project_primary_hostname(
        &self,
        project_id: &str,
        primary_hostname: &str,
    ) -> Result<()> {
        validate_project_hostname_owner(&self.connection, project_id, primary_hostname)
    }

    pub fn validate_project_proxy_port(&self, project_id: &str, port: u16) -> Result<()> {
        validate_project_proxy_port_owner(&self.connection, project_id, port)
    }

    pub fn replace_project_php_runtime(
        &mut self,
        project_id: &str,
        runtime: &ProjectPhpRuntimeInput,
    ) -> Result<ProjectRecord> {
        EncodedPhpRuntime::encode(Some(runtime))?.write(&self.connection, project_id)?;

        self.require_project(project_id)
    }

    /// Records a full Project apply and atomically admits setup on a discovered first success
    /// when `setup_hook_log` is supplied. Returns the committed setup job ID for runner handoff.
    pub fn finalize_project_reconciliation(
        &mut self,
        input: ProjectReconciliationStateInput,
    ) -> Result<(ProjectRecord, Option<String>)> {
        // Read the link under the write lock so a concurrent relink keeps its hostname and original path.
        let transaction = self.begin_write()?;
        let project = require_project(&transaction, &input.project_id)?;
        let proxy_port = input
            .proxy_port
            .filter(|_| input.mode == ProjectMode::Served);
        if proxy_port.is_some() && input.php_runtime.is_some() {
            return Err(StateError::ProjectProxyRuntimeConflict {
                project_id: input.project_id,
            });
        }
        let link = LinkProjectInput {
            path: project.path.clone(),
            original_path: project.original_path.clone(),
            serve_as: (input.mode == ProjectMode::Served).then(|| project.hostname_or_default()),
            config_path: input.config_path,
            desired_php_track: input
                .php_runtime
                .as_ref()
                .map(|runtime| runtime.track.clone()),
        };
        validate_link_project_input(&link)?;
        validate_project_env_warnings(&input.env_warnings)?;
        let runtime = EncodedPhpRuntime::encode(input.php_runtime.as_ref())?;

        update_project_link(&transaction, &project, link, Some(runtime))?;
        if let Some(port) = proxy_port {
            validate_project_proxy_port_owner(&transaction, &project.id, port)?;
        }
        transaction.execute(
            "UPDATE projects SET proxy_port = ?1, first_reconciled_at = COALESCE(first_reconciled_at, ?2)
             WHERE id = ?3",
            params![proxy_port, timestamp()?, project.id],
        )?;
        record_project_env_observed_snapshot_in_transaction(
            &transaction,
            &project.id,
            input.env_status,
            input.env_message.as_deref(),
            &input.env_warnings,
        )?;
        // Only a worktree held at the start of this transaction can queue setup.
        let setup_job = if project.is_held()
            && let Some(log) = input.setup_hook_log
        {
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
        let project = require_project(&transaction, &project.id)?;
        transaction.commit()?;

        Ok((project, setup_job))
    }

    pub fn project_by_id(&self, project_id: &str) -> Result<Option<ProjectRecord>> {
        project_by_id_in_connection(&self.connection, project_id)
    }

    pub fn require_project(&self, project_id: &str) -> Result<ProjectRecord> {
        require_project(&self.connection, project_id)
    }

    pub fn project_by_path(&self, path: &Utf8Path) -> Result<Option<ProjectRecord>> {
        project_by_path_in_connection(&self.connection, path)
    }

    pub fn project_by_hostname(&self, hostname: &str) -> Result<Option<ProjectRecord>> {
        query_optional(
            &self.connection,
            select_projects!(
                "INNER JOIN project_hostnames ON project_hostnames.project_id = projects.id
                WHERE project_hostnames.hostname = ?1"
            ),
            [hostname],
            project_from_row,
        )
    }

    pub fn project_by_slug(&self, slug: &str) -> Result<Option<ProjectRecord>> {
        query_optional(
            &self.connection,
            select_projects!("WHERE project_slug = ?1"),
            [slug],
            project_from_row,
        )
    }

    /// The nearest linked Project at or above `path`, within the Git checkout holding `path`. A
    /// linked worktree, submodule or nested repository inside a linked Project never resolves to
    /// that Project.
    pub fn nearest_project_for_path(&self, path: &Utf8Path) -> Result<Option<ProjectRecord>> {
        // SQLite compares the stored path as text. Match path components even with a trailing
        // slash or a "." component, without requiring the directory to still exist.
        let path = path.components().collect::<Utf8PathBuf>();
        let checkout_root = fs::git_checkout_root(&path)?;

        for ancestor in path.ancestors() {
            if let Some(project) = self.project_by_path(ancestor)? {
                return Ok(Some(project));
            }
            if Some(ancestor) == checkout_root {
                break;
            }
        }
        Ok(None)
    }

    pub fn projects(&self) -> Result<Vec<ProjectRecord>> {
        self.query_all(select_projects!("ORDER BY project_slug"), project_from_row)
    }

    pub fn global_php_default_track(&self) -> Result<Option<String>> {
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

    pub fn record_global_php_default_track(&mut self, track: &str) -> Result<()> {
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

    pub fn initialize_global_php_default_track(&mut self, track: &str) -> Result<()> {
        validate_concrete_track(track)?;
        self.connection.execute(
            "INSERT INTO global_php_default_track (id, track, updated_at)
             VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO NOTHING",
            params![track, timestamp()?],
        )?;

        Ok(())
    }

    /// Returns the requirements withdrawn by this change, so the caller can
    /// deactivate their allocations using the old tracks.
    pub fn replace_project_managed_resources<'a>(
        &mut self,
        project_id: &str,
        requirements: impl IntoIterator<Item = &'a ResourceTrack>,
    ) -> Result<Vec<ResourceTrack>> {
        let requirements = requirements.into_iter().collect::<Vec<_>>();
        let mut desired_resources = BTreeSet::new();
        for requirement in &requirements {
            validate_resource_track(&requirement.resource_name, &requirement.track)?;
            if !desired_resources.insert(requirement.resource_name.as_str()) {
                return Err(StateError::InvalidManagedResourceIdentity {
                    kind: "name",
                    value: requirement.resource_name.clone(),
                });
            }
        }

        let transaction = self.begin_write()?;
        ensure_project_exists_in_transaction(&transaction, project_id)?;
        let mut removed = project_managed_resources_in_connection(&transaction, project_id)?;
        // Avoid firing the usage-count triggers for every Project on every reconciliation.
        if removed.len() == requirements.len()
            && removed.iter().all(|track| requirements.contains(&track))
        {
            transaction.commit()?;
            return Ok(Vec::new());
        }

        let updated_at = timestamp()?;
        removed.retain(|record| !desired_resources.contains(record.resource_name.as_str()));
        for requirement in requirements {
            let key = requirement.key();
            TrackIntent::Demand.write(&transaction, key, &updated_at)?;
            let (resource_name, track) = key;
            transaction.execute(
                "INSERT INTO project_managed_resources (
                    project_id, resource_name, track, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?4)
                ON CONFLICT(project_id, resource_name) DO UPDATE SET
                    track = excluded.track,
                    updated_at = excluded.updated_at",
                params![project_id, resource_name, track, updated_at],
            )?;
        }
        for record in &removed {
            transaction.execute(
                "DELETE FROM project_managed_resources WHERE project_id = ?1 AND resource_name = ?2",
                params![project_id, record.resource_name],
            )?;
        }
        recalculate_managed_resource_usage_counts_in_transaction(&transaction)?;
        transaction.commit()?;
        Ok(removed)
    }

    pub fn project_managed_resources(&self, project_id: &str) -> Result<Vec<ResourceTrack>> {
        project_managed_resources_in_connection(&self.connection, project_id)
    }

    pub fn projects_demanding_managed_resource_track(
        &self,
        resource_name: &str,
        track: &str,
    ) -> Result<Vec<ProjectRecord>> {
        validate_resource_track(resource_name, track)?;
        let mut statement = self.connection.prepare(select_projects!(
            "INNER JOIN project_managed_resources
                ON project_managed_resources.project_id = projects.id
            WHERE project_managed_resources.resource_name = ?1
            AND project_managed_resources.track = ?2
            ORDER BY projects.project_slug"
        ))?;
        statement
            .query_and_then([resource_name, track], project_from_row)?
            .collect()
    }

    pub fn php_runtime_is_demanded(&self, runtime_key: &str) -> Result<bool> {
        validate_php_runtime_key(runtime_key)?;
        let mut statement = self.connection.prepare(
            "SELECT id, desired_php_track, desired_php_loaded_extensions_json
            FROM projects
            WHERE serves_http = 1
            AND proxy_port IS NULL
            AND desired_php_track IS NOT NULL
            AND NOT (source_project_id IS NOT NULL AND first_reconciled_at IS NULL)",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let (project_id, track, loaded_extensions_json): (String, String, String) =
                row.try_into()?;
            let loaded_extensions =
                PhpExtensions::Loaded.parse(&project_id, &loaded_extensions_json)?;
            if php_runtime_key(&track, &loaded_extensions)? == runtime_key {
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub fn request_managed_resource_install(
        &mut self,
        resource_name: &str,
        track: &str,
    ) -> Result<ManagedResourceTrackRecord> {
        validate_resource_track(resource_name, track)?;

        TrackIntent::Install.write(&self.connection, (resource_name, track), &timestamp()?)?;
        self.managed_resource_track(resource_name, track)
    }

    pub fn record_default_managed_resource_track(
        &mut self,
        resource_name: &str,
        track: &str,
    ) -> Result<()> {
        validate_resource_track(resource_name, track)?;

        self.connection.execute(
            "INSERT INTO managed_resource_tracks (resource_name, track, desired_state, updated_at)
             SELECT ?1, ?2, ?3, ?4
             WHERE NOT EXISTS (
                 SELECT 1 FROM managed_resource_tracks WHERE resource_name = ?1
             )",
            params![resource_name, track, Installed.as_str(), timestamp()?],
        )?;

        Ok(())
    }

    pub fn record_managed_resource_tracks_desired(
        &mut self,
        tracks: &[ResourceTrack],
    ) -> Result<Vec<ManagedResourceTrackRecord>> {
        let transaction = self.write_track_intents(tracks, TrackIntent::Demand)?;
        let records = read_tracks(&transaction, tracks)?;
        transaction.commit()?;
        Ok(records)
    }

    pub fn record_managed_resource_tracks_removal_intent(
        &mut self,
        tracks: &[ResourceTrack],
        prune: bool,
        force: bool,
    ) -> Result<Vec<ManagedResourceTrackRecord>> {
        self.write_track_intents(tracks, TrackIntent::Remove { prune, force })?
            .commit()?;
        read_tracks(&self.connection, tracks)
    }

    /// Forgets which release a track has, before its files are deleted. The row and its intent
    /// stay, so setup doesn't bring an uninstalled service back.
    pub fn forget_managed_resource_track_release(
        &mut self,
        resource_name: &str,
        track: &str,
    ) -> Result<()> {
        validate_resource_track(resource_name, track)?;

        self.connection.execute(
            "UPDATE managed_resource_tracks
            SET installed_version = NULL, current_artifact_path = NULL, updated_at = ?3
            WHERE resource_name = ?1 AND track = ?2
            AND (installed_version IS NOT NULL OR current_artifact_path IS NOT NULL)",
            params![resource_name, track, timestamp()?],
        )?;
        Ok(())
    }

    /// Records that a removed track's data is gone. New data gets new credentials, and files that
    /// appear at the pruned paths later aren't deleted again.
    pub fn finish_managed_resource_track_prune(
        &mut self,
        resource_name: &str,
        track: &str,
    ) -> Result<()> {
        validate_resource_track(resource_name, track)?;

        self.connection.execute(
            "UPDATE managed_resource_tracks
            SET env_json = '{}', removal_prune = 0, updated_at = ?3
            WHERE resource_name = ?1 AND track = ?2",
            params![resource_name, track, timestamp()?],
        )?;
        Ok(())
    }

    // Project demand reads its records inside the same transaction. Explicit removal
    // persists the request before reading the resulting state.
    fn write_track_intents(
        &mut self,
        tracks: &[ResourceTrack],
        intent: TrackIntent,
    ) -> Result<Transaction<'_>> {
        for track in tracks {
            validate_resource_track(&track.resource_name, &track.track)?;
        }
        let updated_at = timestamp()?;
        let transaction = self.begin_write()?;
        for track in tracks {
            intent.write(&transaction, track.key(), &updated_at)?;
        }
        Ok(transaction)
    }

    pub fn record_managed_resource_track_installed(
        &mut self,
        resource_name: &str,
        track: &str,
        installed_version: &str,
        current_artifact_path: &Utf8Path,
    ) -> Result<ManagedResourceTrackRecord> {
        validate_resource_track(resource_name, track)?;
        validate_managed_resource_identity("artifact version", installed_version)?;

        write_track_install(
            &self.connection,
            &ManagedResourceTrackInstallInput {
                resource_name,
                track,
                installed_version,
                current_artifact_path,
            },
            false,
            &timestamp()?,
        )?;
        self.managed_resource_track(resource_name, track)
    }

    pub fn record_managed_resource_tracks_desired_and_installed(
        &mut self,
        installs: &[ManagedResourceTrackInstallInput<'_>],
    ) -> Result<Vec<ManagedResourceTrackRecord>> {
        self.write_track_installs(installs, true)?;
        installs
            .iter()
            .map(|install| self.managed_resource_track(install.resource_name, install.track))
            .collect()
    }

    /// Record the active releases together without changing pending removal requests.
    pub fn record_managed_resource_tracks_installed(
        &mut self,
        installs: &[ManagedResourceTrackInstallInput<'_>],
    ) -> Result<()> {
        self.write_track_installs(installs, false)
    }

    fn write_track_installs(
        &mut self,
        installs: &[ManagedResourceTrackInstallInput<'_>],
        set_desired: bool,
    ) -> Result<()> {
        for install in installs {
            validate_resource_track(install.resource_name, install.track)?;
            validate_managed_resource_identity("artifact version", install.installed_version)?;
        }

        let updated_at = timestamp()?;
        let transaction = self.begin_write()?;
        for install in installs {
            write_track_install(&transaction, install, set_desired, &updated_at)?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn record_managed_resource_track_env_context(
        &mut self,
        resource_name: &str,
        track: &str,
        env: &EnvContextValues,
    ) -> Result<ManagedResourceTrackRecord> {
        validate_resource_track(resource_name, track)?;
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
                Installed.as_str(),
                env_json,
                updated_at,
            ],
        )?;

        self.managed_resource_track(resource_name, track)
    }

    pub fn managed_resource_tracks(&self) -> Result<Vec<ManagedResourceTrackRecord>> {
        self.query_all(
            "SELECT resource_name, track, desired_state, installed_version,
                current_artifact_path, env_json, usage_count, removal_prune, removal_force, updated_at
            FROM managed_resource_tracks
            ORDER BY resource_name, track",
            managed_resource_track_from_row,
        )
    }

    /// Each pair maps the allocation name in pv.yml to its generated name on the service.
    pub fn replace_project_resource_allocations(
        &mut self,
        project_id: &str,
        resource_name: &str,
        track: &str,
        allocations: &[(&str, &str)],
    ) -> Result<()> {
        validate_resource_allocation_group(resource_name, track, allocations)?;
        let transaction = self.begin_write()?;
        ensure_project_exists_in_transaction(&transaction, project_id)?;
        let updated_at = timestamp()?;
        // A name this Project left on the track earlier reconnects to its own object there. Any
        // other owner of the name, active or retired, is a collision: two Project slugs and
        // allocation names can generate the same name.
        let claim_name = |name: &str| {
            transaction.execute(
                "DELETE FROM retired_resource_allocations
                WHERE project_id = ?1
                AND resource_name = ?2
                AND track = ?3
                AND generated_name = ?4",
                params![project_id, resource_name, track, name],
            )?;
            ensure_name_available(&transaction, resource_name, track, name)
        };
        let existing = project_allocations(&transaction, project_id, resource_name)?;
        let mut remaining = existing
            .iter()
            .map(|record| (record.allocation_name.as_str(), record))
            .collect::<BTreeMap<_, _>>();

        for &(name, generated) in allocations {
            if let Some(existing) = remaining.remove(name) {
                if existing.track != track {
                    claim_name(&existing.generated_name)?;
                    // The object on the previous track stays in place, so keep a record of it
                    // for cleanup.
                    transaction.execute(
                        "INSERT INTO retired_resource_allocations
                         (project_id, resource_name, track, generated_name, retired_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            project_id,
                            resource_name,
                            existing.track,
                            existing.generated_name,
                            updated_at,
                        ],
                    )?;
                }
                let ready = existing.status == ResourceAllocationStatus::Ready;
                let status = if existing.track == track && ready {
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
                    params![track, status.as_str(), updated_at, existing.id],
                )?;
            } else {
                claim_name(generated)?;

                let id = next_resource_allocation_id(&transaction)?;
                transaction.execute(
                    "INSERT INTO resource_allocations (
                        id, project_id, resource_name, track, allocation_name, generated_name,
                        env_json, status, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', ?7, ?8, ?8)",
                    params![
                        id,
                        project_id,
                        resource_name,
                        track,
                        name,
                        generated,
                        ResourceAllocationStatus::Desired.as_str(),
                        updated_at,
                    ],
                )?;
            }
        }

        for existing in remaining.into_values() {
            if existing.status != ResourceAllocationStatus::Inactive {
                transaction.execute(
                    "UPDATE resource_allocations SET status = ?1, updated_at = ?2 WHERE id = ?3",
                    params![
                        ResourceAllocationStatus::Inactive.as_str(),
                        updated_at,
                        existing.id
                    ],
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn invalidate_project_resource_allocation_readiness(
        &mut self,
        project_id: &str,
        resource_name: &str,
        track: &str,
    ) -> Result<()> {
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
        allocation: &ResourceAllocationRecord,
        env: &EnvContextValues,
    ) -> Result<ResourceAllocationRecord> {
        self.write_ready_allocation(allocation, ResourceAllocationStatus::Desired, env)
    }

    /// Publish a newly provisioned allocation or refresh an existing one's connection details.
    /// Match the observed status in SQL so stale provisioning cannot revive an inactive allocation.
    pub fn reconcile_allocation_env(
        &mut self,
        allocation: &ResourceAllocationRecord,
        env: &EnvContextValues,
    ) -> Result<()> {
        match allocation.status {
            ResourceAllocationStatus::Desired => {}
            ResourceAllocationStatus::Ready if allocation.env != *env => {}
            _ => return Ok(()),
        }
        self.write_ready_allocation(allocation, allocation.status, env)?;
        Ok(())
    }

    fn write_ready_allocation(
        &mut self,
        allocation: &ResourceAllocationRecord,
        expected: ResourceAllocationStatus,
        env: &EnvContextValues,
    ) -> Result<ResourceAllocationRecord> {
        let ResourceAllocationRecord {
            project_id,
            resource_name,
            track,
            allocation_name,
            ..
        } = allocation;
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
                expected.as_str(),
            ],
        )?;
        let record = self.resource_allocation(project_id, resource_name, allocation_name, None)?;
        if updated == 0 {
            return Err(StateError::ResourceAllocationNotDesired {
                project_id: project_id.clone(),
                resource: resource_name.clone(),
                track: track.clone(),
                allocation: allocation_name.clone(),
            });
        }

        Ok(record)
    }

    pub fn resource_allocation(
        &self,
        project_id: &str,
        resource_name: &str,
        allocation_name: &str,
        expected_track: Option<&str>,
    ) -> Result<ResourceAllocationRecord> {
        query_optional(
            &self.connection,
            select_allocations!("AND allocation_name = ?3"),
            [project_id, resource_name, allocation_name],
            resource_allocation_from_row,
        )?
        .filter(|record| expected_track.is_none_or(|track| record.track == track))
        .ok_or_else(|| StateError::ResourceAllocationNotFound {
            project_id: project_id.to_string(),
            resource: resource_name.to_string(),
            allocation: allocation_name.to_string(),
        })
    }

    pub fn resource_allocations(
        &self,
        project_id: &str,
        resource_name: &str,
    ) -> Result<Vec<ResourceAllocationRecord>> {
        project_allocations(&self.connection, project_id, resource_name)
    }

    pub fn project_env_context(&self, project_id: &str) -> Result<ProjectEnvStateContext> {
        let project = self.require_project(project_id)?;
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
        warnings: &[ProjectEnvWarning],
    ) -> Result<ProjectEnvObservedStateRecord> {
        validate_project_env_warnings(warnings)?;
        let transaction = self.begin_write()?;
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
    ) -> Result<Option<ProjectEnvObservedStateRecord>> {
        query_optional(
            &self.connection,
            "SELECT subject_id, status, message, observed_at
             FROM observed_states WHERE subject_kind = ?1 AND subject_id = ?2",
            [PROJECT_ENV_OBSERVED_SUBJECT_KIND, project_id],
            |row| self.project_env_observed_from_row(row, row.get(0)?),
        )
    }

    /// System status lists only Projects with missing, pending or unsuccessful env renders.
    pub fn project_env_issues(&self) -> Result<Vec<ProjectEnvIssue>> {
        let mut statement = self.connection.prepare(
            "SELECT env.subject_id, env.status, env.message, env.observed_at,
                    projects.serves_http, projects.project_slug, projects.primary_hostname,
                    projects.path, projects.missing_since, projects.source_project_id IS NOT NULL
             FROM projects LEFT JOIN observed_states AS env
                ON env.subject_kind = ?1 AND env.subject_id = projects.id
             WHERE env.status IS NULL OR env.status != ?2
             ORDER BY projects.project_slug",
        )?;
        let mut rows = statement.query([
            PROJECT_ENV_OBSERVED_SUBJECT_KIND,
            ProjectEnvObservedStatus::Rendered.as_str(),
        ])?;
        let mut issues = Vec::new();
        while let Some(row) = rows.next()? {
            let observed = row
                .get::<_, Option<String>>(0)?
                .map(|id| self.project_env_observed_from_row(row, id))
                .transpose()?;
            issues.push(ProjectEnvIssue {
                mode: ProjectMode::from_database(row.get(4)?)?,
                slug: row.get(5)?,
                primary_hostname: public_project_hostname(row.get(6)?),
                path: Utf8PathBuf::from(row.get::<_, String>(7)?),
                removal_at: removal_at(row.get(8)?, row.get(9)?)?,
                is_worktree: row.get(9)?,
                observed,
            });
        }
        Ok(issues)
    }

    fn project_env_observed_from_row(
        &self,
        row: &Row<'_>,
        project_id: String,
    ) -> Result<ProjectEnvObservedStateRecord> {
        let warnings = self
            .connection
            .prepare_cached(
                "SELECT project_id, warning_kind, message, observed_at
                 FROM project_env_observed_warnings WHERE project_id = ?1
                 ORDER BY warning_kind, message",
            )?
            .query_and_then([&project_id], project_env_warning_from_row)?
            .collect::<Result<_>>()?;
        Ok(ProjectEnvObservedStateRecord {
            project_id,
            status: ProjectEnvObservedStatus::from_database(row.get(1)?)?,
            message: row.get(2)?,
            observed_at: row.get(3)?,
            warnings,
        })
    }

    pub fn worktree_discovery_observations(&self) -> Result<Vec<WorktreeDiscoveryObservation>> {
        let mut statement = self.connection.prepare(
            "SELECT projects.id, projects.project_slug, projects.primary_hostname, observations.status,
                observations.message, observations.observed_at
            FROM observed_states AS observations
            JOIN projects ON projects.id = observations.subject_id
            WHERE observations.subject_kind = ?1
            ORDER BY projects.project_slug, projects.id",
        )?;
        let mut rows = statement.query([WORKTREE_DISCOVERY_SUBJECT_KIND])?;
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
            observations.push(WorktreeDiscoveryObservation {
                source_project_id,
                slug: row.get(1)?,
                hostname: public_project_hostname(row.get(2)?),
                checkout: message.checkout,
                status,
                issues: message
                    .issues
                    .into_iter()
                    .map(|record| record.issue)
                    .collect(),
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
    ) -> Result<bool> {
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

    pub fn clear_worktree_discovery(&mut self, source_project_id: &str) -> Result<()> {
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
    ) -> Result<()> {
        let (kind, id) = subject.into_database_key()?;
        write_observation(&self.connection, kind, &id, status.as_str(), message).map(drop)
    }

    pub fn delete_runtime_observation(&mut self, subject: RuntimeSubject) -> Result<()> {
        let (kind, id) = subject.into_database_key()?;
        self.connection.execute(
            "DELETE FROM observed_states WHERE subject_kind = ?1 AND subject_id = ?2",
            params![kind, id],
        )?;
        Ok(())
    }

    pub fn runtime_observed_states(&self) -> Result<Vec<RuntimeObservedStateRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT subject_kind, subject_id, status, message, observed_at
            FROM observed_states
            WHERE subject_kind IN (?1, ?2)
            ORDER BY subject_kind, subject_id",
        )?;
        statement
            .query_and_then(
                [
                    RUNTIME_OBSERVED_SUBJECT_KIND,
                    PHP_RUNTIME_WORKER_OBSERVED_SUBJECT_KIND,
                ],
                runtime_observed_state_from_row,
            )?
            .collect()
    }

    pub fn assign_port(
        &mut self,
        request: PortRequest,
        is_available: impl FnMut(u16) -> bool,
    ) -> Result<PortAssignment> {
        self.reserve_port(request, ExistingPort::Reuse, None, is_available)
    }

    pub fn assign_php_worker_port(
        &mut self,
        php_runtime_key: impl Into<String>,
        is_available: impl FnMut(u16) -> bool,
    ) -> Result<PortAssignment> {
        let key = php_runtime_key.into();
        let name = format!("php worker {key:?}");
        self.reserve_port(
            PortRequest::php_worker(key, *RUNTIME_PORTS.start()).with_fallback(RUNTIME_PORTS),
            ExistingPort::Reuse,
            Some(name),
            is_available,
        )
    }

    /// Both DNS sockets are already bound. Check persisted owners without probing again.
    pub fn move_dns_port(&mut self, port: u16) -> Result<PortAssignment> {
        let request = PortRequest::dns(port);
        self.reserve_port(request, ExistingPort::Replace, None, |_| true)
    }

    fn reserve_port(
        &mut self,
        request: PortRequest,
        existing: ExistingPort,
        name: Option<String>,
        mut is_available: impl FnMut(u16) -> bool,
    ) -> Result<PortAssignment> {
        let key = request.owner.key()?;
        let transaction = self.begin_write()?;

        if let ExistingPort::Reuse = existing
            && let Some(assignment) = key.assignment(&transaction)?
        {
            transaction.commit()?;
            return Ok(assignment);
        }

        let mut assigned_ports = assigned_port_numbers_in_transaction(&transaction)?;
        if let ExistingPort::Replace = existing
            && let Some(assignment) = key.assignment(&transaction)?
        {
            assigned_ports.remove(&assignment.port);
        }
        let port = request
            .candidates()
            .find(|port| !assigned_ports.contains(port) && is_available(*port))
            .ok_or_else(|| StateError::NoAvailablePort {
                name: name.unwrap_or_else(|| key.display_name()),
                preferred_port: request.preferred_port,
                fallback_start: *request.fallback.start(),
                fallback_end: *request.fallback.end(),
                attempts: request.candidates().count(),
            })?;
        let updated_at = key.save(transaction, port)?;
        Ok(PortAssignment {
            owner: request.owner,
            port,
            updated_at,
        })
    }

    pub fn release_port(&mut self, owner: PortOwner) -> Result<bool> {
        let (sql, key) = match owner.key()? {
            PortKey::Default(key) => (
                "DELETE FROM ports WHERE owner_kind = ?1 AND owner_id = ?2 AND owner_track = ?3",
                key,
            ),
            PortKey::Named(key) => (
                "DELETE FROM resource_ports WHERE resource_name = ?1 AND track = ?2 AND port_name = ?3",
                key,
            ),
        };
        Ok(self.connection.execute(sql, key)? > 0)
    }

    pub fn dns_port(&self) -> Result<Option<u16>> {
        Ok(self
            .assigned_ports()?
            .into_iter()
            .find(|assignment| assignment.owner == PortOwner::Dns)
            .map(|assignment| assignment.port))
    }

    pub fn assigned_ports(&self) -> Result<Vec<PortAssignment>> {
        self.query_all(
            "SELECT owner_kind, owner_id, owner_track,
                    CASE owner_kind WHEN 'resource' THEN 'default' ELSE '' END AS owner_port,
                    port, updated_at
             FROM ports
             UNION ALL
             SELECT 'resource', resource_name, track, port_name, port, updated_at
             FROM resource_ports
             ORDER BY owner_kind, owner_id, owner_track, owner_port",
            port_assignment_from_row,
        )
    }

    pub fn project_config_watches(&self) -> Result<Vec<ProjectConfigWatch>> {
        self.query_all(
            "SELECT id, path, source_project_id IS NOT NULL FROM projects ORDER BY id",
            |row| {
                Ok(ProjectConfigWatch {
                    project_id: row.get(0)?,
                    project_path: Utf8PathBuf::from(row.get::<_, String>(1)?),
                    discovered: row.get(2)?,
                })
            },
        )
    }

    fn query_all<T>(&self, sql: &str, read: impl FnMut(&Row<'_>) -> Result<T>) -> Result<Vec<T>> {
        self.connection
            .prepare(sql)?
            .query_and_then([], read)?
            .collect()
    }

    fn begin_write(&mut self) -> rusqlite::Result<Transaction<'_>> {
        self.connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
    }

    pub(crate) fn transaction<T>(
        &mut self,
        operation: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T> {
        let transaction = self.connection.transaction()?;
        let output = operation(&transaction)?;
        transaction.commit()?;

        Ok(output)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn query_i64(&self, sql: &str) -> Result<i64> {
        Ok(self.connection.query_row(sql, [], |row| row.get(0))?)
    }

    fn pragma<T: FromSql>(&self, name: &str) -> rusqlite::Result<T> {
        self.connection
            .pragma_query_value(None, name, |row| row.get(0))
    }

    pub fn managed_resource_track(
        &self,
        resource_name: &str,
        track: &str,
    ) -> Result<ManagedResourceTrackRecord> {
        read_track(&self.connection, (resource_name, track))
    }
}

fn read_track(connection: &Connection, key: (&str, &str)) -> Result<ManagedResourceTrackRecord> {
    query_optional(
        connection,
        "SELECT resource_name, track, desired_state, installed_version, current_artifact_path,
             env_json, usage_count, removal_prune, removal_force, updated_at
         FROM managed_resource_tracks WHERE resource_name = ?1 AND track = ?2",
        key,
        managed_resource_track_from_row,
    )?
    .ok_or_else(|| rusqlite::Error::QueryReturnedNoRows.into())
}

struct EncodedPhpRuntime<'a> {
    track: Option<&'a str>,
    requested: String,
    loaded: String,
    ignored: String,
}

impl<'a> EncodedPhpRuntime<'a> {
    fn scalar(track: Option<&'a str>) -> Self {
        Self {
            track,
            requested: "[]".into(),
            loaded: "[]".into(),
            ignored: "[]".into(),
        }
    }

    fn encode(runtime: Option<&'a ProjectPhpRuntimeInput>) -> Result<Self> {
        let Some(runtime) = runtime else {
            return Ok(Self::scalar(None));
        };
        validate_project_php_track(&runtime.track)?;
        Ok(Self {
            track: Some(&runtime.track),
            requested: PhpExtensions::Requested.encode(&runtime.requested_extensions)?,
            loaded: PhpExtensions::Loaded.encode(&runtime.loaded_extensions)?,
            ignored: PhpExtensions::Ignored.encode(&runtime.ignored_extensions)?,
        })
    }

    fn write(self, connection: &Connection, project_id: &str) -> Result<()> {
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
                self.track,
                self.requested,
                self.loaded,
                self.ignored,
                timestamp()?,
            ],
        )?;
        require_project_match(project_id, updated != 0)
    }
}

fn write_observation(
    connection: &Connection,
    kind: &str,
    id: &str,
    status: &str,
    message: Option<&str>,
) -> Result<String> {
    let observed_at = timestamp()?;
    connection.execute(
        "INSERT INTO observed_states (subject_kind, subject_id, status, message, observed_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(subject_kind, subject_id) DO UPDATE SET
             status = excluded.status, message = excluded.message, observed_at = excluded.observed_at",
        params![kind, id, status, message, observed_at],
    )?;
    Ok(observed_at)
}

fn record_project_env_observed_snapshot_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
    status: ProjectEnvObservedStatus,
    message: Option<&str>,
    warnings: &[ProjectEnvWarning],
) -> Result<()> {
    let observed_at = write_observation(
        transaction,
        PROJECT_ENV_OBSERVED_SUBJECT_KIND,
        project_id,
        status.as_str(),
        message,
    )?;
    transaction.execute(
        "DELETE FROM project_env_observed_warnings WHERE project_id = ?1",
        [project_id],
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
            params![project_id, warning.kind, warning.message, observed_at],
        )?;
    }

    Ok(())
}

impl PortRequest {
    pub fn new(owner: PortOwner, preferred_port: u16) -> Self {
        Self {
            owner,
            preferred_port,
            fallback: preferred_port..=preferred_port,
        }
    }

    pub fn dns(port: u16) -> Self {
        Self::new(PortOwner::Dns, port)
    }

    pub fn pv_dns() -> Self {
        Self::dns(DNS_PREFERRED_PORT).with_fallback(RUNTIME_PORTS)
    }

    pub fn php_worker(php_runtime_key: impl Into<String>, port: u16) -> Self {
        Self::new(
            PortOwner::PhpWorker {
                php_runtime_key: php_runtime_key.into(),
            },
            port,
        )
    }

    pub fn resource(
        name: impl Into<String>,
        track: impl Into<String>,
        port: impl Into<String>,
        preferred_port: u16,
    ) -> Self {
        Self::new(
            PortOwner::Resource {
                name: name.into(),
                track: track.into(),
                port: port.into(),
            },
            preferred_port,
        )
    }

    pub fn with_fallback(mut self, fallback: RangeInclusive<u16>) -> Self {
        self.fallback = fallback;
        self
    }

    /// Try the preferred port once, then the remaining fallback ports in order.
    pub fn candidates(&self) -> impl Iterator<Item = u16> {
        iter::once(self.preferred_port).chain(
            self.fallback
                .clone()
                .filter(|port| *port != self.preferred_port),
        )
    }
}

impl PortAssignment {
    pub fn worker_port(assignments: &[Self], runtime_key: &str) -> Option<u16> {
        assignments
            .iter()
            .find_map(|assignment| match &assignment.owner {
                PortOwner::PhpWorker { php_runtime_key } if php_runtime_key == runtime_key => {
                    Some(assignment.port)
                }
                _ => None,
            })
    }

    pub fn resource_port_name(&self, resource: &str, track: &str) -> Option<&str> {
        match &self.owner {
            PortOwner::Resource {
                name,
                track: owner_track,
                port,
            } if name == resource && owner_track == track => Some(port),
            _ => None,
        }
    }

    pub fn resource_ports(
        assignments: &[Self],
        resource: &str,
        track: &str,
    ) -> BTreeMap<String, u16> {
        assignments
            .iter()
            .filter_map(|assignment| {
                let name = assignment.resource_port_name(resource, track)?;
                Some((name.to_owned(), assignment.port))
            })
            .collect()
    }
}

impl PortOwner {
    fn key(&self) -> Result<PortKey<'_>> {
        Ok(match self {
            Self::Dns => PortKey::Default(["dns", "dns", ""]),
            Self::PhpWorker { php_runtime_key } => {
                validate_php_runtime_key(php_runtime_key)?;
                PortKey::Default(["php_worker", "php", php_runtime_key])
            }
            Self::Resource { name, track, port } => {
                validate_resource_track(name, track)?;
                validate_managed_resource_identity("port", port)?;
                if port == "default" {
                    PortKey::Default(["resource", name, track])
                } else {
                    PortKey::Named([name, track, port])
                }
            }
        })
    }

    fn from_database(kind: String, id: String, track: String, port: String) -> Result<Self> {
        let invalid = |reason| {
            Err(StateError::InvalidPortOwner {
                owner: describe_port_identity(&kind, &id, &track, &port),
                reason,
            })
        };
        let owner = match kind.as_str() {
            "dns" if id == "dns" && track.is_empty() && port.is_empty() => Self::Dns,
            "dns" => {
                return invalid(
                    "dns ports must use owner id `dns` with empty owner track and port",
                );
            }
            "php_worker" if id == "php" && !track.is_empty() && port.is_empty() => {
                Self::PhpWorker {
                    php_runtime_key: track,
                }
            }
            "php_worker" => {
                return invalid(
                    "php worker ports must use owner id `php`, include a php runtime key, and use an empty owner port",
                );
            }
            "resource" if !id.is_empty() && !track.is_empty() && !port.is_empty() => {
                Self::Resource {
                    name: id,
                    track,
                    port,
                }
            }
            "resource" => {
                return invalid("resource ports must include a resource name, track, and port");
            }
            _ => return Err(StateError::UnknownPortOwnerKind { owner_kind: kind }),
        };
        owner.key()?;
        Ok(owner)
    }
}

impl RuntimeSubject {
    pub fn observation_in<'a>(
        &self,
        states: &'a [RuntimeObservedStateRecord],
    ) -> Option<&'a RuntimeObservedStateRecord> {
        states.iter().find(|state| &state.subject == self)
    }

    pub fn status_in(
        &self,
        states: &[RuntimeObservedStateRecord],
    ) -> Option<RuntimeObservedStatus> {
        self.observation_in(states).map(|state| state.status)
    }

    pub fn failure_message<'a>(&self, states: &'a [RuntimeObservedStateRecord]) -> Option<&'a str> {
        self.observation_in(states)
            .filter(|state| state.status == RuntimeObservedStatus::Failed)?
            .message
            .as_deref()
    }

    pub fn php_worker(key: &str) -> Self {
        if key.contains('+') {
            Self::PhpRuntimeWorker {
                php_runtime_key: key.to_owned(),
            }
        } else {
            Self::PhpWorker {
                php_track: key.to_owned(),
            }
        }
    }
    pub fn into_worker_key(self) -> Option<String> {
        match self {
            Self::PhpWorker { php_track } => Some(php_track),
            Self::PhpRuntimeWorker { php_runtime_key } => Some(php_runtime_key),
            Self::Gateway | Self::Resource { .. } => None,
        }
    }

    pub fn resource(name: impl Into<String>, track: impl Into<String>) -> Self {
        Self::Resource {
            name: name.into(),
            track: track.into(),
        }
    }

    fn into_database_key(self) -> Result<(&'static str, String)> {
        let id = match self {
            Self::Gateway => "gateway".to_owned(),
            Self::PhpWorker { php_track } => {
                validate_runtime_php_track(&php_track)?;
                format!("php_worker:{php_track}")
            }
            Self::PhpRuntimeWorker { php_runtime_key } => {
                // A rollback must never read an extension set as a PHP track.
                validate_php_runtime_key(&php_runtime_key)?;
                return Ok((PHP_RUNTIME_WORKER_OBSERVED_SUBJECT_KIND, php_runtime_key));
            }
            Self::Resource { name, track } => {
                validate_resource_track(&name, &track)?;
                format!("resource:{name}:{track}")
            }
        };
        Ok((RUNTIME_OBSERVED_SUBJECT_KIND, id))
    }

    fn from_database(subject_kind: String, subject_id: String) -> Result<Self> {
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

    fn from_runtime_subject_id(subject_id: String) -> Result<Self> {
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
            validate_resource_track(name, track)?;

            return Ok(Self::resource(name, track));
        }

        Err(StateError::InvalidRuntimeSubject {
            kind: "subject_id",
            value: subject_id,
        })
    }
}

impl PortKey<'_> {
    fn display_name(self) -> String {
        match self {
            Self::Default(["resource", name, track]) => {
                describe_port_identity("resource", name, track, "default")
            }
            Self::Default([kind, id, track]) => describe_port_identity(kind, id, track, ""),
            Self::Named([name, track, port]) => {
                describe_port_identity("resource", name, track, port)
            }
        }
    }

    fn assignment(self, connection: &Connection) -> Result<Option<PortAssignment>> {
        let (sql, key) = match self {
            Self::Default(key) => (
                "SELECT owner_kind, owner_id, owner_track,
                    CASE owner_kind WHEN 'resource' THEN 'default' ELSE '' END AS owner_port, port, updated_at
                 FROM ports WHERE owner_kind = ?1 AND owner_id = ?2 AND owner_track = ?3", key),
            Self::Named(key) => (
                "SELECT 'resource' AS owner_kind, resource_name AS owner_id, track AS owner_track,
                    port_name AS owner_port, port, updated_at
                 FROM resource_ports WHERE resource_name = ?1 AND track = ?2 AND port_name = ?3", key),
        };
        query_optional(connection, sql, key, port_assignment_from_row)
    }

    fn save(self, transaction: Transaction<'_>, port: u16) -> Result<String> {
        let updated_at = timestamp()?;
        let (sql, [first, second, third]) = match self {
            Self::Default(key) => (
                "INSERT INTO ports (owner_kind, owner_id, owner_track, port, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(owner_kind, owner_id, owner_track) DO UPDATE SET
                    port = excluded.port, updated_at = excluded.updated_at",
                key,
            ),
            Self::Named(key) => (
                "INSERT INTO resource_ports (resource_name, track, port_name, port, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(resource_name, track, port_name) DO UPDATE SET
                    port = excluded.port, updated_at = excluded.updated_at",
                key,
            ),
        };
        transaction.execute(sql, params![first, second, third, port, updated_at])?;
        transaction.commit()?;
        Ok(updated_at)
    }
}

fn project_by_path_in_connection(
    connection: &Connection,
    path: &Utf8Path,
) -> Result<Option<ProjectRecord>> {
    query_optional(
        connection,
        select_projects!("WHERE path = ?1"),
        [path.as_str()],
        project_from_row,
    )
}

fn discovered_projects_in_connection(
    connection: &Connection,
    source_project_id: &str,
) -> Result<Vec<ProjectRecord>> {
    connection
        .prepare(select_projects!(
            "WHERE source_project_id = ?1 ORDER BY worktree_id"
        ))?
        .query_and_then([source_project_id], project_from_row)?
        .collect()
}

/// The linked Project whose folder moved to `path`. Only the folder name tells, so exactly one
/// Project with that name may be gone, whether it is linked or its data waits.
fn moved_project_in_connection(
    connection: &Connection,
    path: &Utf8Path,
) -> Result<Option<ProjectRecord>> {
    let same_name = |other: &Utf8Path| other.file_name() == path.file_name();
    if waiting_projects(connection)?
        .iter()
        .any(|waiting| waiting.unlinked && same_name(&waiting.path))
    {
        return Ok(None);
    }
    let projects = connection
        .prepare(select_projects!("WHERE source_project_id IS NULL"))?
        .query_and_then([], project_from_row)?
        .collect::<Result<Vec<_>>>()?;
    let mut gone = Vec::new();
    for project in projects {
        // A folder PV can't look up may still be there, and another branch may still have one inside
        // a Git checkout.
        if same_name(&project.path)
            && matches!(fs::path_entry_exists(&project.path), Ok(false))
            && matches!(fs::git_checkout_root(&project.path), Ok(None))
            && drive_is_mounted_in_connection(connection, &project.id)?
        {
            gone.push(project);
        }
    }

    Ok(gone.pop().filter(|_| gone.is_empty()))
}

fn drive_is_mounted_in_connection(connection: &Connection, project_id: &str) -> Result<bool> {
    let mount_point = query_optional(
        connection,
        "SELECT mount_point FROM projects WHERE id = ?1",
        [project_id],
        |row| Ok(row.get::<_, Option<String>>(0)?),
    )?
    .flatten();

    Ok(mount_point.is_some_and(|mount_point| {
        let mount_point = Utf8Path::new(&mount_point);
        // The folder it was mounted on may still be there, but it is part of another drive then.
        fs::mount_point(mount_point) == Some(mount_point)
    }))
}

fn cleanup_delay_in_connection(connection: &Connection) -> Result<CleanupDelay> {
    let minutes: Option<Option<u32>> = connection
        .query_row(
            "SELECT minutes FROM cleanup_delay WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match minutes {
        None => CleanupDelay::default(),
        Some(None) => CleanupDelay::Never,
        Some(Some(minutes)) => CleanupDelay::Minutes(minutes),
    })
}

fn pending_cleanup_from_row(row: &Row<'_>) -> Result<PendingCleanupRecord> {
    Ok(PendingCleanupRecord {
        resource_name: row.get(0)?,
        track: row.get(1)?,
        generated_name: row.get(2)?,
        project_slug: row.get(3)?,
        // The table allows only the two reasons.
        reason: if row.get::<_, String>(4)? == CleanupReason::Unlinked.as_str() {
            CleanupReason::Unlinked
        } else {
            CleanupReason::WorktreeRemoved
        },
        queued_at: parse_timestamp(&row.get::<_, String>(5)?)?,
        request_version: row.get(6)?,
        last_error: row.get(7)?,
        worktree: row.get::<_, Option<_>>(8)?.zip(row.get(9)?),
        last_failed_at: row
            .get::<_, Option<String>>(10)?
            .map(|at| parse_timestamp(&at))
            .transpose()?,
    })
}

fn project_by_id_in_connection(
    connection: &Connection,
    project_id: &str,
) -> Result<Option<ProjectRecord>> {
    query_optional(
        connection,
        select_projects!("WHERE id = ?1"),
        [project_id],
        project_from_row,
    )
}

fn require_project(connection: &Connection, project_id: &str) -> Result<ProjectRecord> {
    project_by_id_in_connection(connection, project_id)?.ok_or_else(|| {
        StateError::ProjectNotFound {
            target: project_id.to_string(),
        }
    })
}

fn ensure_project_exists_in_transaction(
    transaction: &Transaction<'_>,
    project_id: &str,
) -> Result<()> {
    let found = transaction
        .prepare_cached("SELECT 1 FROM projects WHERE id = ?1")?
        .exists([project_id])?;
    require_project_match(project_id, found)
}

fn require_project_match(project_id: &str, found: bool) -> Result<()> {
    if !found {
        return Err(StateError::ProjectNotFound {
            target: project_id.to_string(),
        });
    }

    Ok(())
}

fn read_tracks(
    connection: &Connection,
    tracks: &[ResourceTrack],
) -> Result<Vec<ManagedResourceTrackRecord>> {
    tracks
        .iter()
        .map(|track| read_track(connection, track.key()))
        .collect()
}

enum TrackIntent {
    /// A project needs this track. Preserve an existing removal and both of its flags.
    Demand,
    Install,
    Remove {
        prune: bool,
        force: bool,
    },
}

impl TrackIntent {
    fn write(
        &self,
        connection: &Connection,
        (resource_name, track): (&str, &str),
        updated_at: &str,
    ) -> Result<()> {
        let (desired, prune, force) = match *self {
            Self::Demand => (None, false, false),
            Self::Install => (Some(Installed.as_str()), false, false),
            Self::Remove { prune, force } => (Some(Removed.as_str()), prune, force),
        };
        connection.execute(
            "INSERT INTO managed_resource_tracks (
                resource_name, track, desired_state, removal_prune, removal_force, updated_at
            ) VALUES (?1, ?2, COALESCE(?3, 'installed'), ?4, ?5, ?6)
            ON CONFLICT(resource_name, track) DO UPDATE SET
                desired_state = CASE WHEN ?3 IS NULL AND desired_state = 'removed'
                    THEN desired_state ELSE excluded.desired_state END,
                removal_prune = CASE WHEN ?3 IS NULL AND desired_state = 'removed'
                    THEN removal_prune ELSE excluded.removal_prune END,
                removal_force = CASE WHEN ?3 IS NULL AND desired_state = 'removed'
                    THEN removal_force ELSE excluded.removal_force END,
                updated_at = excluded.updated_at",
            params![resource_name, track, desired, prune, force, updated_at],
        )?;
        Ok(())
    }
}

/// Recording the active artifact (including rollback) leaves intent unchanged.
/// Installing a requested group of artifacts also makes every member desired.
fn write_track_install(
    connection: &Connection,
    install: &ManagedResourceTrackInstallInput<'_>,
    set_desired: bool,
    updated_at: &str,
) -> Result<()> {
    connection.execute(
        "INSERT INTO managed_resource_tracks (
            resource_name, track, desired_state, installed_version, current_artifact_path, updated_at
        ) VALUES (?1, ?2, 'installed', ?3, ?4, ?5)
        ON CONFLICT(resource_name, track) DO UPDATE SET
            desired_state = CASE WHEN ?6 THEN excluded.desired_state ELSE desired_state END,
            removal_prune = CASE WHEN ?6 THEN 0 ELSE removal_prune END,
            removal_force = CASE WHEN ?6 THEN 0 ELSE removal_force END,
            installed_version = excluded.installed_version,
            current_artifact_path = excluded.current_artifact_path,
            updated_at = excluded.updated_at",
        params![install.resource_name,install.track,install.installed_version,install.current_artifact_path.as_str(),updated_at,set_desired],
    )?;
    Ok(())
}

fn project_managed_resources_in_connection(
    connection: &Connection,
    project_id: &str,
) -> Result<Vec<ResourceTrack>> {
    let mut statement = connection.prepare_cached(
        "SELECT project_id, resource_name, track, created_at, updated_at
        FROM project_managed_resources
        WHERE project_id = ?1
        ORDER BY resource_name",
    )?;
    statement
        .query_and_then([project_id], project_managed_resource_from_row)?
        .collect()
}

fn recalculate_managed_resource_usage_counts_in_transaction(
    transaction: &Transaction<'_>,
) -> Result<()> {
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
    allocations: &[(&str, &str)],
) -> Result<()> {
    validate_resource_allocation_identity("resource", resource_name)?;
    validate_concrete_track(track)?;
    let mut allocation_names = BTreeSet::new();
    let mut generated_names = BTreeSet::new();

    for &(name, generated) in allocations {
        validate_resource_allocation_name(name)?;
        validate_resource_allocation_identity("generated name", generated)?;
        for (kind, value, seen) in [
            ("allocation", name, &mut allocation_names),
            ("generated name", generated, &mut generated_names),
        ] {
            if !seen.insert(value) {
                return Err(StateError::InvalidResourceAllocationIdentity {
                    kind,
                    value: value.to_owned(),
                });
            }
        }
    }

    Ok(())
}

fn project_allocations(
    connection: &Connection,
    project_id: &str,
    resource_name: &str,
) -> Result<Vec<ResourceAllocationRecord>> {
    connection
        .prepare_cached(select_allocations!("ORDER BY allocation_name"))?
        .query_and_then([project_id, resource_name], resource_allocation_from_row)?
        .collect()
}

fn ready_allocation_env_contexts(
    connection: &Connection,
    project_id: &str,
    resource_name: &str,
    track: &str,
) -> Result<BTreeMap<String, ProjectEnvAllocationContext>> {
    connection
        .prepare_cached(select_allocations!(
            "AND track = ?3 AND status = ?4 ORDER BY allocation_name"
        ))?
        .query_and_then(
            [
                project_id,
                resource_name,
                track,
                ResourceAllocationStatus::Ready.as_str(),
            ],
            |row| resource_allocation_from_row(row).map(ResourceAllocationRecord::into_env_context),
        )?
        .collect()
}

fn ensure_name_available(
    transaction: &Transaction<'_>,
    resource_name: &str,
    track: &str,
    generated_name: &str,
) -> Result<()> {
    let exists = transaction
        .prepare_cached(select_recorded_names!("AND generated_name = ?3"))?
        .exists([resource_name, track, generated_name])?;

    if exists {
        return Err(StateError::ResourceAllocationGeneratedNameCollision {
            resource: resource_name.to_owned(),
            track: track.to_owned(),
            generated: generated_name.to_owned(),
        });
    }
    Ok(())
}

fn validate_project_env_warnings(warnings: &[ProjectEnvWarning]) -> Result<()> {
    let mut identities = BTreeSet::new();

    for warning in warnings {
        warning.validate()?;
        if !identities.insert(warning) {
            return Err(StateError::InvalidProjectEnvObservedWarning {
                kind: "warning",
                value: format!("{}:{}", warning.kind, warning.message),
            });
        }
    }

    Ok(())
}

fn validate_link_project_input(input: &LinkProjectInput) -> Result<()> {
    validate_project_path("path", &input.path)?;
    validate_absolute_project_path("original path", &input.original_path)?;
    validate_project_path("config path", &input.config_path)?;
    if let Some(hostname) = &input.serve_as {
        validate_project_hostname(hostname)?;
    }
    if let Some(track) = &input.desired_php_track {
        validate_project_php_track(track)?;
    }

    Ok(())
}

fn validate_project_php_track(track: &str) -> Result<()> {
    validate_concrete_track(track).map_err(|_error| StateError::InvalidProjectTrack {
        track: track.to_string(),
    })
}

fn validate_runtime_php_track(php_track: &str) -> Result<()> {
    validate_concrete_track(php_track).map_err(|_error| invalid_php_runtime(php_track))
}

fn validate_php_runtime_key(php_runtime: &str) -> Result<()> {
    let mut parts = php_runtime.split('+');
    if validate_concrete_track(parts.next().unwrap_or_default()).is_err()
        || !parts.all(identity::is_ascii_word)
    {
        return Err(invalid_php_runtime(php_runtime));
    }
    Ok(())
}

fn invalid_php_runtime(php_runtime: &str) -> StateError {
    StateError::InvalidRuntimeSubject {
        kind: "php_runtime",
        value: php_runtime.to_string(),
    }
}

fn validate_absolute_project_path(kind: &'static str, path: &Utf8Path) -> Result<()> {
    if !path.is_absolute() {
        return Err(StateError::InvalidProjectPath {
            kind,
            path: path.to_path_buf(),
            reason: "path must be absolute",
        });
    }

    Ok(())
}

fn validate_project_path(kind: &'static str, path: &Utf8Path) -> Result<()> {
    validate_absolute_project_path(kind, path)?;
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

fn validate_project_hostname(hostname: &str) -> Result<()> {
    identity::validate_hostname(hostname).map_err(|error| StateError::InvalidProjectHostname {
        hostname: hostname.to_owned(),
        reason: error.reason(),
    })
}

fn link_hostname(
    transaction: &Transaction<'_>,
    project_id: &str,
    serve_as: Option<String>,
    reserved: Option<&str>,
) -> Result<String> {
    if let Some(hostname) = serve_as {
        validate_project_hostname_owner(transaction, project_id, &hostname)?;
        return Ok(hostname);
    }
    Ok(reserved.map_or_else(|| internal_project_hostname(project_id), str::to_owned))
}

fn insert_project(
    transaction: &Transaction<'_>,
    project_id: &str,
    project_slug: &str,
    input: LinkProjectInput,
    worktree: Option<(&str, &str)>,
) -> Result<()> {
    let serves_http = input.serve_as.is_some();
    let hostname = link_hostname(transaction, project_id, input.serve_as, None)?;
    let created_at = timestamp()?;
    transaction.execute(
        "INSERT INTO projects (id, project_slug, serves_http, path, original_path, primary_hostname, config_path, desired_php_track, created_at, updated_at)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![
            project_id,
            project_slug,
            serves_http,
            input.path.as_str(),
            input.original_path.as_str(),
            hostname,
            input.config_path.as_str(),
            input.desired_php_track.as_deref(),
            created_at,
        ],
    )?;

    if let Some((source_id, worktree_id)) = worktree {
        transaction.execute(
            "UPDATE projects SET source_project_id = ?1, worktree_id = ?2 WHERE id = ?3",
            params![source_id, worktree_id, project_id],
        )?;
    }
    if serves_http {
        insert_project_primary_hostname(transaction, project_id, &hostname)?;
    }
    Ok(())
}

/// Removes a Project and everything recorded only for it. Its discovered Projects go with it.
fn delete_project(transaction: &Transaction<'_>, project_id: &str) -> Result<()> {
    // Deleting the source cascades to its children, but observations have no foreign key.
    transaction.execute(
        "DELETE FROM observed_states
        WHERE (subject_id = ?1 AND subject_kind IN (?2, ?3))
           OR (subject_kind = ?2 AND subject_id IN (
                SELECT id FROM projects WHERE source_project_id = ?1
           ))",
        params![
            project_id,
            PROJECT_ENV_OBSERVED_SUBJECT_KIND,
            WORKTREE_DISCOVERY_SUBJECT_KIND
        ],
    )?;
    let deleted = transaction.execute("DELETE FROM projects WHERE id = ?1", [project_id])?;
    require_project_match(project_id, deleted != 0)?;
    recalculate_managed_resource_usage_counts_in_transaction(transaction)
}

/// Lists every allocation object a Project owns, on any track, for deletion, and returns how many
/// there are. The allocation rows go with the Project, so this is the last chance to name them.
fn queue_cleanups(
    transaction: &Transaction<'_>,
    project: &ProjectRecord,
    reason: CleanupReason,
) -> Result<usize> {
    let worktree = project.worktree.as_ref();
    // The Project owns these objects until now, so an entry already listed for one is a leftover
    // whose waiting time must not count.
    Ok(transaction.execute(
        "INSERT OR REPLACE INTO pending_cleanups (
            resource_name,
            track,
            generated_name,
            allocation_name,
            project_slug,
            project_path,
            worktree_id,
            source_slug,
            reason,
            created_at
        )
        SELECT resource_name, track, generated_name, allocation_name, ?2, ?3, ?4,
            (SELECT project_slug FROM projects WHERE id = ?5), ?6, ?7
        FROM resource_allocations
        WHERE project_id = ?1
        UNION ALL
        SELECT resource_name, track, generated_name, NULL, ?2, ?3, ?4,
            (SELECT project_slug FROM projects WHERE id = ?5), ?6, ?7
        FROM retired_resource_allocations
        WHERE project_id = ?1",
        params![
            project.id,
            project.slug,
            project.path.as_str(),
            worktree.map(|worktree| worktree.worktree_id.as_str()),
            worktree.map(|worktree| worktree.source_project_id.as_str()),
            reason.as_str(),
            timestamp()?,
        ],
    )?)
}

/// Projects with data PV can still give back, the last one first. PV never gives back an object once
/// its deletion began, nor a removed worktree's data listed before PV recorded worktree IDs.
fn waiting_projects(connection: &Connection) -> Result<Vec<WaitingProject>> {
    connection
        .prepare(
            "SELECT project_slug, project_path, worktree_id, source_slug, reason = ?1
            FROM pending_cleanups
            WHERE (reason = ?1 OR worktree_id IS NOT NULL) AND started = 0
            GROUP BY project_slug, worktree_id
            ORDER BY MAX(created_at) DESC, MAX(rowid) DESC",
        )?
        .query_and_then([CleanupReason::Unlinked.as_str()], |row| {
            Ok(WaitingProject {
                slug: row.get(0)?,
                path: Utf8PathBuf::from(row.get::<_, String>(1)?),
                worktree: row.get::<_, Option<_>>(2)?.zip(row.get(3)?),
                unlinked: row.get(4)?,
            })
        })?
        .collect()
}

/// The unlinked Project whose data linking `path` takes back: the one unlinked there, or one whose
/// folder moved there. Only the folder name tells that, so exactly one Project with that name may be
/// waiting, and its old folder must be gone. Only discovery can tell that a folder is a removed
/// worktree's.
fn waiting_project_at<'a>(
    waiting: &'a [WaitingProject],
    path: &Utf8Path,
) -> Option<&'a WaitingProject> {
    let unlinked = waiting.iter().filter(|previous| previous.unlinked);
    let unlinked_there = unlinked.clone().find(|previous| previous.path == path);
    if unlinked_there.is_some() {
        return unlinked_there;
    }
    let mut same_name = unlinked.filter(|previous| previous.path.file_name() == path.file_name());
    let previous = same_name.next()?;
    // A folder PV can't look up may still be there.
    let exists = fs::path_entry_exists(&previous.path).unwrap_or(true);

    (same_name.next().is_none() && !exists).then_some(previous)
}

/// Starts the waiting period over for what an unlinked Project and its worktrees left.
fn restart_cleanup_period(transaction: &Transaction<'_>, slug: &str) -> Result<()> {
    transaction.execute(
        "UPDATE pending_cleanups SET created_at = ?1
        WHERE ?2 IN (project_slug, source_slug) AND reason = ?3 AND started = 0",
        [&timestamp()?, slug, CleanupReason::Unlinked.as_str()],
    )?;

    Ok(())
}

/// Takes what a previous Project left off the cleanup list, and picks the new Project's slug: the
/// previous Project's own, or else the first free one from `base`.
fn take_back(
    transaction: &Transaction<'_>,
    previous: Option<&WaitingProject>,
    base: &str,
    hostname_free: bool,
) -> Result<(String, Vec<WaitingObject>)> {
    let Some(previous) = previous else {
        let slug = generate_project_slug(transaction, base, hostname_free)?;
        return Ok((slug, Vec::new()));
    };
    let worktree_id = previous
        .worktree
        .as_ref()
        .map(|(worktree_id, _)| worktree_id);
    let objects = transaction
        .prepare(
            "DELETE FROM pending_cleanups
            WHERE project_slug = ?1 AND worktree_id IS ?2 AND started = 0
            RETURNING resource_name, track, generated_name, allocation_name",
        )?
        .query_and_then(params![previous.slug, worktree_id], |row| {
            Ok(WaitingObject {
                resource_name: row.get(0)?,
                track: row.get(1)?,
                generated_name: row.get(2)?,
                allocation_name: row.get(3)?,
            })
        })?
        .collect::<Result<_>>()?;
    // An object whose deletion began still holds the slug and its generated name, so the Project
    // gets the next slug instead of waiting for that name.
    let slug = generate_project_slug(transaction, &previous.slug, hostname_free)?;

    Ok((slug, objects))
}

/// Records objects taken off the cleanup list as the Project's own. Allocations stay inactive until
/// the Project's config asks for them again.
fn restore_allocations(
    transaction: &Transaction<'_>,
    project_id: &str,
    objects: &[WaitingObject],
) -> Result<()> {
    let restored_at = timestamp()?;
    for object in objects {
        if let Some(allocation_name) = &object.allocation_name {
            transaction.execute(
                "INSERT INTO resource_allocations (
                    id, project_id, resource_name, track, allocation_name, generated_name,
                    status, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![
                    next_resource_allocation_id(transaction)?,
                    project_id,
                    object.resource_name,
                    object.track,
                    allocation_name,
                    object.generated_name,
                    ResourceAllocationStatus::Inactive.as_str(),
                    restored_at,
                ],
            )?;
        } else {
            transaction.execute(
                "INSERT INTO retired_resource_allocations
                (project_id, resource_name, track, generated_name, retired_at)
                VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    project_id,
                    object.resource_name,
                    object.track,
                    object.generated_name,
                    restored_at,
                ],
            )?;
        }
    }

    Ok(())
}

/// Approvals of a folder unlinked at or before this moment have expired. They last as long as an
/// unlinked Project's data, so a repository put at the path later must be approved again.
fn expired_hook_approval_timestamp() -> Result<String> {
    Ok(format_timestamp(
        OffsetDateTime::now_utc() - UNLINKED_CLEANUP_DELAY,
    )?)
}

/// Keeps the approvals of a Project linked at `path`, unless they expired before that.
fn renew_hook_approvals(transaction: &Transaction<'_>, path: &Utf8Path) -> Result<()> {
    transaction.execute(
        "DELETE FROM hook_approvals WHERE unlinked_at <= ?1",
        [expired_hook_approval_timestamp()?],
    )?;
    transaction.execute(
        "UPDATE hook_approvals SET unlinked_at = NULL WHERE folder = ?1",
        [hook_approval_folder(path).as_str()],
    )?;

    Ok(())
}

/// Starts the expiry of approvals that no Project uses now that these paths have none.
fn expire_hook_approvals<'a>(
    transaction: &Transaction<'_>,
    unlinked: impl IntoIterator<Item = &'a Utf8PathBuf>,
) -> Result<()> {
    let mut folders = unlinked
        .into_iter()
        .map(|path| hook_approval_folder(path))
        .collect::<BTreeSet<_>>();
    let linked = transaction
        .prepare("SELECT path FROM projects")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for path in linked {
        folders.remove(&hook_approval_folder(Utf8Path::new(&path)));
    }
    let unlinked_at = timestamp()?;
    for folder in folders {
        transaction.execute(
            "UPDATE hook_approvals SET unlinked_at = ?1 WHERE folder = ?2 AND unlinked_at IS NULL",
            [unlinked_at.as_str(), folder.as_str()],
        )?;
    }

    Ok(())
}

fn update_project_link(
    transaction: &Transaction<'_>,
    project: &ProjectRecord,
    input: LinkProjectInput,
    applied: Option<EncodedPhpRuntime<'_>>,
) -> Result<LinkProjectStatus> {
    let same_route = match (project.mode, &input.serve_as) {
        (ProjectMode::Served, Some(hostname)) => {
            project.primary_hostname.as_ref() == Some(hostname)
        }
        (ProjectMode::ResourceOnly, None) => true,
        _ => false,
    };
    let serves_http = input.serve_as.is_some();
    let hostname = link_hostname(
        transaction,
        &project.id,
        input.serve_as,
        project.primary_hostname.as_deref(),
    )?;
    let updated_at = timestamp()?;
    transaction.execute(
        "UPDATE projects
        SET primary_hostname = ?1,
            serves_http = ?2,
            original_path = ?3,
            config_path = ?4,
            updated_at = ?5
        WHERE id = ?6",
        params![
            hostname,
            serves_http,
            input.original_path.as_str(),
            input.config_path.as_str(),
            updated_at,
            project.id,
        ],
    )?;

    // A relink preserves extensions on the same track. A full apply always replaces them.
    if let Some(runtime) = applied {
        runtime.write(transaction, &project.id)?;
    } else if project.php_runtime.track != input.desired_php_track {
        EncodedPhpRuntime::scalar(input.desired_php_track.as_deref())
            .write(transaction, &project.id)?;
    }

    if serves_http || project.primary_hostname.is_some() {
        insert_project_primary_hostname(transaction, &project.id, &hostname)?;
    }
    let unchanged = same_route
        && project.original_path == input.original_path
        && project.config_path == input.config_path
        && project.php_runtime.track == input.desired_php_track;
    Ok(if unchanged {
        LinkProjectStatus::Unchanged
    } else {
        LinkProjectStatus::Updated
    })
}

fn insert_project_primary_hostname(
    transaction: &Transaction<'_>,
    project_id: &str,
    hostname: &str,
) -> Result<()> {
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
) -> Result<()> {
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
) -> Result<()> {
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

fn project_owner_for_hostname(connection: &Connection, hostname: &str) -> Result<Option<String>> {
    query_optional(
        connection,
        "SELECT project_id FROM project_hostnames WHERE hostname = ?1",
        [hostname],
        |row| Ok(row.get(0)?),
    )
}

fn generate_project_id(transaction: &Transaction<'_>) -> Result<String> {
    let mut rng = fastrand::Rng::new();

    for _attempt in 0..PROJECT_ID_ATTEMPTS {
        let id = random_project_id(&mut rng);
        let count = transaction.query_row(
            "SELECT COUNT(*) FROM projects WHERE id = ?1",
            [id.as_str()],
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
) -> Result<String> {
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
            [slug.as_str()],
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

fn project_slug_base(project_path: &Utf8Path) -> Result<String> {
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

/// PV writes worktree IDs itself, but they're read back from the user's `.git` directory.
pub fn validate_worktree_id(worktree_id: &str) -> Result<()> {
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

fn public_project_hostname(hostname: String) -> Option<String> {
    (!hostname.ends_with(".invalid")).then_some(hostname)
}

fn random_project_id(rng: &mut fastrand::Rng) -> String {
    let mut id = String::with_capacity(PROJECT_ID_LENGTH);

    for _index in 0..PROJECT_ID_LENGTH {
        let character_index = rng.usize(..PROJECT_ID_ALPHABET.len());
        id.push(PROJECT_ID_ALPHABET[character_index] as char);
    }

    id
}

fn assigned_port_numbers_in_transaction(transaction: &Transaction<'_>) -> Result<BTreeSet<u16>> {
    let mut statement = transaction.prepare(
        "SELECT port FROM ports
        UNION
        SELECT port FROM resource_ports
        UNION
        SELECT proxy_port FROM projects WHERE proxy_port IS NOT NULL",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, u16>(0))?;
    rows.collect::<rusqlite::Result<_>>()
        .map_err(StateError::from)
}

fn query_optional<T>(
    connection: &Connection,
    sql: &str,
    params: impl Params,
    read: impl FnOnce(&Row<'_>) -> Result<T>,
) -> Result<Option<T>> {
    connection
        .prepare_cached(sql)?
        .query(params)?
        .next()?
        .map(read)
        .transpose()
}

fn job_subject_from_row(row: &Row<'_>) -> rusqlite::Result<JobDiagnosticSubject> {
    let kind: String = row.get("kind")?;
    let scope: String = row.get("scope")?;
    Ok(JobDiagnosticSubject::from_job_identity(&kind, &scope))
}

fn job_from_row(row: &Row<'_>) -> Result<JobRecord> {
    Ok(JobRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        scope: row.get(2)?,
        status: JobStatus::from_database(row.get(3)?)?,
        started_at: row.get(4)?,
        finished_at: row.get(5)?,
        summary: row.get(6)?,
        error: row.get(7)?,
    })
}

fn port_assignment_from_row(row: &Row<'_>) -> Result<PortAssignment> {
    Ok(PortAssignment {
        owner: PortOwner::from_database(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)?,
        port: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn managed_resource_track_from_row(row: &Row<'_>) -> Result<ManagedResourceTrackRecord> {
    let resource_name: String = row.get(0)?;
    let track: String = row.get(1)?;
    let installed_version: Option<String> = row.get(3)?;
    validate_managed_resource_identity("name", &resource_name)?;
    validate_managed_resource_identity("track", &track)?;
    if let Some(version) = &installed_version {
        validate_managed_resource_identity("artifact version", version)?;
    }
    let context = format!("managed resource {resource_name:?} track {track:?}");
    Ok(ManagedResourceTrackRecord {
        resource_name,
        track,
        desired_state: ManagedResourceDesiredState::from_database(row.get(2)?)?,
        installed_version,
        current_artifact_path: row.get::<_, Option<String>>(4)?.map(Utf8PathBuf::from),
        env: parse_env_context(&context, &row.get::<_, String>(5)?)?,
        usage_count: row.get(6)?,
        removal_prune: row.get(7)?,
        removal_force: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn project_managed_resource_from_row(row: &Row<'_>) -> Result<ResourceTrack> {
    let resource_name: String = row.get(1)?;
    let track: String = row.get(2)?;
    validate_managed_resource_identity("name", &resource_name)?;
    validate_managed_resource_identity("track", &track)?;
    // Reject corrupt ownership or timestamps even though only the track leaves this query.
    for column in [0, 3, 4] {
        row.get::<_, String>(column)?;
    }
    Ok(ResourceTrack {
        resource_name,
        track,
    })
}

fn resource_allocation_from_row(row: &Row<'_>) -> Result<ResourceAllocationRecord> {
    let project_id: String = row.get(1)?;
    let resource_name: String = row.get(2)?;
    let track: String = row.get(3)?;
    let allocation_name: String = row.get(4)?;
    let generated_name: String = row.get(5)?;
    validate_resource_allocation_identity("resource", &resource_name)?;
    validate_concrete_track(&track)?;
    validate_resource_allocation_name(&allocation_name)?;
    validate_resource_allocation_identity("generated name", &generated_name)?;
    let context =
        format!("resource allocation {project_id:?}/{resource_name:?}/{allocation_name:?}");
    Ok(ResourceAllocationRecord {
        id: row.get(0)?,
        project_id,
        resource_name,
        track,
        allocation_name,
        generated_name,
        env: parse_env_context(&context, &row.get::<_, String>(6)?)?,
        status: ResourceAllocationStatus::from_database(row.get(7)?)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn project_env_warning_from_row(row: &Row<'_>) -> Result<ProjectEnvWarning> {
    let warning = ProjectEnvWarning {
        kind: row.get(1)?,
        message: row.get(2)?,
    };
    warning.validate()?;
    // Check the stored owner and timestamp even though the observation already carries both.
    row.get::<_, String>(0)?;
    row.get::<_, String>(3)?;
    Ok(warning)
}

fn runtime_observed_state_from_row(row: &Row<'_>) -> Result<RuntimeObservedStateRecord> {
    Ok(RuntimeObservedStateRecord {
        subject: RuntimeSubject::from_database(row.get(0)?, row.get(1)?)?,
        status: RuntimeObservedStatus::from_database(row.get(2)?)?,
        message: row.get(3)?,
        observed_at: row.get(4)?,
    })
}

fn project_from_row(row: &Row<'_>) -> Result<ProjectRecord> {
    let id: String = row.get(0)?;
    let track = row.get(5)?;
    let requested: String = row.get(11)?;
    let loaded: String = row.get(12)?;
    let ignored: String = row.get(13)?;
    let php_runtime = ProjectPhpRuntimeRecord {
        track,
        requested_extensions: PhpExtensions::Requested.parse(&id, &requested)?,
        loaded_extensions: PhpExtensions::Loaded.parse(&id, &loaded)?,
        ignored_extensions: PhpExtensions::Ignored.parse(&id, &ignored)?,
    };
    let path = Utf8PathBuf::from(row.get::<_, String>(1)?);
    let original_path = row
        .get::<_, Option<String>>(2)?
        .map(Utf8PathBuf::from)
        .unwrap_or_else(|| path.clone());
    let config_path = row
        .get::<_, Option<String>>(4)?
        .map(Utf8PathBuf::from)
        .unwrap_or_else(|| path.join("pv.yml"));
    let slug = row
        .get::<_, Option<String>>(8)?
        .ok_or_else(|| StateError::ProjectSlugMissing {
            project_id: id.clone(),
        })?;
    let mode = ProjectMode::from_database(row.get(9)?)?;
    Ok(ProjectRecord {
        id,
        slug,
        mode,
        proxy_port: row
            .get::<_, Option<u16>>(10)?
            .filter(|_| mode == ProjectMode::Served),
        path,
        original_path,
        primary_hostname: public_project_hostname(row.get(3)?),
        config_path,
        php_runtime,
        worktree: match row.get(14)? {
            Some(source_project_id) => Some(DiscoveredWorktree {
                source_project_id,
                worktree_id: row.get(15)?,
                first_reconciliation_pending: row.get(16)?,
            }),
            None => None,
        },
        removal_at: removal_at(row.get(17)?, row.get::<_, Option<String>>(14)?.is_some())?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn removal_at(missing_since: Option<String>, is_worktree: bool) -> Result<Option<OffsetDateTime>> {
    let period = if is_worktree {
        MISSING_WORKTREE_PERIOD
    } else {
        MISSING_PROJECT_PERIOD
    };
    Ok(missing_since
        .map(|since| parse_timestamp(&since))
        .transpose()?
        .and_then(|since| since.checked_add(period)))
}

fn validate_managed_resource_identity(kind: &'static str, value: &str) -> Result<()> {
    if identity::is_resource_component(value) {
        Ok(())
    } else {
        Err(StateError::InvalidManagedResourceIdentity {
            kind,
            value: value.to_string(),
        })
    }
}

fn validate_resource_track(resource_name: &str, track: &str) -> Result<()> {
    validate_managed_resource_identity("name", resource_name)?;
    validate_concrete_track(track)
}

fn validate_concrete_track(track: &str) -> Result<()> {
    validate_managed_resource_identity("track", track)?;
    if track == RESERVED_TRACK_NAME {
        return Err(StateError::ReservedConcreteTrack {
            track: track.to_string(),
        });
    }

    Ok(())
}

fn validate_resource_allocation_name(value: &str) -> Result<()> {
    if identity::is_allocation_name(value) {
        Ok(())
    } else {
        Err(StateError::InvalidResourceAllocationIdentity {
            kind: "allocation",
            value: value.to_string(),
        })
    }
}

fn validate_resource_allocation_identity(kind: &'static str, value: &str) -> Result<()> {
    if identity::is_resource_component(value) {
        Ok(())
    } else {
        Err(StateError::InvalidResourceAllocationIdentity {
            kind,
            value: value.to_string(),
        })
    }
}

/// Only loaded extensions become part of a runtime key. Preserve unrecognized
/// user requests in the requested and ignored lists so PV can explain them.
#[derive(Clone, Copy)]
enum PhpExtensions {
    Requested,
    Loaded,
    Ignored,
}

impl PhpExtensions {
    fn validate(self, extensions: &[String]) -> Result<()> {
        for name in extensions {
            let valid = match self {
                Self::Loaded => identity::is_ascii_word(name),
                Self::Requested | Self::Ignored => !name.trim().is_empty(),
            };
            if !valid {
                return Err(StateError::InvalidRuntimeSubject {
                    kind: "php_extension",
                    value: name.clone(),
                });
            }
        }
        Ok(())
    }

    fn encode(self, extensions: &[String]) -> Result<String> {
        self.validate(extensions)?;
        serde_json::to_string(extensions).map_err(|source| StateError::InvalidEnvJson {
            context: "Project PHP runtime extensions".to_string(),
            reason: source.to_string(),
        })
    }

    fn parse(self, project_id: &str, json: &str) -> Result<Vec<String>> {
        if json == "[]" {
            return Ok(Vec::new());
        }
        let names = serde_json::from_str::<Vec<String>>(json).map_err(|source| {
            let kind = match self {
                Self::Requested => "requested",
                Self::Loaded => "loaded",
                Self::Ignored => "ignored",
            };
            StateError::InvalidEnvJson {
                context: format!("Project {project_id:?} PHP {kind} extensions"),
                reason: source.to_string(),
            }
        })?;
        self.validate(&names)?;
        Ok(names)
    }
}

fn serialize_env_context(context: &str, env: &EnvContextValues) -> Result<String> {
    validate_env_context(context, env)?;
    serde_json::to_string(env).map_err(|source| StateError::InvalidEnvJson {
        context: context.to_string(),
        reason: source.to_string(),
    })
}

fn parse_env_context(context: &str, env_json: &str) -> Result<EnvContextValues> {
    let env = serde_json::from_str::<EnvContextValues>(env_json).map_err(|source| {
        StateError::InvalidEnvJson {
            context: context.to_string(),
            reason: source.to_string(),
        }
    })?;
    validate_env_context(context, &env)?;

    Ok(env)
}

fn validate_env_context(context: &str, env: &EnvContextValues) -> Result<()> {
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

fn configure_connection(connection: &Connection) -> Result<()> {
    configure_read_connection(connection)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    keep_wal_files_on_close(connection)
}

/// Keeps `pv.db-wal` and `pv.db-shm` when the last connection closes, instead of letting SQLite
/// delete them. A read-only connection that can't create them, as inside an agent sandbox, can
/// only open the database while they exist. Dropping a read-write [`Database`] empties the WAL.
fn keep_wal_files_on_close(connection: &Connection) -> Result<()> {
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

fn configure_read_connection(connection: &Connection) -> Result<()> {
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

fn terminal_job_status(result: std::result::Result<&str, &str>) -> (JobStatus, &'static str) {
    match result {
        Ok(_) => (JobStatus::Succeeded, "success"),
        Err(_) => (JobStatus::Failed, "failure"),
    }
}

fn commit_jobs<'a>(
    transaction: Transaction<'_>,
    diagnostics: impl IntoIterator<Item = (&'a str, &'a JobDiagnosticSubject)>,
    outcome: &str,
) -> Result<()> {
    for (id, subject) in diagnostics {
        let (kind, subject_id) = subject.database_identity();
        transaction
            .prepare_cached(
                "INSERT OR IGNORE INTO job_diagnostic_outcomes
                 (job_id, subject_kind, subject_id, outcome) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![id, kind, subject_id, outcome])?;
    }
    transaction
        .prepare_cached(
            "DELETE FROM jobs WHERE status != ?1 AND id NOT IN (
                SELECT id FROM jobs WHERE status != ?1 ORDER BY started_at DESC, id DESC LIMIT ?2
            )",
        )?
        .execute(params![JobStatus::Running.as_str(), RECENT_JOB_LIMIT])?;
    Ok(transaction.commit()?)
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
