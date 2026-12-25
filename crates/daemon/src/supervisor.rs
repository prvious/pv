use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::{fmt, future::Future, io};

use camino::{Utf8Path, Utf8PathBuf};
use futures_util::future::{BoxFuture, OptionFuture};
use platform::clock::{self, Deadline, Limit};
use rustix::process::{Pid, Signal, WaitOptions, kill_process, kill_process_group, waitpid};
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use state::{MonitorReservation, PvPaths, fs, timestamp};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_rustls::TlsConnector;

use crate::monitor::{
    self, LiveRuntime, MonitorCleanup, MonitorExit, MonitorStart, MonitorState, MonitorStop,
};
use crate::{DaemonError, Result, structured_log};

const ADMIN_POLL_INTERVAL: Duration = Duration::from_millis(50);
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(25);
const FIRST_READINESS_RETRY: Duration = Duration::from_millis(5);
/// The most one readiness probe may take before PV counts it as failed and probes again.
pub const READINESS_PROBE_TIMEOUT: Limit = Limit::new("readiness probe", Duration::from_secs(1));
/// How long past a stop's grace period to wait for its monitor: the SIGKILL wait and the final
/// group check, with room to spare.
const MONITOR_STOP_MARGIN: Duration = Duration::from_secs(5);
/// Time for the PostgreSQL postmaster to terminate its own backends after SIGQUIT.
const POSTGRES_IMMEDIATE_SHUTDOWN_GRACE: Limit =
    Limit::new("PostgreSQL immediate shutdown", Duration::from_secs(10));
/// Time for the processes of a Postgres that ended to exit by themselves. Idle ones do so within
/// milliseconds.
pub const POSTGRES_LEFTOVER_GRACE: Limit =
    Limit::new("Postgres leftover exit", Duration::from_secs(1));
/// Time for them to exit after SIGKILL.
const POSTGRES_LEFTOVER_KILL_TIMEOUT: Limit =
    Limit::new("Postgres leftover kill", Duration::from_secs(5));
/// How long a process group gets to exit after SIGKILL.
const PROCESS_GROUP_KILL_TIMEOUT: Limit = Limit::new("process group kill", Duration::from_secs(1));
/// Use the remaining stop margin for late exit evidence, reserving time for the last reply.
pub const MONITOR_CLEANUP_VERIFICATION: Limit = Limit::new(
    "monitor cleanup verification",
    MONITOR_STOP_MARGIN
        .saturating_sub(PROCESS_GROUP_KILL_TIMEOUT.duration())
        .saturating_sub(Duration::from_millis(50)),
);
const PRIVATE_ENVIRONMENT_REDACTION: &str = "<redacted>";
const PRIVATE_ENVIRONMENT_FINGERPRINT_PREFIX: &str = "sha256:v1:";
// ponytail: A forward clock step larger than this margin can still misclassify a live lock.
// Record the boot session ID beside the data directory when PV starts Postgres to remove that limit.
const POSTGRES_BOOT_TIME_MARGIN_SECS: u64 = 10 * 60;
pub(crate) const RUNTIME_READINESS_CONCURRENCY_LIMIT: usize = 4;

/// The signal that begins a runtime's graceful shutdown.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopSignal {
    /// SIGTERM.
    Terminate,
    /// SIGINT, for runtimes whose SIGTERM shutdown waits on clients, such as PostgreSQL's smart
    /// shutdown. PostgreSQL's SIGINT is its fast shutdown: it disconnects clients and still writes
    /// a shutdown checkpoint.
    Interrupt,
}

#[derive(Clone, Eq, PartialEq)]
pub struct ProcessSpec {
    pub name: String,
    pub command: Utf8PathBuf,
    pub arguments: Vec<String>,
    pub private_environment: BTreeMap<String, String>,
    pub config_path: Utf8PathBuf,
    pub config_fingerprint: Option<String>,
    pub log_path: Utf8PathBuf,
    pub metadata_path: Utf8PathBuf,
    pub resource_name: String,
    pub track: String,
}

impl fmt::Debug for ProcessSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("ProcessSpec");
        debug.field("name", &self.name);
        debug.field("command", &self.command);
        debug.field("arguments", &self.arguments);
        if !self.private_environment.is_empty() {
            debug.field(
                "private_environment",
                &PrivateEnvironmentDebug(&self.private_environment),
            );
        }
        debug.field("config_path", &self.config_path);
        if let Some(config_fingerprint) = &self.config_fingerprint {
            debug.field("config_fingerprint", config_fingerprint);
        }
        debug.field("log_path", &self.log_path);
        debug.field("metadata_path", &self.metadata_path);
        debug.field("resource_name", &self.resource_name);
        debug.field("track", &self.track);
        debug.finish()
    }
}

pub(crate) struct PrivateEnvironmentDebug<'a>(pub(crate) &'a BTreeMap<String, String>);

impl fmt::Debug for PrivateEnvironmentDebug<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_map()
            .entries(
                self.0
                    .keys()
                    .map(|name| (name, PRIVATE_ENVIRONMENT_REDACTION)),
            )
            .finish()
    }
}

/// A runtime this supervisor has just started under a monitor.
pub struct ManagedProcess {
    paths: PvPaths,
    pid: u32,
    /// The runtime's birth identity, or `None` if it had exited before the monitor reported it.
    start_identity: Option<platform::ProcessStartIdentity>,
    subject: String,
    instance: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RecordedConfigFingerprint {
    /// Bytes committed as applied; service readiness may remain unverified under the preserve policy.
    Applied(String),
    /// A transaction marked the runtime for replacement; its config is unproven.
    Pending,
}

/// A runtime whose monitor still runs it as its record names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnedRuntime {
    paths: PvPaths,
    subject: String,
    live: LiveRuntime,
    command: Utf8PathBuf,
    replacement_required: bool,
    applied_config_fingerprint: Option<String>,
    desired_config_fingerprint: Option<String>,
}

pub struct AdminProbe {
    name: String,
    check: Box<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>,
}

impl fmt::Debug for AdminProbe {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.name)
    }
}

#[derive(Debug)]
pub enum ReadinessCheck {
    /// A resource admin operation can use the whole startup budget.
    Admin(AdminProbe),
    Tcp {
        host: String,
        port: u16,
    },
    GatewayIdentity {
        http_host: String,
        http_port: u16,
        https_host: String,
        https_port: u16,
        server_name: String,
        path: String,
        expected_body: String,
        ca_certificate_path: Utf8PathBuf,
    },
    /// A plain HTTP request with its own `Host`, answered by an exact body.
    WorkerIdentity {
        host: String,
        port: u16,
        server_name: String,
        path: String,
        expected_body: String,
    },
    RedisPing {
        host: String,
        port: u16,
    },
    Http {
        host: String,
        port: u16,
        path: String,
    },
}

/// A runtime's record beside its monitor: its spec identity and config proofs.
#[derive(Deserialize, Eq, PartialEq, Serialize)]
struct RuntimeMetadata {
    name: String,
    /// The runtime's pid when it started, for diagnostics; ownership comes from the monitor.
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitor_instance: Option<String>,
    command: String,
    arguments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    private_environment_fingerprint: Option<String>,
    #[serde(default)]
    config_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config_fingerprint: Option<String>,
    #[serde(default)]
    resource_name: String,
    #[serde(default)]
    track: String,
    #[serde(default, skip_serializing_if = "is_false")]
    replacement_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_config_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    desired_config_fingerprint: Option<String>,
    log_path: String,
    started_at: String,
}

/// Starts `spec`'s runtime under a new monitor, run by the installed `pv`, and records it.
pub async fn start(paths: &PvPaths, spec: &ProcessSpec) -> Result<ManagedProcess> {
    start_with_listeners(paths, spec, None).await
}

/// Starts the Gateway as [`start`] does, serving `listeners` at descriptors
/// 3 and 4.
pub async fn start_gateway(
    paths: &PvPaths,
    spec: &ProcessSpec,
    listeners: &platform::GatewayListeners,
) -> Result<ManagedProcess> {
    start_with_listeners(paths, spec, Some(listeners)).await
}

async fn start_with_listeners(
    paths: &PvPaths,
    spec: &ProcessSpec,
    listeners: Option<&platform::GatewayListeners>,
) -> Result<ManagedProcess> {
    state::fs::ensure_layout(paths)?;
    let subject = monitor_subject(paths, &spec.metadata_path)?;
    // A monitor left by a cancelled start or an earlier daemon must not outlive its subject.
    stop_subject(paths, &spec.metadata_path).await?;
    if let Some(track) = subject.strip_prefix("resources/postgres/") {
        let reservation = MonitorReservation::acquire(paths, &subject)?;
        let data = paths.resource_data_dir("postgres", track);
        match read_postgres_lock(&data)? {
            Some(PostgresLock::EarlierBoot(path)) => {
                // The last one is enough to explain a cluster that doesn't start.
                fs::rename(&path, &data.join("postmaster.pid.earlier-boot"))?;
            }
            Some(PostgresLock::Live(path)) => {
                return Err(DaemonError::UnprovenPostgresLock { path });
            }
            // Postgres handles stale locks and checks for surviving backends on startup.
            Some(PostgresLock::Stale) | None => {}
        }
        reservation.finish_check()?;
    }

    let state = monitor::start_monitor(
        paths,
        &paths.active_pv_binary(),
        MonitorStart {
            subject: subject.clone(),
            command: spec.command.clone(),
            arguments: spec.arguments.clone(),
            private_environment: spec.private_environment.clone(),
            log_path: spec.log_path.clone(),
            fallback_stop: stop_policy(&subject),
            lifeline_fd: None,
        },
        listeners,
    )
    .await?;
    let instance = monitor::recorded_monitor_instance(paths, &subject)?.ok_or_else(|| {
        DaemonError::MonitorUnavailable {
            subject: subject.clone(),
            reason: "the monitor published no record".to_owned(),
        }
    })?;
    let process = ManagedProcess {
        paths: paths.clone(),
        pid: state.runtime_pid,
        start_identity: platform::inspect_process_start_identity(state.runtime_pid)?,
        subject,
        instance,
    };
    if let Err(error) = write_runtime_metadata(spec, process.pid, &process.instance) {
        let _stop_result = stop_monitored_runtime(
            paths,
            &process.subject,
            &process.instance,
            None,
            structured_log::runtime_exited,
        )
        .await;
        return Err(error);
    }

    Ok(process)
}

/// Whether a monitor for `metadata_path`'s subject still runs its runtime, recorded or not.
pub(crate) fn subject_runtime_is_live(paths: &PvPaths, metadata_path: &Utf8Path) -> Result<bool> {
    let subject = monitor_subject(paths, metadata_path)?;

    Ok(monitor::live_runtime(paths, &subject)?.is_some())
}

/// Stops `subject`'s monitored runtime for disable or uninstall, by its usual stop.
pub(crate) async fn stop_monitored_for_shutdown(paths: &PvPaths, subject: &str) -> Result<bool> {
    let Some(instance) = monitor::recorded_monitor_instance(paths, subject)? else {
        return Ok(false);
    };
    stop_monitored_runtime(
        paths,
        subject,
        &instance,
        None,
        structured_log::shutdown_runtime_exited,
    )
    .await?;
    Ok(true)
}

/// Stops and releases whatever monitor `metadata_path`'s subject has, including one with no
/// record beside it, one whose runtime has exited, and one that died. Returns whether there
/// was one.
pub async fn stop_subject(paths: &PvPaths, metadata_path: &Utf8Path) -> Result<bool> {
    let subject = monitor_subject(paths, metadata_path)?;
    let blocked = |source| DaemonError::RuntimeReplacementBlocked {
        subject: subject.clone(),
        source: Box::new(source),
    };
    let Some(instance) = monitor::recorded_monitor_instance(paths, &subject)? else {
        let reservation =
            MonitorReservation::acquire(paths, &subject).map_err(|error| blocked(error.into()))?;
        if let Some(instance) = monitor::recorded_monitor_instance(paths, &subject)? {
            return Err(blocked(DaemonError::MonitorUnresolved {
                subject: subject.clone(),
                instance,
            }));
        }
        require_no_unmonitored_runtime(paths, metadata_path, &subject).await?;
        reservation
            .finish_check()
            .map_err(|error| blocked(error.into()))?;
        return Ok(false);
    };
    stop_monitored_runtime(
        paths,
        &subject,
        &instance,
        None,
        structured_log::runtime_exited,
    )
    .await
    .map_err(blocked)?;
    if let Some(PostgresLock::Live(path)) = postgres_lock(paths, &subject)? {
        return Err(DaemonError::UnprovenPostgresLock { path });
    }
    // Failed adoption may leave unreadable metadata. The monitor has now proved the stop.
    if subject_resource_name(&subject) == "postgres"
        || matches!(
            read_runtime_metadata(metadata_path),
            Err(DaemonError::Json(_))
        )
    {
        fs::remove_file_if_exists(metadata_path)?;
    }

    Ok(true)
}

/// Fails while a runtime without a monitor may still run. The caller holds `subject`'s reservation.
pub(crate) async fn require_no_unmonitored_runtime(
    paths: &PvPaths,
    metadata_path: &Utf8Path,
    subject: &str,
) -> Result<()> {
    stop_postgres_leftovers(paths, subject).await?;
    if let Some(PostgresLock::Live(path)) = postgres_lock(paths, subject)? {
        return Err(DaemonError::UnprovenPostgresLock { path });
    }
    let pid_path = metadata_path.with_extension("pid");
    if fs::path_entry_exists(&pid_path)? {
        return Err(DaemonError::UnprovenUnmonitoredRuntime { path: pid_path });
    }
    let Some(content) = fs::read_optional_to_string(metadata_path)? else {
        return Ok(());
    };
    let unproven = || DaemonError::UnprovenUnmonitoredRuntime {
        path: metadata_path.to_owned(),
    };
    let record: serde_json::Value = serde_json::from_str(&content).map_err(|_| unproven())?;
    let pid = record["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid != 0)
        .ok_or_else(unproven)?;
    if platform::inspect_process_start_identity(pid)?.is_some() || !process_group_has_exited(pid)? {
        return Err(unproven());
    }
    Ok(())
}

fn postgres_lock(paths: &PvPaths, subject: &str) -> Result<Option<PostgresLock>> {
    let Some(track) = subject.strip_prefix("resources/postgres/") else {
        return Ok(None);
    };
    read_postgres_lock(&paths.resource_data_dir("postgres", track))
}

/// The runtime `spec` describes, if its monitor still runs it as recorded.
pub fn verify_ownership(paths: &PvPaths, spec: &ProcessSpec) -> Result<Option<OwnedRuntime>> {
    let Some(metadata) = runtime_metadata_for_adoption(&spec.metadata_path)? else {
        return Ok(None);
    };
    if !metadata.matches(spec) {
        return Ok(None);
    }

    owned_runtime(paths, &spec.metadata_path, metadata)
}

/// Returns recorded config identity without proving that a process is alive.
pub(crate) fn recorded_config_fingerprint(
    paths: &PvPaths,
    spec: &ProcessSpec,
) -> Result<Option<RecordedConfigFingerprint>> {
    let Some(metadata) = runtime_metadata_for_adoption(&spec.metadata_path)? else {
        return Ok(None);
    };
    // A new CA invalidates the Gateway process, but its last applied routes
    // can still be verified against the saved config after the process exits.
    if metadata.matches_launch(spec) && metadata.monitor_instance.is_some() {
        return Ok(metadata.recorded_config_fingerprint());
    }

    // The installed artifact changed under a live runtime: prove the prior recording
    // against its recorded spec so old applied fingerprints stay readable. Live
    // ownership decisions still use verify_ownership against the current spec.
    Ok(adopt_recorded(paths, &spec.metadata_path)?
        .and_then(|runtime| runtime.applied_config_fingerprint)
        .map(RecordedConfigFingerprint::Applied))
}

/// A change in the proof attached to the runtime's configuration.
pub enum ConfigUpdate<'a> {
    Pending(&'a str),
    Applied(&'a str),
    /// The load was rejected. The previous applied fingerprint may be unknown.
    Restored(Option<&'a str>),
}

impl ConfigUpdate<'_> {
    pub fn record(self, paths: &PvPaths, spec: &ProcessSpec) -> Result<bool> {
        let Some(mut metadata) = read_runtime_metadata(&spec.metadata_path)? else {
            return Ok(false);
        };
        if !metadata.matches(spec)
            || owned_monitor(paths, &spec.metadata_path, &metadata)?.is_none()
        {
            return Ok(false);
        }

        metadata.replacement_required = matches!(self, Self::Pending(_));
        let applied = match self {
            Self::Pending(desired) => {
                metadata.desired_config_fingerprint = Some(desired.to_owned());
                None
            }
            Self::Applied(fingerprint) => {
                metadata.desired_config_fingerprint = Some(fingerprint.to_owned());
                Some(fingerprint)
            }
            Self::Restored(previous) => {
                // Keep the newer desired fingerprint so the health tick can retry it.
                if metadata.desired_config_fingerprint.is_none() {
                    metadata.desired_config_fingerprint = previous.map(str::to_owned);
                }
                previous
            }
        };
        metadata.applied_config_fingerprint = applied.map(str::to_owned);
        fs::write_sensitive_file(&spec.metadata_path, &serde_json::to_string(&metadata)?)?;
        Ok(true)
    }
}

/// The runtime recorded at `metadata_path`, if its monitor still runs it, whatever its
/// current spec.
pub fn adopt_recorded(paths: &PvPaths, metadata_path: &Utf8Path) -> Result<Option<OwnedRuntime>> {
    let Some(metadata) = runtime_metadata_for_adoption(metadata_path)? else {
        return Ok(None);
    };

    owned_runtime(paths, metadata_path, metadata)
}

fn owned_runtime(
    paths: &PvPaths,
    metadata_path: &Utf8Path,
    metadata: RuntimeMetadata,
) -> Result<Option<OwnedRuntime>> {
    let Some((subject, live)) = owned_monitor(paths, metadata_path, &metadata)? else {
        return Ok(None);
    };

    Ok(Some(OwnedRuntime {
        paths: paths.clone(),
        subject,
        live,
        command: metadata.command.into(),
        replacement_required: metadata.replacement_required,
        applied_config_fingerprint: if metadata.replacement_required {
            None
        } else {
            metadata.applied_config_fingerprint
        },
        desired_config_fingerprint: metadata.desired_config_fingerprint,
    }))
}

/// The subject and live runtime of the monitor `metadata` names, while it still runs the
/// recorded runtime.
fn owned_monitor(
    paths: &PvPaths,
    metadata_path: &Utf8Path,
    metadata: &RuntimeMetadata,
) -> Result<Option<(String, LiveRuntime)>> {
    let Some(instance) = &metadata.monitor_instance else {
        return Ok(None);
    };
    let subject = monitor_subject(paths, metadata_path)?;
    Ok(monitor::live_runtime(paths, &subject)?
        .filter(|live| &live.instance == instance && live.runtime_pid == metadata.pid)
        .map(|live| (subject, live)))
}

impl ManagedProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the runtime has exited. An identity lookup never finds an exited process, so a
    /// changed identity is enough; the monitor keeps the exit status.
    pub fn has_exited(&self) -> Result<bool> {
        let Some(start_identity) = self.start_identity else {
            return Ok(true);
        };

        Ok(platform::inspect_process_start_identity(self.pid)? != Some(start_identity))
    }

    pub async fn stop(self, grace_period: Duration) -> Result<()> {
        stop_monitored_runtime(
            &self.paths,
            &self.subject,
            &self.instance,
            Some(grace_period),
            structured_log::runtime_exited,
        )
        .await
    }
}

pub(crate) async fn wait_for_started_runtime_readiness<T>(
    process: &ManagedProcess,
    runtime_name: &str,
    readiness: impl Future<Output = Result<T>>,
    process_exit_poll_interval: Duration,
) -> Result<T> {
    tokio::pin!(readiness);
    loop {
        let failure = tokio::select! {
            result = &mut readiness => match result {
                Ok(value) => return Ok(value),
                Err(error) => Some(error),
            },
            () = clock::poll(process_exit_poll_interval) => None,
        };
        if process.has_exited()? {
            return Err(runtime_exited_before_readiness_error(runtime_name));
        }
        if let Some(error) = failure {
            return Err(error);
        }
    }
}

pub(crate) fn runtime_exited_before_readiness_error(runtime_name: &str) -> DaemonError {
    DaemonError::unexpected(format!(
        "runtime `{runtime_name}` exited before readiness was verified"
    ))
}

impl OwnedRuntime {
    pub fn pid(&self) -> u32 {
        self.live.runtime_pid
    }

    pub fn replacement_required(&self) -> bool {
        self.replacement_required
    }

    pub fn applied_config_fingerprint(&self) -> Option<&str> {
        self.applied_config_fingerprint.as_deref()
    }

    pub(crate) fn has_applied_desired_config(&self) -> bool {
        self.desired_config_fingerprint
            .as_ref()
            .is_some_and(|desired| self.applied_config_fingerprint.as_ref() == Some(desired))
    }

    pub(crate) fn uses_current_artifact(&self, artifact_root: &Utf8Path) -> bool {
        !self.replacement_required() && self.command.starts_with(artifact_root)
    }

    pub(crate) fn has_unapplied_config_change(&self) -> bool {
        self.desired_config_fingerprint != self.applied_config_fingerprint
    }

    pub async fn stop(self, grace_period: Duration) -> Result<()> {
        stop_monitored_runtime(
            &self.paths,
            &self.subject,
            &self.live.instance,
            Some(grace_period),
            structured_log::runtime_exited,
        )
        .await
    }
}

/// Probe at least once. Bounded probes keep the last completed error if the budget
/// cuts off a retry. A probe allowed the whole budget reports its own timeout.
pub(crate) async fn poll_readiness<T, E, F: Future<Output = std::result::Result<T, String>>>(
    budget: &Limit,
    probe_limit: Option<&Limit>,
    interval: Duration,
    mut before_probe: impl FnMut() -> std::result::Result<(), E>,
    mut probe: impl FnMut() -> F,
    timed_out: impl FnOnce(Option<String>) -> E,
) -> std::result::Result<T, E> {
    let deadline = Deadline::after(budget);
    let limit = probe_limit.unwrap_or(budget);
    let mut last_error = None;
    // Many local listeners start just after the first probe. Back off to the
    // usual interval while slower services initialize or recover.
    let mut delay = FIRST_READINESS_RETRY.min(interval);
    loop {
        before_probe()?;
        match deadline.timeout(limit, probe()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => {
                last_error = Some(error);
                clock::poll(delay).await;
                delay = (delay * 2).min(interval);
            }
            Err(elapsed) if probe_limit.is_none() => {
                return Err(timed_out(Some(elapsed.to_string())));
            }
            Err(elapsed) if last_error.is_none() || !deadline.is_expired() => {
                last_error = Some(elapsed.to_string())
            }
            Err(_) => {}
        }
        if deadline.is_expired() {
            return Err(timed_out(last_error));
        }
    }
}

impl ReadinessCheck {
    pub(crate) fn admin(
        name: impl Into<String>,
        check: impl Fn() -> BoxFuture<'static, Result<()>> + Send + Sync + 'static,
    ) -> Self {
        Self::Admin(AdminProbe {
            name: name.into(),
            check: Box::new(check),
        })
    }

    pub async fn wait(&self, budget: &Limit) -> Result<()> {
        self.wait_while(budget, || Ok(()), Self::name, || self.probe_once())
            .await
    }

    pub(crate) async fn wait_while<T, F: Future<Output = Result<T>>>(
        &self,
        budget: &Limit,
        before_probe: impl FnMut() -> Result<()>,
        describe: impl FnOnce(&Self) -> String,
        probe: impl Fn() -> F,
    ) -> Result<T> {
        let (probe_limit, interval) = match self {
            Self::Admin(_) => (None, ADMIN_POLL_INTERVAL),
            _ => (Some(&READINESS_PROBE_TIMEOUT), READINESS_POLL_INTERVAL),
        };
        poll_readiness(
            budget,
            probe_limit,
            interval,
            before_probe,
            || async { probe().await.map_err(|error| error.to_string()) },
            |last_error| DaemonError::ReadinessTimedOut {
                check: describe(self),
                timeout_ms: budget.duration().as_millis(),
                last_error,
            },
        )
        .await
    }

    fn name(&self) -> String {
        match self {
            Self::Admin(probe) => format!("async:{}", probe.name),
            Self::Tcp { host, port } => format!("tcp:{host}:{port}"),
            Self::GatewayIdentity {
                http_host,
                http_port,
                https_host,
                https_port,
                server_name,
                path,
                ..
            } => {
                format!(
                    "gateway-identity:https:{server_name}:{https_host}:{https_port}{path};http:{http_host}:{http_port}{path}"
                )
            }
            Self::WorkerIdentity {
                host,
                port,
                server_name,
                path,
                ..
            } => format!("worker-identity:http:{server_name}:{host}:{port}{path}"),
            Self::RedisPing { host, port } => format!("redis-ping:{host}:{port}"),
            Self::Http { host, port, path } => format!("http:{host}:{port}{path}"),
        }
    }

    pub(crate) async fn is_ready(&self, limit: &Limit) -> bool {
        matches!(clock::timeout(limit, self.probe_once()).await, Ok(Ok(())))
    }

    pub(crate) async fn probe_once(&self) -> Result<()> {
        match self {
            Self::Admin(probe) => (probe.check)().await,
            Self::Tcp { host, port } => check_tcp_once(host, *port).await,
            Self::GatewayIdentity {
                http_host,
                http_port,
                https_host,
                https_port,
                server_name,
                path,
                expected_body,
                ca_certificate_path,
            } => {
                let http_stream = TcpStream::connect((http_host.as_str(), *http_port)).await?;
                check_identity_response(http_stream, server_name, path, expected_body).await?;
                let tcp_stream = TcpStream::connect((https_host.as_str(), *https_port)).await?;
                let connector = TlsConnector::from(tls_client_config(ca_certificate_path)?);
                let server_name_text = server_name.to_owned();
                let tls_server_name =
                    ServerName::try_from(server_name_text.clone()).map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("invalid TLS server name `{server_name_text}`: {error}"),
                        )
                    })?;
                let tls_stream = connector.connect(tls_server_name, tcp_stream).await?;

                check_identity_response(tls_stream, server_name, path, expected_body).await
            }
            Self::WorkerIdentity {
                host,
                port,
                server_name,
                path,
                expected_body,
            } => {
                let stream = TcpStream::connect((host.as_str(), *port)).await?;
                check_identity_response(stream, server_name, path, expected_body).await
            }
            Self::RedisPing { host, port } => {
                let url = format!("redis://{host}:{port}/");
                let client = redis::Client::open(url)?;
                let mut connection = client.get_multiplexed_async_connection().await?;
                let pong: String = redis::cmd("PING").query_async(&mut connection).await?;
                if pong == "PONG" {
                    return Ok(());
                }

                Err(DaemonError::DaemonRejected {
                    message: format!("Redis PING returned {pong}"),
                })
            }
            Self::Http { host, port, path } => {
                let mut stream = TcpStream::connect((host.as_str(), *port)).await?;
                let request =
                    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
                stream.write_all(request.as_bytes()).await?;

                let mut response = [0_u8; 12];
                let bytes = stream.read(&mut response).await?;
                if http_status_is_success(&response, bytes) {
                    return Ok(());
                }

                Err(io::Error::other("HTTP readiness returned non-success status").into())
            }
        }
    }
}

async fn check_identity_response<Stream>(
    mut stream: Stream,
    server_name: &str,
    path: &str,
    expected_body: &str,
) -> Result<()>
where
    Stream: AsyncRead + AsyncWrite + Unpin,
{
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {server_name}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;

    let mut response = Vec::new();
    stream.take(4096).read_to_end(&mut response).await?;
    if http_response_has_success_body(&response, expected_body.as_bytes()) {
        return Ok(());
    }

    Err(io::Error::other("identity readiness returned an unexpected response").into())
}

fn http_response_has_success_body(response: &[u8], expected_body: &[u8]) -> bool {
    let Some(headers_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let body = &response[headers_end + 4..];

    http_status_is_success(response, response.len()) && body == expected_body
}

async fn check_tcp_once(host: &str, port: u16) -> Result<()> {
    let _stream = TcpStream::connect((host, port)).await?;

    Ok(())
}

fn http_status_is_success(response: &[u8], bytes: usize) -> bool {
    bytes >= 10 && (response.starts_with(b"HTTP/1.1 2") || response.starts_with(b"HTTP/1.0 2"))
}

fn tls_client_config(ca_certificate_path: &Utf8Path) -> Result<Arc<rustls::ClientConfig>> {
    let certificate_pem = fs::read_to_string(ca_certificate_path)?;
    let mut reader = certificate_pem.as_bytes();
    let certificates = rustls_pemfile::certs(&mut reader).collect::<io::Result<Vec<_>>>()?;
    let mut root_store = rustls::RootCertStore::empty();
    let (added, _ignored) = root_store.add_parsable_certificates(certificates);
    if added == 0 {
        return Err(io::Error::other(format!(
            "no CA certificates could be loaded from {ca_certificate_path}"
        ))
        .into());
    }

    Ok(Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|error| io::Error::other(format!("TLS protocol configuration failed: {error}")))?
        .with_root_certificates(root_store)
        .with_no_client_auth(),
    ))
}

fn process_group_pid(pid: u32) -> Result<Pid> {
    let raw_pid =
        i32::try_from(pid).map_err(|source| io::Error::new(io::ErrorKind::InvalidInput, source))?;

    Pid::from_raw(raw_pid).ok_or_else(|| {
        DaemonError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process id must be positive",
        ))
    })
}

fn signal_process_group(pid: u32, signal: Signal) -> Result<()> {
    let process_group = process_group_pid(pid)?;
    match kill_process_group(process_group, signal) {
        // macOS answers EPERM, not ESRCH, when no member can take a signal: each is an
        // unreaped zombie or already exiting, as a killed runtime's children briefly are.
        // Every caller then waits for the group to end, which decides the stop.
        Ok(()) | Err(rustix::io::Errno::SRCH | rustix::io::Errno::PERM) => Ok(()),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

/// Signals `pid`'s process group, waits for graceful shutdown, then escalates if needed.
/// Escalates only while `leader_still_owned` proves the group still belongs to the runtime.
pub(crate) async fn stop_process_group(
    pid: u32,
    signal: StopSignal,
    grace: &Deadline,
    postgres: bool,
    leader_exit: Option<&Notify>,
    leader_still_owned: impl Fn() -> Result<bool>,
) -> Result<()> {
    let signal = match signal {
        StopSignal::Terminate => Signal::TERM,
        StopSignal::Interrupt => Signal::INT,
    };
    signal_process_group(pid, signal)?;

    if wait_for_process_group_exit(pid, grace, leader_exit).await? {
        return Ok(());
    }

    let prove_ownership = || {
        if leader_still_owned()? {
            Ok(())
        } else {
            Err(DaemonError::RuntimeCleanupUnproven {
                pid,
                reason: "runtime leader changed before escalation; group ownership is unproven"
                    .to_owned(),
            })
        }
    };
    if postgres && platform::inspect_process_start_identity(pid)?.is_some() {
        prove_ownership()?;
        // Only the postmaster can stop backends that left its process group.
        match kill_process(process_group_pid(pid)?, Signal::QUIT) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
        let immediate = Deadline::after(&POSTGRES_IMMEDIATE_SHUTDOWN_GRACE);
        if wait_for_process_group_exit(pid, &immediate, leader_exit).await? {
            return Ok(());
        }
    }
    prove_ownership()?;
    signal_process_group(pid, Signal::KILL)?;
    let kill = Deadline::after(&PROCESS_GROUP_KILL_TIMEOUT);
    if wait_for_process_group_exit(pid, &kill, leader_exit).await? {
        return Ok(());
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("process {pid} did not exit after signal"),
    )
    .into())
}

pub(crate) async fn wait_for_process_group_exit(
    pid: u32,
    deadline: &Deadline,
    leader_exit: Option<&Notify>,
) -> Result<bool> {
    while !deadline.is_expired() {
        if process_group_has_exited(pid)? {
            return Ok(true);
        }

        // An exit wakes the check, but descendants can still be running.
        tokio::select! {
            Some(()) = OptionFuture::from(leader_exit.map(Notify::notified)) => {}
            () = clock::poll(READINESS_POLL_INTERVAL) => {}
        }
    }

    process_group_has_exited(pid)
}

/// The monitor subject of the runtime recorded at `metadata_path`: the record's path under
/// `run/` without its extension, such as `gateway`, `workers/php-8.4` or `resources/redis/7`.
pub(crate) fn monitor_subject(paths: &PvPaths, metadata_path: &Utf8Path) -> Result<String> {
    metadata_path
        .strip_prefix(paths.run())
        .ok()
        .map(|relative| relative.with_extension(""))
        .filter(|subject| !subject.as_str().is_empty())
        .map(Into::into)
        .ok_or_else(|| DaemonError::InvalidRuntimeRecord {
            path: metadata_path.to_owned(),
        })
}

/// The resource a monitor subject runs: the Gateway's Caddy, a worker's FrankenPHP, or the
/// Managed Resource named in `resources/<name>/<track>`.
pub(crate) fn subject_resource_name(subject: &str) -> &str {
    if subject == "gateway" {
        "caddy"
    } else if subject.starts_with("workers/") {
        "frankenphp"
    } else {
        subject
            .strip_prefix("resources/")
            .and_then(|resource| resource.split('/').next())
            .unwrap_or(subject)
    }
}

/// Recovery, replacement and shutdown all use the monitored subject's stop policy.
fn stop_policy(subject: &str) -> MonitorStop {
    let (signal, grace_ms) = match subject_resource_name(subject) {
        "postgres" => (StopSignal::Interrupt, 60_000),
        "caddy" | "frankenphp" => (StopSignal::Terminate, 1_000),
        _ => (StopSignal::Terminate, 10_000),
    };
    MonitorStop { signal, grace_ms }
}

/// Stops the runtime of `subject`'s monitor `instance`, logs how it exited, and releases the
/// monitor. A monitor whose record names another instance, or none, is not this runtime's and is
/// left alone; a monitor that died is recovered from its record.
async fn stop_monitored_runtime(
    paths: &PvPaths,
    subject: &str,
    instance: &str,
    grace_period: Option<Duration>,
    log_exit: fn(&PvPaths, &str, &str),
) -> Result<()> {
    match stop_monitor_instance(paths, subject, instance, grace_period).await? {
        MonitorStopped::Stopped(state) => {
            stop_postgres_leftovers(paths, subject).await?;
            log_exit(paths, subject, &exit_description(state.exit));
            monitor::release_monitor(paths, subject).await
        }
        MonitorStopped::Unavailable => {
            monitor::recover_monitor(paths, subject).await?;
            stop_postgres_leftovers(paths, subject).await
        }
        MonitorStopped::Gone => Ok(()),
    }
}

/// Stops the processes that a Postgres which has ended left running. Each is in a session of its
/// own, so stopping the process group misses them, and one that is busy with a query still writes
/// to the data. All of them hold the track's process lock until they exit.
///
/// SIGKILL loses nothing Postgres had committed: the next start replays its WAL, as after any
/// crash.
async fn stop_postgres_leftovers(paths: &PvPaths, subject: &str) -> Result<()> {
    if subject_resource_name(subject) != "postgres" {
        return Ok(());
    }
    let lock = paths.postgres_process_lock(subject);
    if wait_for_lock_release(&lock, &POSTGRES_LEFTOVER_GRACE).await? {
        return Ok(());
    }
    let pids = platform::processes_with_open_file(&lock)?;
    for &pid in &pids {
        match kill_process(process_group_pid(pid)?, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
    }
    if wait_for_lock_release(&lock, &POSTGRES_LEFTOVER_KILL_TIMEOUT).await? {
        return Ok(());
    }

    Err(DaemonError::PostgresLeftovers { pids })
}

async fn wait_for_lock_release(lock: &Utf8Path, limit: &Limit) -> Result<bool> {
    let deadline = Deadline::after(limit);
    while state::lock_is_held(lock)? {
        if deadline.is_expired() {
            return Ok(false);
        }
        clock::poll(READINESS_POLL_INTERVAL).await;
    }

    Ok(true)
}

enum MonitorStopped {
    /// The runtime exited and its whole process group is proven gone; the monitor awaits release.
    Stopped(MonitorState),
    /// The monitor could not be reached; it may have died.
    Unavailable,
    /// The record no longer names this instance: it was released, or replaced.
    Gone,
}

/// Has `subject`'s monitor `instance` stop its runtime, allowing time for each shutdown stage.
/// Cleanup that the monitor cannot prove keeps the monitor and its records, and fails.
async fn stop_monitor_instance(
    paths: &PvPaths,
    subject: &str,
    instance: &str,
    grace_period: Option<Duration>,
) -> Result<MonitorStopped> {
    if monitor::recorded_monitor_instance(paths, subject)?.as_deref() != Some(instance) {
        return Ok(MonitorStopped::Gone);
    }
    let mut stop = stop_policy(subject);
    let escalation_grace = if subject_resource_name(subject) == "postgres" {
        // Postgres always gets the full fast shutdown grace, even on a surviving monitor.
        POSTGRES_IMMEDIATE_SHUTDOWN_GRACE.duration()
    } else {
        if let Some(grace) = grace_period {
            stop.grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        }
        Duration::ZERO
    };
    let monitor_stop = Limit::new(
        "monitor stop",
        stop.grace()
            .saturating_add(escalation_grace + MONITOR_STOP_MARGIN),
    );
    let state = match clock::timeout(&monitor_stop, monitor::stop_monitor(paths, subject, stop))
        .await
    {
        Ok(Ok(state)) => state,
        Ok(Err(DaemonError::MonitorUnavailable { .. })) => return Ok(MonitorStopped::Unavailable),
        Ok(Err(error)) => return Err(error),
        Err(_elapsed) => {
            return Err(DaemonError::MonitorUnavailable {
                subject: subject.to_owned(),
                reason: "the monitor did not finish verifying shutdown. PV kept its records. Retry this command to check again".to_owned(),
            });
        }
    };
    if state.cleanup != MonitorCleanup::Complete {
        let detail = if state.exit.is_some() {
            "The runtime exited, but PV could not confirm that its process group was empty."
        } else {
            "PV has not yet observed the runtime exit."
        };
        return Err(DaemonError::RuntimeCleanupUnproven {
            pid: state.runtime_pid,
            reason: format!(
                "{detail} PV kept the monitor and records. Retry this command to check again."
            ),
        });
    }

    Ok(MonitorStopped::Stopped(state))
}

pub(crate) fn exit_description(exit: Option<MonitorExit>) -> String {
    match exit {
        Some(MonitorExit::Code(code)) => format!("exit code {code}"),
        Some(MonitorExit::Signal(signal)) => format!("signal {signal}"),
        None => "unknown".to_owned(),
    }
}

fn write_runtime_metadata(spec: &ProcessSpec, pid: u32, monitor_instance: &str) -> Result<()> {
    let started_at = timestamp()?;
    let metadata = RuntimeMetadata {
        name: spec.name.clone(),
        pid,
        monitor_instance: Some(monitor_instance.to_owned()),
        command: spec.command.to_string(),
        arguments: spec.arguments.clone(),
        private_environment_fingerprint: private_environment_fingerprint(&spec.private_environment),
        config_path: spec.config_path.to_string(),
        config_fingerprint: spec.config_fingerprint.clone(),
        resource_name: spec.resource_name.clone(),
        track: spec.track.clone(),
        replacement_required: false,
        applied_config_fingerprint: None,
        desired_config_fingerprint: None,
        log_path: spec.log_path.to_string(),
        started_at,
    };
    let encoded = serde_json::to_string(&metadata)?;

    fs::write_sensitive_file(&spec.metadata_path, &encoded)?;

    Ok(())
}

fn read_runtime_metadata(path: &Utf8Path) -> Result<Option<RuntimeMetadata>> {
    let Some(content) = fs::read_optional_to_string(path)? else {
        return Ok(None);
    };

    Ok(Some(serde_json::from_str(&content)?))
}

fn runtime_metadata_for_adoption(path: &Utf8Path) -> Result<Option<RuntimeMetadata>> {
    match read_runtime_metadata(path) {
        Err(DaemonError::Json(_)) => Ok(None),
        result => result,
    }
}

pub(crate) enum PostgresLock {
    EarlierBoot(Utf8PathBuf),
    Live(Utf8PathBuf),
    Stale,
}

pub(crate) fn read_postgres_lock(data: &Utf8Path) -> Result<Option<PostgresLock>> {
    let path = data.join("postmaster.pid");
    let Some(content) = fs::read_optional_to_string(&path)? else {
        return Ok(None);
    };
    let mut lines = content.lines();
    let pid = lines
        .next()
        .and_then(|line| line.parse::<i32>().ok())
        .and_then(i32::checked_abs)
        .filter(|pid| *pid != 0)
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or_else(|| DaemonError::UnprovenPostgresLock { path: path.clone() })?;
    // PostgreSQL stores the postmaster's Unix start time on line three. A PID can
    // refer to an unrelated live process if the lock file survived a reboot.
    if let Some(started_at) = lines.nth(1).and_then(|line| line.parse::<u64>().ok())
        && started_at != 0
        && started_at
            < platform::current_boot_time_secs()?.saturating_sub(POSTGRES_BOOT_TIME_MARGIN_SECS)
    {
        return Ok(Some(PostgresLock::EarlierBoot(path)));
    }
    if platform::inspect_process_start_identity(pid)?.is_some() || !process_group_has_exited(pid)? {
        return Ok(Some(PostgresLock::Live(path)));
    }
    Ok(Some(PostgresLock::Stale))
}

fn process_group_has_exited(pid: u32) -> Result<bool> {
    Ok(!platform::process_group_has_live_members(pid)?)
}

pub(crate) fn reap_process_if_child(pid: u32) -> Result<()> {
    let process = process_group_pid(pid)?;
    match waitpid(Some(process), WaitOptions::NOHANG) {
        Ok(_) | Err(rustix::io::Errno::CHILD) => Ok(()),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

impl RuntimeMetadata {
    fn recorded_config_fingerprint(self) -> Option<RecordedConfigFingerprint> {
        match (self.replacement_required, self.applied_config_fingerprint) {
            (false, Some(fingerprint)) => Some(RecordedConfigFingerprint::Applied(fingerprint)),
            (true, None) => Some(RecordedConfigFingerprint::Pending),
            _ => None,
        }
    }

    fn matches(&self, spec: &ProcessSpec) -> bool {
        self.config_fingerprint == spec.config_fingerprint && self.matches_launch(spec)
    }

    fn matches_launch(&self, spec: &ProcessSpec) -> bool {
        self.name == spec.name
            && self.command == spec.command.as_str()
            && self.arguments == spec.arguments
            && self.config_path == spec.config_path.as_str()
            && self.resource_name == spec.resource_name
            && self.track == spec.track
            && self.log_path == spec.log_path.as_str()
            && self.private_environment_fingerprint.as_deref()
                == private_environment_fingerprint(&spec.private_environment).as_deref()
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// Validators and monitored runtimes start without the launching shell's PHP settings.
/// A worker's private environment can then select its own track and extensions.
pub(crate) fn clear_inherited_php_ini(command: &mut Command) {
    command.env_remove("PHPRC").env_remove("PHP_INI_SCAN_DIR");
}

fn private_environment_fingerprint(environment: &BTreeMap<String, String>) -> Option<String> {
    if environment.is_empty() {
        return None;
    }

    let mut hasher = Sha256::new();
    for (key, value) in environment {
        hasher.update((key.len() as u64).to_be_bytes());
        hasher.update(key.as_bytes());
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value.as_bytes());
    }

    Some(format!(
        "{PRIVATE_ENVIRONMENT_FINGERPRINT_PREFIX}{:x}",
        hasher.finalize()
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::Result;

    use super::{ConfigUpdate::Applied, RecordedConfigFingerprint};
    use crate::supervisor;
    use crate::test_host::{IDLE_SHELL_LOOP, RuntimeGuard, process_spec, wait_for_process_exit};

    #[tokio::test]
    async fn orphan_replacement_proves_its_applied_config_only_while_live() -> Result<()> {
        let (_tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
        let spec = process_spec(
            &paths,
            "orphaned",
            "/bin/sh",
            vec!["-c".to_owned(), IDLE_SHELL_LOOP.to_owned()],
        );
        let orphan = supervisor::start(&paths, &spec).await?;
        // Recreate the gap after monitor startup but before publishing runtime metadata.
        fs_err::remove_file(&spec.metadata_path)?;
        let process = supervisor::start(&paths, &spec).await?;
        wait_for_process_exit(orphan.pid()).await?;
        assert_ne!(process.pid(), orphan.pid());

        // The first handle must not stop its replacement.
        orphan.stop(Duration::from_secs(5)).await?;
        let owned = supervisor::verify_ownership(&paths, &spec)?;
        assert_eq!(owned.map(|owned| owned.pid()), Some(process.pid()));
        assert!(Applied("sha256:v1:applied").record(&paths, &spec)?);

        // The installed artifact changed: strict proof against the new spec fails, but the
        // live prior recording still proves the old applied fingerprint.
        let mut changed_spec = spec.clone();
        changed_spec.command = "/bin/changed-artifact".into();
        assert!(supervisor::verify_ownership(&paths, &changed_spec)?.is_none());
        assert_eq!(
            supervisor::recorded_config_fingerprint(&paths, &changed_spec)?,
            Some(RecordedConfigFingerprint::Applied(
                "sha256:v1:applied".to_owned()
            ))
        );

        // Once the recorded process is dead, prior proof is refused even though the
        // record is intact.
        process.stop(Duration::from_secs(5)).await?;
        assert!(spec.metadata_path.exists());
        assert!(supervisor::recorded_config_fingerprint(&paths, &changed_spec)?.is_none());

        runtimes.cleanup().await
    }
}
