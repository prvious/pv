use std::io;

use config::ConfigError;
use hickory_proto::ProtoError;
use hickory_proto::serialize::binary::DecodeError;
use platform::DNS_LISTEN_ADDRESS;
use protocol::ProtocolError;
use resources::{ManagedResourceCommandError, ManagedResourceUpdate, ResourcesError};
use serde_json::Error as JsonError;
use state::StateError;
use thiserror::Error;
use tokio::task::JoinError;
use tokio_util::codec::LinesCodecError;

use crate::caddy_admin::CaddyAdminError;
use crate::reconciliation::ReconciliationScopeParseError;

#[derive(Debug)]
pub struct ManagedResourceProjectFailure {
    resource_name: String,
    track: String,
    error: Box<DaemonError>,
}

impl ManagedResourceProjectFailure {
    pub(crate) fn new(resource_name: String, track: String, error: DaemonError) -> Self {
        Self {
            resource_name,
            track,
            error: Box::new(error),
        }
    }

    pub fn resource_name(&self) -> &str {
        &self.resource_name
    }

    pub fn track(&self) -> &str {
        &self.track
    }

    pub fn error(&self) -> &DaemonError {
        &self.error
    }

    pub(crate) fn into_error(self) -> DaemonError {
        *self.error
    }
}

#[derive(Debug)]
pub struct RuntimeReconciliationFailure {
    runtime_key: String,
    error: Box<DaemonError>,
}

impl RuntimeReconciliationFailure {
    pub(crate) fn new(runtime_key: String, error: DaemonError) -> Self {
        Self {
            runtime_key,
            error: Box::new(error),
        }
    }

    pub fn runtime_key(&self) -> &str {
        &self.runtime_key
    }

    pub fn error(&self) -> &DaemonError {
        &self.error
    }
}

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// The Gateway has no listeners for ports 80 and 443; the message says why and what to do.
    #[error("{message}")]
    GatewayListeners { message: String },

    /// Another program held the assigned DNS port, and the helper couldn't point `.test` lookups
    /// at a new one.
    #[error("{bind_error}; moving PV's DNS resolver to port {port} failed: {source}")]
    DnsPortMove {
        port: u16,
        bind_error: Box<DaemonError>,
        #[source]
        source: platform::PlatformError,
    },

    #[error(
        "{source}; additionally failed to remove daemon socket during startup cleanup: {cleanup}"
    )]
    StartupCleanupFailed {
        #[source]
        source: Box<DaemonError>,
        cleanup: Box<DaemonError>,
    },

    #[error("{source}; additionally failed to clean up runtime `{runtime}` transaction: {cleanup}")]
    RuntimeCleanupFailed {
        runtime: String,
        #[source]
        source: Box<DaemonError>,
        cleanup: Box<DaemonError>,
    },

    #[error("Caddy update failed with `{source}`; compensation also failed: {compensation}")]
    CaddyUpdateCompensationFailed {
        #[source]
        source: Box<DaemonError>,
        compensation: Box<DaemonError>,
    },

    #[error(
        "Managed Resource update failed with `{source}`; reconciliation also failed: {reconciliation}"
    )]
    PartialUpdateReconciliationFailed {
        #[source]
        source: Box<DaemonError>,
        reconciliation: Box<DaemonError>,
    },

    #[error("Project apply failed with `{source}`; resource repair also failed: {repair}")]
    ProjectApplyAfterResourceRepairFailed {
        #[source]
        source: Box<DaemonError>,
        repair: Box<DaemonError>,
    },

    #[error(
        "Managed Resource update partially completed: {}; remaining update failed: {source}",
        managed_resource_partial_update_summary(.update)
    )]
    ManagedResourcePartialUpdateFailed {
        update: ManagedResourceUpdate,
        #[source]
        source: Box<DaemonError>,
    },

    #[error("{source}; {blocked_tracks}")]
    ManagedResourceUpdateWithBlockedTracks {
        #[source]
        source: Box<DaemonError>,
        blocked_tracks: String,
    },

    #[error("daemon socket is already in use at {path:?}")]
    SocketInUse { path: String },

    #[error("daemon protocol JSON error: {0}")]
    Json(#[from] JsonError),

    #[error("daemon protocol frame error: {0}")]
    Frame(#[from] LinesCodecError),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("daemon protocol error: daemon {phase} timed out")]
    ProtocolTimedOut { phase: &'static str },

    #[error("daemon protocol error: daemon protocol mismatch; run `pv daemon:restart`")]
    ProtocolMismatch { expected: u16, actual: u16 },

    #[error("daemon protocol error: {reason}")]
    UnexpectedProtocolResponse { reason: String },

    #[error("daemon protocol error: {message}")]
    DaemonRejected { message: String },

    #[error("Caddy admin error: {0}")]
    CaddyAdmin(#[from] CaddyAdminError),

    #[error("DNS request decode error: {0}")]
    DnsDecode(#[from] DecodeError),

    #[error("DNS response encode error: {0}")]
    DnsEncode(#[from] ProtoError),

    #[error("DNS resolver failed to bind {protocol} on {DNS_LISTEN_ADDRESS}:{port}: {source}")]
    DnsBind {
        protocol: &'static str,
        port: u16,
        #[source]
        source: io::Error,
    },

    #[error("state error: {0}")]
    State(#[from] StateError),

    #[error("reconciliation scope error: {0}")]
    ReconciliationScope(#[from] ReconciliationScopeParseError),

    #[error("Project config error: {0}")]
    Config(#[from] ConfigError),

    #[error("Project `{project_id}` env dependencies cannot be refreshed: {reason}")]
    ProjectEnvDependenciesNotApplied { project_id: String, reason: String },

    #[error(
        "Project `{project_id}` Managed Resource allocation failed with `{allocation}`; additionally failed to record the Project failure: {recording}"
    )]
    ProjectAllocationFailureRecordingFailed {
        project_id: String,
        allocation: Box<DaemonError>,
        #[source]
        recording: Box<DaemonError>,
    },

    #[error(
        "Project `{project_id}` env reconciliation failed with `{reconciliation}`; additionally failed to record the Project failure: {recording}"
    )]
    ProjectEnvFailureRecordingFailed {
        project_id: String,
        reconciliation: Box<DaemonError>,
        #[source]
        recording: Box<DaemonError>,
    },

    #[error(
        "Managed Resource `{resource_name}` track `{track}` reconciliation failed with `{reconciliation}`; additionally failed to record the runtime failure: {recording}"
    )]
    ManagedResourceRuntimeFailureRecordingFailed {
        resource_name: String,
        track: String,
        reconciliation: Box<DaemonError>,
        #[source]
        recording: Box<DaemonError>,
    },

    #[error("Managed Resource error: {0}")]
    Resources(#[from] ResourcesError),

    #[error("Managed Resource command failed: {0}")]
    ManagedResourceCommand(#[from] ManagedResourceCommandError),

    #[error("platform error: {0}")]
    Platform(#[from] platform::PlatformError),

    #[error("Managed Resource default installs failed: {}", default_install_failures(.failures))]
    ManagedResourceDefaultInstallFailures { failures: Vec<String> },

    #[error(
        "Project Managed Resource reconciliation failed: {}",
        project_resource_failures(.failures)
    )]
    ManagedResourceProjectFailures {
        failures: Vec<ManagedResourceProjectFailure>,
    },

    #[error(transparent)]
    ProjectResourceInstallation { source: Box<DaemonError> },

    #[error("{project_label}: {source}")]
    ProjectReconciliation {
        project_label: String,
        source: Box<DaemonError>,
    },

    #[error("System reconciliation failed: {}", system_reconciliation_failures(.failures))]
    SystemReconciliationFailures { failures: Vec<DaemonError> },

    #[error("runtime reconciliation failed: {}", runtime_reconciliation_failures(.failures))]
    RuntimeReconciliationFailures {
        failures: Vec<RuntimeReconciliationFailure>,
    },

    #[error("runtime shutdown failed; recovery records were kept: {}", runtime_reconciliation_failures(.failures))]
    RuntimeStopFailures {
        failures: Vec<RuntimeReconciliationFailure>,
    },

    #[error("cleanup of process {pid} is unproven: {reason}")]
    RuntimeCleanupUnproven { pid: u32, reason: String },

    #[error("monitor socket path {path} is longer than the {limit}-byte Unix socket limit")]
    MonitorSocketPathTooLong {
        path: camino::Utf8PathBuf,
        limit: usize,
    },

    #[error(
        "the monitor of `{subject}` left records for instance {instance}; recover them before starting it again"
    )]
    MonitorUnresolved { subject: String, instance: String },

    #[error("the monitor of `{subject}` failed to start: {message}")]
    MonitorStartupFailed { subject: String, message: String },

    #[error("a service is still starting. Retry this command in a few seconds")]
    RuntimeStillStarting,

    #[error("the monitor of `{subject}` is unavailable: {reason}")]
    MonitorUnavailable { subject: String, reason: String },

    #[error("the monitor of `{subject}` rejected the request ({kind}): {message}")]
    MonitorRejected {
        subject: String,
        kind: crate::monitor::MonitorErrorKind,
        message: String,
    },

    #[error("runtime record is incomplete or invalid: {path}")]
    InvalidRuntimeRecord { path: camino::Utf8PathBuf },

    #[error(
        "monitor record {path} uses unsupported protocol {version}; run `pv daemon:disable` with the PV version that started the runtime, then run `pv setup` with this version"
    )]
    IncompatibleMonitorRecord {
        path: camino::Utf8PathBuf,
        version: u64,
    },

    #[error(
        "monitor record {path} is corrupt: {source}; restart your computer, move the corrupt record and any runtime metadata for that service aside, then run `pv setup`"
    )]
    CorruptMonitorRecord {
        path: camino::Utf8PathBuf,
        #[source]
        source: JsonError,
    },

    #[error(
        "cannot prove Postgres stopped using {path}; stop the existing Postgres server or restart your computer, then run `pv setup`"
    )]
    UnprovenPostgresLock { path: camino::Utf8PathBuf },

    #[error(
        "cannot confirm Postgres stopped using {path}. Stop the Postgres server or restart your computer, then retry this command"
    )]
    PostgresDataMayBeInUse { path: camino::Utf8PathBuf },

    #[error(
        "cannot prove the previous runtime stopped using {path}; restart your computer, move that runtime record aside, then run `pv daemon:restart`"
    )]
    UnprovenUnmonitoredRuntime { path: camino::Utf8PathBuf },

    #[error(
        "cannot confirm that `{subject}` stopped: {source}; restart your computer, then run `pv daemon:restart`"
    )]
    RuntimeReplacementBlocked {
        subject: String,
        #[source]
        source: Box<DaemonError>,
    },

    #[error("cannot read daemon identity record {path}: {source}")]
    InvalidDaemonProcessRecord {
        path: camino::Utf8PathBuf,
        #[source]
        source: JsonError,
    },

    #[error("Redis request failed: {0}")]
    Redis(#[from] redis::RedisError),

    #[error("daemon task failed: {0}")]
    Task(#[from] JoinError),

    #[error("file watcher error: {0}")]
    Watch(#[from] notify::Error),

    #[error("process `{name}` started without an observable pid")]
    MissingProcessId { name: String },

    #[error("process `{name}` started without observable identity for pid {pid}")]
    MissingProcessIdentity { name: String, pid: u32 },

    #[error("process {pid} stopped matching its recorded identity before cleanup")]
    RuntimeProcessIdentityChanged { pid: u32 },

    #[error("readiness check `{check}` timed out after {timeout_ms}ms; last error: {last_error:?}")]
    ReadinessTimedOut {
        check: String,
        timeout_ms: u128,
        last_error: Option<String>,
    },

    #[error("Managed Resource runtime `{resource}` is not supported yet")]
    UnsupportedManagedResourceRuntime { resource: String },

    #[error(
        "Managed Resource runtime `{name}` is listening but no PV-owned process could be verified"
    )]
    NonPvManagedResourceRuntimeListener { name: String },

    #[error(
        "Managed Resource runtime `{resource}` track `{track}` is missing installed artifact path"
    )]
    ManagedResourceArtifactMissing { resource: String, track: String },

    #[error("Managed Resource `{resource}` track `{track}` is not running")]
    ManagedResourceNotRunning { resource: String, track: String },

    #[error("no running PHP workers for track {track}")]
    NoRunningPhpWorkers { track: String },

    #[error(
        "A configuration change for PHP track {track} workers has not been applied yet. See `pv status`."
    )]
    PhpWorkerConfigNotApplied { track: String },

    #[error("PHP worker {runtime_key} failed to restart: {source}. See the worker log at {log}")]
    PhpWorkerRestartFailed {
        runtime_key: String,
        log: camino::Utf8PathBuf,
        source: Box<DaemonError>,
    },

    #[error("PostgreSQL configuration check failed for {path}: {message}")]
    PostgresConfigCheckFailed {
        path: camino::Utf8PathBuf,
        message: String,
    },

    #[error("PostgreSQL failed to start: {source}. Check {config} and see the track log at {log}")]
    PostgresRuntimeStartFailed {
        config: camino::Utf8PathBuf,
        log: camino::Utf8PathBuf,
        source: Box<DaemonError>,
    },

    #[error("Managed Resource runtime `{resource}` track `{track}` is marked removed")]
    ManagedResourceTrackRemoved { resource: String, track: String },

    #[error(
        "`{resource}` track `{track}` isn't installed, so PV can't delete this object; run `pv {resource}:install {track}` and PV deletes it"
    )]
    CleanupTrackNotInstalled { resource: String, track: String },

    #[error("Managed Resource runtime `{resource}` track `{track}` is missing port `{port}`")]
    ManagedResourcePortMissing {
        resource: String,
        track: String,
        port: String,
    },

    #[error(
        "Managed Resource runtime `{resource}` track `{track}` uses reserved port name `{port}`"
    )]
    ManagedResourcePortNameReserved {
        resource: String,
        track: String,
        port: String,
    },

    #[error(
        "invalid SQL database identifier `{identifier}`: identifiers must use ASCII alphanumeric characters and underscores"
    )]
    InvalidSqlIdentifier { identifier: String },

    #[error("SQL admin error: {0}")]
    SqlAdmin(#[from] sqlx::Error),

    #[error("time formatting failed: {0}")]
    TimeFormat(#[from] time::error::Format),
}

fn default_install_failures(failures: &[String]) -> String {
    failures.join("; ")
}

fn system_reconciliation_failures(failures: &[DaemonError]) -> String {
    failures
        .iter()
        .map(|failure| match failure {
            DaemonError::ProjectReconciliation {
                project_label,
                source,
            } if matches!(source.as_ref(), DaemonError::ProjectResourceInstallation { .. }) => {
                format!("{project_label}: Project application stopped after resource installation failed")
            }
            _ => failure.to_string(),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn project_resource_failures(failures: &[ManagedResourceProjectFailure]) -> String {
    failures
        .iter()
        .map(|failure| {
            format!(
                "{} {}: {}",
                failure.resource_name, failure.track, failure.error
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn runtime_reconciliation_failures(failures: &[RuntimeReconciliationFailure]) -> String {
    failures
        .iter()
        .map(|failure| format!("{}: {}", failure.runtime_key, failure.error))
        .collect::<Vec<_>>()
        .join("; ")
}

fn managed_resource_partial_update_summary(update: &ManagedResourceUpdate) -> String {
    let installs = update
        .installs()
        .iter()
        .map(|install| {
            format!(
                "{} track {} to {}",
                install.resource_name(),
                install.track(),
                install.artifact_version()
            )
        })
        .collect::<Vec<_>>();

    format!(
        "updated {} artifact(s) ({})",
        installs.len(),
        installs.join(", ")
    )
}
