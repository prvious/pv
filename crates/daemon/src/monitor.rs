//! Per-runtime monitors.
//!
//! A monitor is a small `pv monitor:run` process that owns one runtime for the runtime's whole
//! life, whether or not the daemon is running. On Unix the gate execs the runtime after the
//! monitor records it. Windows keeps its assigned process suspended until publication.
//! Controllers use the same private request protocol and reservation on both platforms.

pub(crate) mod rotation;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as native;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as native;

use std::collections::BTreeMap;
use std::time::Duration;
use std::{fmt, io};

use camino::{Utf8Path, Utf8PathBuf};
use futures_util::StreamExt as _;
use platform::clock::{self, Deadline, Limit};
use platform::{BootSessionId, ProcessStartIdentity};
use protocol::{DaemonTransport, ProtocolError, transport, write_line};
use serde::{Deserialize, Serialize};
use state::{MonitorReservation, PvPaths, StateError, fs};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use crate::supervisor::{MONITOR_CLEANUP_VERIFICATION, PrivateEnvironmentDebug};
use crate::{DaemonError, Result, StopSignal};

pub use native::{recover_monitor, run_monitor_blocking, start_monitor};
#[cfg(unix)]
pub use unix::run_monitor_gate;

/// A monitor's runtime that is still running; see [`live_runtime`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveRuntime {
    pub instance: String,
    pub runtime_pid: u32,
}

/// The hidden command that runs a monitor.
pub const MONITOR_RUN_COMMAND: &str = "monitor:run";
/// The hidden command a monitor starts its runtime through.
#[cfg(unix)]
pub const MONITOR_GATE_COMMAND: &str = "monitor:gate";

/// What a controller asks a new monitor to run.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct MonitorStart {
    /// Names the runtime, such as `gateway`; one monitor runs per subject.
    pub subject: String,
    pub command: Utf8PathBuf,
    pub arguments: Vec<String>,
    /// Reaches the runtime only through its environment; never recorded.
    pub private_environment: BTreeMap<String, String>,
    /// Where the runtime's stdout and stderr go.
    pub log_path: Utf8PathBuf,
    /// How the monitor stops what is left of the runtime's process group when no controller asks:
    /// after the runtime exits on its own, and once the lifeline closes.
    pub fallback_stop: MonitorStop,
    /// An inherited pipe read end. Once every write end closes, the monitor stops the runtime
    /// and exits. Tests pass their lifeline; production passes `None`.
    pub lifeline_fd: Option<i32>,
}

impl fmt::Debug for MonitorStart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MonitorStart")
            .field("subject", &self.subject)
            .field("command", &self.command)
            .field("arguments", &self.arguments)
            .field(
                "private_environment",
                &PrivateEnvironmentDebug(&self.private_environment),
            )
            .field("log_path", &self.log_path)
            .field("fallback_stop", &self.fallback_stop)
            .field("lifeline_fd", &self.lifeline_fd)
            .finish()
    }
}

/// The graceful signal and wait. The monitor decides how to escalate for its runtime.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MonitorStop {
    pub signal: StopSignal,
    pub grace_ms: u64,
}

impl MonitorStop {
    pub(crate) fn grace(self) -> Duration {
        Duration::from_millis(self.grace_ms)
    }

    pub(crate) fn deadline(self) -> Deadline {
        Deadline::after(&Limit::new("stop grace", self.grace()))
    }
}

/// What a monitor knows about its runtime.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MonitorState {
    pub subject: String,
    pub monitor_pid: u32,
    pub runtime_pid: u32,
    /// The first stop a controller requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<MonitorStop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<MonitorExit>,
    pub cleanup: MonitorCleanup,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_rotation_error: Option<String>,
}

/// How the runtime exited.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorExit {
    Code(i32),
    Signal(i32),
    #[cfg(windows)]
    Forced,
}

/// Whether the runtime's whole process group is proven gone.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorCleanup {
    /// The runtime is running, or its group is being stopped.
    Pending,
    /// No live member remains and the runtime leader is reaped.
    Complete,
    /// The group could not be proven empty; the monitor keeps its records.
    Unproven,
}

/// Why a monitor refused a request.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorErrorKind {
    UnsupportedVersion,
    InstanceMismatch,
    NotReleasable,
    InvalidRequest,
    StartupFailed,
}

impl fmt::Display for MonitorErrorKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::UnsupportedVersion => "unsupported_version",
            Self::InstanceMismatch => "instance_mismatch",
            Self::NotReleasable => "not_releasable",
            Self::InvalidRequest => "invalid_request",
            Self::StartupFailed => "startup_failed",
        })
    }
}

/// Test-only behavior for the `pv-monitor` example. Production `pv` uses the defaults.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct MonitorHooks {
    /// Where a paused point writes `<point>.reached`, holding its pid, then waits for
    /// `<point>.continue`.
    pub pause_dir: Option<Utf8PathBuf>,
    pub pauses: Vec<MonitorPause>,
    /// The final process-group check reports an unknown outcome until this file exists.
    pub unknown_group_check_until: Option<Utf8PathBuf>,
    pub rotation_bytes: Option<u64>,
    pub rotation_interval_ms: Option<u64>,
    /// The test process's lifeline, for monitors whose controller passes none, such as those a
    /// daemon running inside a test starts.
    pub lifeline_fd: Option<i32>,
}

/// A point where the monitor or its gate can be held for a test.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorPause {
    /// Before the monitor writes its recovery record.
    BeforePublication,
    /// After the record, before the gate may exec the runtime.
    BeforePermission,
    /// After gate permission, before the monitor confirms the runtime's exec.
    AfterPermission,
    /// In the gate, after permission and before exec.
    GateAfterPermission,
    /// During a log rotation, before the copy.
    RotationCopy,
}

impl MonitorPause {
    const fn name(self) -> &'static str {
        match self {
            Self::BeforePublication => "before_publication",
            Self::BeforePermission => "before_permission",
            Self::AfterPermission => "after_permission",
            Self::GateAfterPermission => "gate_after_permission",
            Self::RotationCopy => "rotation_copy",
        }
    }
}

const PROTOCOL_VERSION: u32 = 1;
const RECORD_FILE: &str = "monitor.json";
const SOCKET_FILE: &str = "sock";
const STARTUP_REQUEST_TIMEOUT: Limit =
    Limit::new("monitor startup request", Duration::from_secs(10));
const STARTUP_REPLY_TIMEOUT: Limit = Limit::new("monitor startup reply", Duration::from_secs(30));
const REQUEST_TIMEOUT: Limit = Limit::new("monitor request", Duration::from_secs(5));
const RELEASE_TIMEOUT: Limit = Limit::new("monitor release", Duration::from_secs(5));
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);
const FIRST_STOP_POLL: Duration = Duration::from_millis(1);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const ROTATION_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Deserialize, Serialize)]
struct Message<T> {
    version: u32,
    instance: String,
    #[serde(flatten)]
    body: T,
}

impl<T> Message<T> {
    fn new(instance: String, body: T) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            instance,
            body,
        }
    }
}

// Check version and instance before decoding an operation we might not support.
#[derive(Deserialize)]
struct RequestHeader {
    version: u32,
    instance: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Operation {
    State,
    Stop(MonitorStop),
    Release,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum ReplyResult {
    State(MonitorState),
    Accepted,
    Error {
        kind: MonitorErrorKind,
        message: String,
    },
}

/// What a monitor records in `monitor.json` before its runtime may start: enough for a later
/// controller to authenticate the monitor, and to stop the runtime if the monitor dies. It holds
/// no secrets.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct MonitorRecord {
    version: u32,
    subject: String,
    instance: String,
    boot_session_id: BootSessionId,
    monitor: RecordedProcess,
    runtime: RecordedProcess,
    command: Utf8PathBuf,
    arguments: Vec<String>,
    log_path: Utf8PathBuf,
    fallback_stop: MonitorStop,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct RecordedProcess {
    pid: u32,
    start_identity: ProcessStartIdentity,
}

/// macOS keeps a Unix socket path in 104 bytes, including its terminating NUL.
#[cfg(unix)]
const SOCKET_PATH_LIMIT: usize = 103;
/// 150 s of [`POLL_INTERVAL`]s.
const PAUSE_POLLS: u32 = 15_000;

/// Asks the monitor of `subject` for its state.
pub async fn monitor_state(paths: &PvPaths, subject: &str) -> Result<MonitorState> {
    match request(paths, subject, Operation::State).await? {
        ReplyResult::State(state) => Ok(state),
        ReplyResult::Accepted | ReplyResult::Error { .. } => Err(unavailable(
            subject,
            "the monitor replied without its state",
        )),
    }
}

/// Asks the monitor of `subject` to stop its runtime, then waits until cleanup is decided.
///
/// The monitor bounds each shutdown stage, and each state request times out on its own.
pub async fn stop_monitor(
    paths: &PvPaths,
    subject: &str,
    stop: MonitorStop,
) -> Result<MonitorState> {
    request(paths, subject, Operation::Stop(stop)).await?;

    // Local runtimes often exit within a few milliseconds of the stop request.
    let mut delay = FIRST_STOP_POLL;
    let mut verification = None;
    loop {
        let state = monitor_state(paths, subject).await?;
        match state.cleanup {
            MonitorCleanup::Complete => return Ok(state),
            MonitorCleanup::Unproven => {
                let deadline = verification
                    .get_or_insert_with(|| Deadline::after(&MONITOR_CLEANUP_VERIFICATION));
                if deadline.is_expired() {
                    return Ok(state);
                }
            }
            MonitorCleanup::Pending => {}
        }
        clock::poll(delay).await;
        delay = (delay * 2).min(POLL_INTERVAL);
    }
}

/// Releases the monitor of `subject` once its runtime has exited and its cleanup is complete.
/// The monitor removes its own records before it exits; its reservation proves it has exited.
pub async fn release_monitor(paths: &PvPaths, subject: &str) -> Result<()> {
    request(paths, subject, Operation::Release).await?;
    wait_for_reservation(paths, subject).await?.finish_check()?;

    Ok(())
}

/// The runtime of `subject`'s monitor, while both the monitor and its runtime still run as
/// recorded, from this boot.
///
/// It needs no request to the monitor: an identity lookup never finds a process that has exited,
/// and the monitor reaps its runtime only after recording the exit. So `Some` means the monitor
/// is alive and its runtime has not exited.
pub fn live_runtime(paths: &PvPaths, subject: &str) -> Result<Option<LiveRuntime>> {
    let Some(record) = read_record(paths, subject)? else {
        return Ok(None);
    };
    let live = record.boot_session_id == platform::current_boot_session_id()?
        && process_matches(record.monitor)?
        && process_matches(record.runtime)?;

    Ok(live.then_some(LiveRuntime {
        instance: record.instance,
        runtime_pid: record.runtime.pid,
    }))
}

/// The instance that `subject`'s published monitor record names, whether or not it still runs.
pub fn recorded_monitor_instance(paths: &PvPaths, subject: &str) -> Result<Option<String>> {
    Ok(read_record(paths, subject)?.map(|record| record.instance))
}

/// Whether `subject`'s published monitor record was written during an earlier boot, so nothing it
/// names can still run.
pub fn monitor_from_earlier_boot(paths: &PvPaths, subject: &str) -> Result<bool> {
    let current_boot = platform::current_boot_session_id()?;

    Ok(read_record(paths, subject)?.is_some_and(|record| record.boot_session_id != current_boot))
}

/// The subjects of every monitor that has published its record.
pub fn recorded_monitor_subjects(paths: &PvPaths) -> Result<Vec<String>> {
    let directories = match fs::read_dir_paths(&paths.monitors()) {
        Ok(directories) => directories,
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.into()),
    };
    let mut subjects = Vec::new();
    // Reservation locks sit beside the directories; a directory without a record belongs to a
    // monitor that has not published yet.
    for directory in directories {
        if fs::path_is_directory(&directory)?
            && let Some(record) = read_record_at(directory.join(RECORD_FILE))?
        {
            subjects.push(record.subject);
        }
    }
    subjects.sort();

    Ok(subjects)
}

fn process_matches(process: RecordedProcess) -> Result<bool> {
    Ok(platform::inspect_process_start_identity(process.pid)? == Some(process.start_identity))
}

async fn send_startup<S: AsyncRead + AsyncWrite + Unpin>(
    mut startup: DaemonTransport<S>,
    request: &Message<MonitorStart>,
) -> Result<MonitorState> {
    let subject = &request.body.subject;
    write_line(&mut startup, request).await?;
    let reply = clock::timeout(&STARTUP_REPLY_TIMEOUT, read_reply(&mut startup))
        .await
        .map_err(|_elapsed| DaemonError::ProtocolTimedOut {
            phase: "monitor startup",
        })??
        .ok_or_else(|| startup_failed(subject, "the monitor exited before it started"))?;
    if reply.version != PROTOCOL_VERSION || reply.instance != request.instance {
        return Err(startup_failed(
            subject,
            "the monitor replied for another instance",
        ));
    }

    match reply.body {
        ReplyResult::State(state) => Ok(state),
        ReplyResult::Error { message, .. } => Err(startup_failed(subject, message)),
        ReplyResult::Accepted => Err(startup_failed(
            subject,
            "the monitor replied without its state",
        )),
    }
}

/// Sends `operation` to the monitor of `subject` after proving the socket is served by the
/// recorded monitor process from this boot.
async fn request(paths: &PvPaths, subject: &str, operation: Operation) -> Result<ReplyResult> {
    let record = read_record(paths, subject)?
        .ok_or_else(|| unavailable(subject, "no monitor is recorded"))?;
    let socket = monitor_socket(paths, subject)?;
    #[cfg(unix)]
    let connect = tokio::net::UnixStream::connect(&socket);
    #[cfg(windows)]
    let connect = platform::windows::pipe::connect(&socket);
    let stream = clock::timeout(&REQUEST_TIMEOUT, connect)
        .await
        .map_err(|_elapsed| unavailable(subject, "connecting timed out"))?
        .map_err(|error| unavailable(subject, &format!("cannot connect: {error}")))?;
    if !native::peer_is_monitor(&stream, &record)? {
        return Err(unavailable(
            subject,
            "the socket is not served by the recorded monitor",
        ));
    }
    let mut connection = transport(stream);
    let request = Message::new(record.instance, operation);
    write_line(&mut connection, &request).await?;
    let reply = clock::timeout(&REQUEST_TIMEOUT, read_reply(&mut connection))
        .await
        .map_err(|_elapsed| unavailable(subject, "the monitor did not reply"))??
        .ok_or_else(|| unavailable(subject, "the monitor closed the connection"))?;
    if reply.version != PROTOCOL_VERSION || reply.instance != request.instance {
        return Err(unavailable(
            subject,
            "the reply came from another protocol version or instance",
        ));
    }
    if let ReplyResult::Error { kind, message } = reply.body {
        return Err(DaemonError::MonitorRejected {
            subject: subject.to_owned(),
            kind,
            message,
        });
    }

    Ok(reply.body)
}

async fn read_reply<S: AsyncRead + Unpin>(
    connection: &mut DaemonTransport<S>,
) -> Result<Option<Message<ReplyResult>>> {
    let Some(line) = connection.next().await else {
        return Ok(None);
    };

    Ok(Some(serde_json::from_str(
        &line.map_err(ProtocolError::from)?,
    )?))
}

async fn wait_for_reservation(paths: &PvPaths, subject: &str) -> Result<MonitorReservation> {
    let deadline = Deadline::after(&RELEASE_TIMEOUT);

    loop {
        match MonitorReservation::acquire(paths, subject) {
            Ok(reservation) => return Ok(reservation),
            Err(StateError::CoordinationLockHeld { .. }) if !deadline.is_expired() => {
                clock::poll(POLL_INTERVAL).await;
            }
            Err(error) => return Err(reservation_error(subject, error)),
        }
    }
}

enum Command {
    State(oneshot::Sender<MonitorState>),
    Stop(MonitorStop),
    Release(oneshot::Sender<std::result::Result<(), String>>),
    Exit,
}

async fn answer(
    stream: crate::ipc::LocalPeer,
    instance: String,
    commands: mpsc::Sender<Command>,
) -> Result<()> {
    #[cfg(unix)]
    if stream.peer_cred()?.uid() != rustix::process::getuid().as_raw() {
        return Ok(());
    }
    let mut connection = transport(stream);
    let Some(line) = clock::timeout(&REQUEST_TIMEOUT, connection.next())
        .await
        .map_err(|_elapsed| DaemonError::ProtocolTimedOut {
            phase: "monitor request",
        })?
    else {
        return Ok(());
    };
    let line = line.map_err(ProtocolError::from)?;
    let mut released = false;
    let result = match parse_request(&line, &instance) {
        Err((kind, message)) => ReplyResult::Error { kind, message },
        Ok(Operation::State) => {
            let (reply, state) = oneshot::channel();
            send(&commands, Command::State(reply)).await?;
            ReplyResult::State(state.await.map_err(|_closed| monitor_closing())?)
        }
        Ok(Operation::Stop(stop)) => {
            send(&commands, Command::Stop(stop)).await?;
            ReplyResult::Accepted
        }
        Ok(Operation::Release) => {
            let (reply, releasable) = oneshot::channel();
            send(&commands, Command::Release(reply)).await?;
            match releasable.await.map_err(|_closed| monitor_closing())? {
                Ok(()) => {
                    released = true;
                    ReplyResult::Accepted
                }
                Err(message) => ReplyResult::Error {
                    kind: MonitorErrorKind::NotReleasable,
                    message,
                },
            }
        }
    };
    let written = write_line(&mut connection, &Message::new(instance, result)).await;
    if released {
        send(&commands, Command::Exit).await?;
    }
    written?;

    Ok(())
}

fn parse_request(
    line: &str,
    instance: &str,
) -> std::result::Result<Operation, (MonitorErrorKind, String)> {
    let invalid = |error: serde_json::Error| (MonitorErrorKind::InvalidRequest, error.to_string());
    let header: RequestHeader = serde_json::from_str(line).map_err(invalid)?;
    if header.version != PROTOCOL_VERSION {
        return Err((
            MonitorErrorKind::UnsupportedVersion,
            format!(
                "this monitor speaks protocol version {PROTOCOL_VERSION}, not {}",
                header.version
            ),
        ));
    }
    if header.instance != instance {
        return Err((
            MonitorErrorKind::InstanceMismatch,
            "the request names another monitor instance".to_owned(),
        ));
    }
    let request: Message<Operation> = serde_json::from_str(line).map_err(invalid)?;
    Ok(request.body)
}

async fn send(commands: &mpsc::Sender<Command>, command: Command) -> Result<()> {
    commands
        .send(command)
        .await
        .map_err(|_closed| monitor_closing())
}

fn monitor_closing() -> DaemonError {
    io::Error::other("the monitor is shutting down").into()
}

fn recorded_process(pid: u32) -> Result<RecordedProcess> {
    let start_identity = platform::inspect_process_start_identity(pid)?.ok_or_else(|| {
        DaemonError::MissingProcessIdentity {
            name: "monitor".to_owned(),
            pid,
        }
    })?;

    Ok(RecordedProcess {
        pid,
        start_identity,
    })
}

fn monitor_socket(paths: &PvPaths, subject: &str) -> Result<Utf8PathBuf> {
    let path = paths.monitor_dir(subject).join(SOCKET_FILE);
    #[cfg(unix)]
    if path.as_str().len() > SOCKET_PATH_LIMIT {
        return Err(DaemonError::MonitorSocketPathTooLong {
            path,
            limit: SOCKET_PATH_LIMIT,
        });
    }

    Ok(path)
}

fn record_path(paths: &PvPaths, subject: &str) -> Utf8PathBuf {
    paths.monitor_dir(subject).join(RECORD_FILE)
}

fn read_record(paths: &PvPaths, subject: &str) -> Result<Option<MonitorRecord>> {
    read_record_at(record_path(paths, subject))
}

/// The monitor record at `path`, refusing one written under another protocol version: its
/// identities and stop policy may not mean what this version reads them as.
fn read_record_at(path: Utf8PathBuf) -> Result<Option<MonitorRecord>> {
    let Some(content) = pv_fs::optional(fs::read_bytes(&path))? else {
        return Ok(None);
    };
    let corrupt = |source| DaemonError::CorruptMonitorRecord {
        path: path.clone(),
        source,
    };
    let record: serde_json::Value = serde_json::from_slice(&content).map_err(corrupt)?;
    if let Some(version) = record["version"].as_u64()
        && version != u64::from(PROTOCOL_VERSION)
    {
        return Err(DaemonError::IncompatibleMonitorRecord { path, version });
    }

    Ok(Some(serde_json::from_value(record).map_err(corrupt)?))
}

fn remove_monitor_dir(paths: &PvPaths, subject: &str) -> Result<()> {
    fs::remove_dir_all_if_exists(&paths.monitor_dir(subject))?;
    Ok(())
}

fn reservation_error(subject: &str, error: StateError) -> DaemonError {
    match error {
        StateError::CoordinationLockHeld { .. } => {
            unavailable(subject, "a monitor or controller holds its reservation")
        }
        error => error.into(),
    }
}

fn startup_failed(subject: &str, message: impl Into<String>) -> DaemonError {
    DaemonError::MonitorStartupFailed {
        subject: subject.to_owned(),
        message: message.into(),
    }
}

fn unavailable(subject: &str, reason: &str) -> DaemonError {
    DaemonError::MonitorUnavailable {
        subject: subject.to_owned(),
        reason: reason.to_owned(),
    }
}

async fn pause(hooks: &MonitorHooks, point: MonitorPause) {
    if let Some((reached, resume)) = pause_files(hooks, point) {
        announce(&reached);
        for _poll in 0..PAUSE_POLLS {
            if resume.exists() {
                return;
            }
            clock::poll(POLL_INTERVAL).await;
        }
    }
}

/// Holds like [`pause`], blocking the thread.
fn pause_blocking(hooks: &MonitorHooks, point: MonitorPause) {
    if let Some((reached, resume)) = pause_files(hooks, point) {
        announce(&reached);
        for _poll in 0..PAUSE_POLLS {
            if resume.exists() {
                return;
            }
            clock::poll_blocking(POLL_INTERVAL);
        }
    }
}

fn pause_files(hooks: &MonitorHooks, point: MonitorPause) -> Option<(Utf8PathBuf, Utf8PathBuf)> {
    let dir = hooks.pause_dir.as_ref()?;
    if !hooks.pauses.contains(&point) {
        return None;
    }
    let name = point.name();

    Some((
        dir.join(format!("{name}.reached")),
        dir.join(format!("{name}.continue")),
    ))
}

fn announce(reached: &Utf8Path) {
    let _write_result = fs::write_sensitive_file(reached, &format!("{}\n", std::process::id()));
}
