use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use command_fds::{CommandFdExt as _, FdMapping};
use futures_util::StreamExt as _;
use futures_util::future::OptionFuture;
use platform::clock::{self, Deadline, Limit};
use platform::{
    BootSessionId, GatewayListeners, ProcessEvents, ProcessExitWatch, ProcessStartIdentity,
};
use protocol::{DaemonTransport, ProtocolError, transport, write_line};
use rustix::process::Signal;
use serde::{Deserialize, Serialize};
use state::{MonitorReservation, PvPaths, StateError, fs};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use super::{
    LiveRuntime, MONITOR_GATE_COMMAND, MONITOR_RUN_COMMAND, MonitorCleanup, MonitorErrorKind,
    MonitorExit, MonitorHooks, MonitorPause, MonitorStart, MonitorState, MonitorStop, rotation,
};
use crate::supervisor::{
    MONITOR_CLEANUP_VERIFICATION, clear_inherited_php_ini, reap_process_if_child,
    stop_process_group, subject_resource_name, wait_for_process_group_exit,
};
use crate::{DaemonError, Result, StopSignal, caddy_admin, client, startup_error_after_cleanup};

const PROTOCOL_VERSION: u32 = 1;
/// macOS keeps a Unix socket path in 104 bytes, including its terminating NUL.
const SOCKET_PATH_LIMIT: usize = 103;
const RECORD_FILE: &str = "monitor.json";
const SOCKET_FILE: &str = "sock";
const STARTUP_REQUEST_TIMEOUT: Limit =
    Limit::new("monitor startup request", Duration::from_secs(10));
const STARTUP_REPLY_TIMEOUT: Limit = Limit::new("monitor startup reply", Duration::from_secs(30));
const EXEC_TIMEOUT: Limit = Limit::new("monitor exec", Duration::from_secs(10));
const REQUEST_TIMEOUT: Limit = Limit::new("monitor request", Duration::from_secs(5));
const RELEASE_TIMEOUT: Limit = Limit::new("monitor release", Duration::from_secs(5));
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);
#[cfg(target_os = "macos")]
const GATE_FAILURE_TIMEOUT: Limit = Limit::new("monitor gate failure", Duration::from_millis(100));
const EXITING_LEADER_TIMEOUT: Limit = Limit::new("monitor exiting leader", Duration::from_secs(1));
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const FIRST_STOP_POLL: Duration = Duration::from_millis(1);
/// 150 s of [`POLL_INTERVAL`]s.
const PAUSE_POLLS: u32 = 15_000;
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
#[derive(Debug, Deserialize, Serialize)]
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

#[derive(Deserialize, Serialize)]
struct GatePermission {
    command: Utf8PathBuf,
    arguments: Vec<String>,
    /// The lock Postgres and every process it starts hold for as long as they run.
    lock: Option<Utf8PathBuf>,
}

#[derive(Deserialize, Serialize)]
struct GateFailure {
    message: String,
}

/// Starts a monitor for `start.subject` with `executable`, which is `pv` or a build of the
/// `pv-monitor` example, and returns its first state once the runtime has exec'd.
///
/// The reservation passes to the monitor as its stdin, so it stays held with no gap. Any failure
/// kills the monitor and recovers what it left.
/// When provided, the Gateway listeners stay at descriptors 3 and 4 in both processes.
pub async fn start_monitor(
    paths: &PvPaths,
    executable: &Utf8Path,
    start: MonitorStart,
    listeners: Option<&GatewayListeners>,
) -> Result<MonitorState> {
    let subject = start.subject.clone();
    monitor_socket(paths, &subject)?;
    let reservation = MonitorReservation::acquire(paths, &subject)
        .map_err(|error| reservation_error(&subject, error))?;
    if let Some(record) = read_record(paths, &subject)? {
        return Err(DaemonError::MonitorUnresolved {
            subject,
            instance: record.instance,
        });
    }
    remove_monitor_dir(paths, &subject)?;
    let instance = crate::random_hex().map_err(io::Error::other)?;
    let request = Message::new(instance, start);
    let (controller_end, monitor_end) = StdUnixStream::pair()?;
    let mut monitor = spawn_monitor(paths, executable, &reservation, monitor_end, listeners)?;

    match complete_startup(controller_end, &request).await {
        // Tokio reaps the monitor whenever it exits.
        Ok(state) => Ok(state),
        Err(error) => {
            let _kill_result = monitor.start_kill();
            let _wait_result = monitor.wait().await;
            Err(startup_error_after_cleanup(
                error,
                recover_reserved(paths, &subject).await,
            ))
        }
    }
}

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

/// Recovers after the monitor of `subject` died: stops its runtime if the runtime is exactly the
/// recorded process, then removes the records. A live monitor holds its reservation, so this
/// refuses to touch it.
pub async fn recover_monitor(paths: &PvPaths, subject: &str) -> Result<()> {
    let reservation = MonitorReservation::acquire(paths, subject)
        .map_err(|error| reservation_error(subject, error))?;
    recover_reserved(paths, subject).await?;
    reservation.finish_check()?;

    Ok(())
}

async fn recover_reserved(paths: &PvPaths, subject: &str) -> Result<()> {
    let Some(record) = read_record(paths, subject)? else {
        return remove_monitor_dir(paths, subject);
    };
    // After a reboot, nothing the record names can still be running. During this boot,
    // stop live group members only while the recorded leader still proves ownership.
    if record.boot_session_id == platform::current_boot_session_id()?
        && platform::process_group_has_live_members(record.runtime.pid)?
    {
        let runtime = record.runtime;
        match platform::inspect_process_start_identity(runtime.pid)? {
            Some(identity) if identity == runtime.start_identity => {
                let postgres = subject_resource_name(subject) == "postgres";
                stop_process_group(
                    runtime.pid,
                    record.fallback_stop.signal,
                    &record.fallback_stop.deadline(),
                    postgres,
                    None,
                    || process_matches(runtime),
                )
                .await?;
            }
            // A leader that is exiting has no identity yet still counts as live: it may finish.
            None if wait_for_process_group_exit(
                runtime.pid,
                &Deadline::after(&EXITING_LEADER_TIMEOUT),
                None,
            )
            .await? => {}
            Some(_) | None => {
                return Err(DaemonError::UnverifiedProcessGroup { pid: runtime.pid });
            }
        }
    }

    remove_monitor_dir(paths, subject)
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

#[expect(
    clippy::disallowed_methods,
    reason = "the monitor controller owns spawning monitor processes"
)]
fn spawn_monitor(
    paths: &PvPaths,
    executable: &Utf8Path,
    reservation: &MonitorReservation,
    monitor_end: StdUnixStream,
    listeners: Option<&GatewayListeners>,
) -> Result<tokio::process::Child> {
    let mut command = tokio::process::Command::new(executable);
    command
        .arg(MONITOR_RUN_COMMAND)
        .env("HOME", paths.home())
        .stdin(reservation.child_stdio()?)
        .stdout(OwnedFd::from(monitor_end))
        .stderr(Stdio::null());
    if let Some(listeners) = listeners {
        let GatewayListeners { http, https } = listeners.try_clone()?;
        command
            .fd_mappings(vec![
                FdMapping {
                    parent_fd: http,
                    child_fd: 3,
                },
                FdMapping {
                    parent_fd: https,
                    child_fd: 4,
                },
            ])
            .map_err(|_collision| io::Error::other("Gateway listener descriptors collide"))?;
    }

    // Dropping `command` closes this process's copies of the reservation and the socket end.
    Ok(command.spawn()?)
}

async fn complete_startup(
    stream: StdUnixStream,
    request: &Message<MonitorStart>,
) -> Result<MonitorState> {
    let subject = &request.body.subject;
    stream.set_nonblocking(true)?;
    let mut startup = transport(UnixStream::from_std(stream)?);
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
    let stream = clock::timeout(&REQUEST_TIMEOUT, UnixStream::connect(&socket))
        .await
        .map_err(|_elapsed| unavailable(subject, "connecting timed out"))?
        .map_err(|error| unavailable(subject, &format!("cannot connect: {error}")))?;
    if !peer_is_process(&stream, record.monitor, &record.boot_session_id)? {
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

fn peer_is_process(
    stream: &UnixStream,
    expected: RecordedProcess,
    boot: &BootSessionId,
) -> Result<bool> {
    let credentials = stream.peer_cred()?;
    let peer_pid = credentials.pid().and_then(|pid| u32::try_from(pid).ok());

    Ok(credentials.uid() == rustix::process::getuid().as_raw()
        && peer_pid == Some(expected.pid)
        && process_matches(expected)?
        && platform::current_boot_session_id()? == *boot)
}

async fn read_reply(
    connection: &mut DaemonTransport<UnixStream>,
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

/// Runs a monitor: `pv monitor:run`. Its stdin is the reservation and its stdout the startup
/// socket. Returns once a controller releases it, or the lifeline closes and the runtime is
/// cleaned up.
pub fn run_monitor_blocking(paths: PvPaths, hooks: MonitorHooks) -> Result<()> {
    // A session of its own, so a signal for the controller's group or terminal never reaches it.
    rustix::process::setsid().map_err(io::Error::from)?;
    let runtime = platform::current_thread_runtime()?;
    let result = runtime.block_on(run_monitor(&paths, &hooks));
    // A held rotation or the lifeline reader must not keep the monitor alive.
    runtime.shutdown_background();

    result
}

async fn run_monitor(paths: &PvPaths, hooks: &MonitorHooks) -> Result<()> {
    let startup = StdUnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
    startup.set_nonblocking(true)?;
    let mut startup = transport(UnixStream::from_std(startup)?);
    let line = clock::timeout(&STARTUP_REQUEST_TIMEOUT, startup.next())
        .await
        .map_err(|_elapsed| DaemonError::ProtocolTimedOut {
            phase: "monitor startup request",
        })?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the controller closed before sending a startup request",
            )
        })?;
    let request: Message<MonitorStart> = serde_json::from_str(&line.map_err(ProtocolError::from)?)?;

    let monitor = start_runtime(paths, hooks, &request).await;
    let result = match &monitor {
        Ok(monitor) => ReplyResult::State(monitor.state()),
        Err(error) => ReplyResult::Error {
            kind: MonitorErrorKind::StartupFailed,
            message: match error {
                DaemonError::MonitorStartupFailed { message, .. } => message.clone(),
                error => error.to_string(),
            },
        },
    };
    let reply = Message::new(request.instance, result);
    // Keep supervising a started runtime even if the controller has gone.
    let _reply_result = write_line(&mut startup, &reply).await;
    drop(startup);

    monitor?.run(hooks).await
}

async fn start_runtime(
    paths: &PvPaths,
    hooks: &MonitorHooks,
    request: &Message<MonitorStart>,
) -> Result<Monitor> {
    let start = &request.body;
    let subject = &start.subject;
    if request.version != PROTOCOL_VERSION {
        return Err(startup_failed(
            subject,
            format!(
                "this monitor speaks protocol version {PROTOCOL_VERSION}, not {}",
                request.version
            ),
        ));
    }
    let reservation =
        MonitorReservation::adopt(paths, subject, io::stdin().as_fd().try_clone_to_owned()?)?;
    let socket = monitor_socket(paths, subject)?;
    let log = fs::open_private_append_file(&start.log_path)?;
    let lifeline = start
        .lifeline_fd
        .or(hooks.lifeline_fd)
        .map(open_lifeline)
        .transpose()?;
    fs::ensure_user_dir(&paths.monitor_dir(subject))?;
    let (gate, gate_end) = StdUnixStream::pair()?;
    let (pid, gate_program) = spawn_gate(start, &log, gate_end)?;

    match supervise_gate(paths, hooks, request, pid, gate, &socket, &gate_program).await {
        Ok((watch, exit, record, listener)) => Ok(Monitor {
            paths: paths.clone(),
            record,
            watch,
            listener,
            log,
            lifeline,
            _reservation: reservation,
            stop: None,
            exit,
            cleanup: MonitorCleanup::Pending,
            leader_exit: Arc::new(Notify::new()),
            stop_finished: false,
            executor: None,
            rotation: None,
            log_rotation_error: None,
        }),
        Err(error) => {
            abandon_gate(paths, subject, pid).await;
            Err(error)
        }
    }
}

type SupervisedGate = (
    Option<AsyncFd<ProcessExitWatch>>,
    Option<MonitorExit>,
    MonitorRecord,
    UnixListener,
);

/// Records the gate, lets it exec the runtime, and confirms the exec.
async fn supervise_gate(
    paths: &PvPaths,
    hooks: &MonitorHooks,
    request: &Message<MonitorStart>,
    pid: u32,
    gate: StdUnixStream,
    socket: &Utf8Path,
    gate_program: &Path,
) -> Result<SupervisedGate> {
    let start = &request.body;
    let subject = &start.subject;
    let process_watch = ProcessExitWatch::new(pid)?;
    // Process notifications are readable; kqueue cannot be registered as writable.
    let mut watch = AsyncFd::with_interest(process_watch, Interest::READABLE)?;
    let record = MonitorRecord {
        version: PROTOCOL_VERSION,
        subject: subject.clone(),
        instance: request.instance.clone(),
        boot_session_id: platform::current_boot_session_id()?,
        monitor: recorded_process(std::process::id())?,
        runtime: recorded_process(pid)?,
        command: start.command.clone(),
        arguments: start.arguments.clone(),
        log_path: start.log_path.clone(),
        fallback_stop: start.fallback_stop,
    };
    pause(hooks, MonitorPause::BeforePublication).await;
    fs::write_sensitive_file(
        &record_path(paths, subject),
        &serde_json::to_string_pretty(&record)?,
    )?;
    pause(hooks, MonitorPause::BeforePermission).await;
    gate.set_nonblocking(true)?;
    let mut gate = transport(UnixStream::from_std(gate)?);
    let permission = GatePermission {
        command: start.command.clone(),
        arguments: start.arguments.clone(),
        lock: (subject_resource_name(subject) == "postgres")
            .then(|| paths.postgres_process_lock(subject)),
    };
    write_line(&mut gate, &permission).await?;
    pause(hooks, MonitorPause::AfterPermission).await;
    let events = clock::timeout(
        &EXEC_TIMEOUT,
        confirm_exec(&mut watch, &mut gate, subject, pid, gate_program),
    )
    .await
    .map_err(|_elapsed| startup_failed(subject, "the runtime did not start in time"))??;
    let exit = events.exit.map(MonitorExit::from);
    // Stop watching once the exit is known; the leader stays unreaped until cleanup.
    let watch = exit.is_none().then_some(watch);
    fs::remove_file_if_exists(socket)?;
    let listener = UnixListener::bind(socket)?;
    fs::secure_sensitive_file(socket)?;

    Ok((watch, exit, record, listener))
}

/// Waits for the gate's exec. The gate's socket closing proves nothing: only the kqueue exec
/// event does, or the gate's own report that the exec failed.
#[cfg(target_os = "macos")]
async fn confirm_exec(
    watch: &mut AsyncFd<ProcessExitWatch>,
    gate: &mut DaemonTransport<UnixStream>,
    subject: &str,
    _pid: u32,
    _gate_program: &Path,
) -> Result<ProcessEvents> {
    let mut gate_open = true;

    loop {
        tokio::select! {
            events = next_events(watch) => {
                let events = events?;
                if events.exec {
                    return Ok(events);
                }
                if let Some(status) = events.exit {
                    let message = clock::timeout(&GATE_FAILURE_TIMEOUT, gate_failure(gate))
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| format!("the gate exited before the runtime started ({status})"));
                    return Err(startup_failed(subject, message));
                }
            }
            line = gate.next(), if gate_open => match line {
                Some(line) => {
                    let line = line.map_err(ProtocolError::from)?;
                    return Err(startup_failed(subject, failure_message(&line)));
                }
                None => gate_open = false,
            },
        }
    }
}

#[cfg(target_os = "linux")]
async fn confirm_exec(
    watch: &mut AsyncFd<ProcessExitWatch>,
    gate: &mut DaemonTransport<UnixStream>,
    subject: &str,
    pid: u32,
    gate_program: &Path,
) -> Result<ProcessEvents> {
    if let Some(line) = gate.next().await {
        let line = line.map_err(ProtocolError::from)?;
        return Err(startup_failed(subject, failure_message(&line)));
    }
    let gate_name = gate_program
        .file_name()
        .ok_or_else(|| startup_failed(subject, "the gate executable has no file name"))?
        .as_encoded_bytes();
    let gate_name = String::from_utf8_lossy(&gate_name[..gate_name.len().min(15)]);
    // EOF can precede waitable exit. Keep checking status then name within the
    // caller's timeout; the gate's own name remains inconclusive.
    // ponytail: same-name runtimes fail closed; kernel exec events would remove this limit.
    loop {
        let exit = watch.get_mut().try_events()?.exit;
        let runtime_name = platform::inspect_process_comm(pid)?.ok_or_else(|| {
            DaemonError::MissingProcessIdentity {
                name: "runtime gate".to_owned(),
                pid,
            }
        })?;
        if runtime_name != gate_name {
            return Ok(ProcessEvents { exec: true, exit });
        }
        if let Some(status) = exit {
            return Err(startup_failed(
                subject,
                format!("the gate exited before the runtime started ({status})"),
            ));
        }
        clock::poll(POLL_INTERVAL).await;
    }
}

#[cfg(target_os = "macos")]
async fn gate_failure(gate: &mut DaemonTransport<UnixStream>) -> Option<String> {
    let line = gate.next().await?.ok()?;

    Some(failure_message(&line))
}

fn failure_message(line: &str) -> String {
    serde_json::from_str::<GateFailure>(line).map_or_else(
        |_error| "the gate reported an unreadable failure".to_owned(),
        |failure| failure.message,
    )
}

async fn next_events(watch: &mut AsyncFd<ProcessExitWatch>) -> Result<ProcessEvents> {
    loop {
        let mut ready = watch.readable_mut().await?;
        let events = ready.get_inner_mut().try_events()?;
        if events != ProcessEvents::default() {
            return Ok(events);
        }
        ready.clear_ready();
    }
}

/// Kills a gate whose startup failed, reaps it, and removes the records once its group is gone.
async fn abandon_gate(paths: &PvPaths, subject: &str, pid: u32) {
    let stop = MonitorStop {
        signal: StopSignal::Terminate,
        grace_ms: 0,
    };
    let stopped =
        stop_process_group(pid, stop.signal, &stop.deadline(), false, None, || Ok(true)).await;
    if stopped.is_ok() && reap_process_if_child(pid).is_ok() {
        let _remove_result = remove_monitor_dir(paths, subject);
    }
}

#[expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the monitor passes its open log to its own executable and uses std so no Tokio waiter can reap the runtime"
)]
fn spawn_gate(
    start: &MonitorStart,
    log: &std::fs::File,
    gate_end: StdUnixStream,
) -> Result<(u32, PathBuf)> {
    let gate_program = std::env::current_exe()?;
    let mut command = std::process::Command::new(&gate_program);
    command
        .arg(MONITOR_GATE_COMMAND)
        .process_group(0)
        .stdin(OwnedFd::from(gate_end))
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?);
    clear_inherited_php_ini(&mut command);
    command.envs(&start.private_environment);

    // Dropping the std child neither waits for nor kills it.
    Ok((command.spawn()?.id(), gate_program))
}

/// Starts the runtime: `pv monitor:gate`. Its stdin is the monitor's gate socket. It waits for
/// the monitor's permission, then execs the runtime, so the runtime keeps this process's pid and
/// birth identity. Returns only if it cannot.
pub fn run_monitor_gate(hooks: &MonitorHooks) -> Result<()> {
    let mut socket = StdUnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut line = String::new();
    BufReader::new(&socket).read_line(&mut line)?;
    if line.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the monitor closed before permitting the runtime to start",
        )
        .into());
    }
    let permission: GatePermission = serde_json::from_str(&line)?;
    pause_blocking(hooks, MonitorPause::GateAfterPermission);

    // Only the runtime may hold this lock. The monitor never opens it, so it can't outlast Postgres.
    let lock = permission.lock.as_deref().map(state::lock_through_exec);
    let error = match lock.transpose() {
        Ok(_held) => std::process::Command::new(&permission.command)
            .args(&permission.arguments)
            .stdin(Stdio::null())
            .exec(),
        Err(error) => io::Error::other(error),
    };
    let failure = GateFailure {
        message: format!("cannot start {}: {error}", permission.command),
    };
    let _report_result = writeln!(socket, "{}", serde_json::to_string(&failure)?);

    Err(error.into())
}

/// A running monitor's view of its runtime.
#[expect(
    clippy::disallowed_types,
    reason = "the monitor retains the runtime log's append descriptor for rotation"
)]
struct Monitor {
    paths: PvPaths,
    record: MonitorRecord,
    /// The runtime's native exit watch until its exit is known.
    watch: Option<AsyncFd<ProcessExitWatch>>,
    listener: UnixListener,
    log: std::fs::File,
    lifeline: Option<io::PipeReader>,
    _reservation: MonitorReservation,
    stop: Option<MonitorStop>,
    exit: Option<MonitorExit>,
    cleanup: MonitorCleanup,
    leader_exit: Arc<Notify>,
    /// Once the executor is done, no more signals can race reaping the group leader.
    stop_finished: bool,
    executor: Option<JoinHandle<Result<()>>>,
    rotation: Option<JoinHandle<Result<()>>>,
    log_rotation_error: Option<String>,
}

enum Command {
    State(oneshot::Sender<MonitorState>),
    Stop(MonitorStop),
    Release(oneshot::Sender<std::result::Result<(), String>>),
    Exit,
}

impl Monitor {
    fn state(&self) -> MonitorState {
        MonitorState {
            subject: self.record.subject.clone(),
            monitor_pid: self.record.monitor.pid,
            runtime_pid: self.record.runtime.pid,
            stop: self.stop,
            exit: self.exit,
            cleanup: self.cleanup,
            log_rotation_error: self.log_rotation_error.clone(),
        }
    }

    async fn run(mut self, hooks: &MonitorHooks) -> Result<()> {
        let (commands, mut requests) = mpsc::channel(16);
        let mut lifeline = self.lifeline.take().map(watch_lifeline).transpose()?;
        let mut self_release = false;
        let rotation_period = Limit::new(
            "monitor log rotation",
            hooks
                .rotation_interval_ms
                .map_or(ROTATION_INTERVAL, Duration::from_millis),
        );
        // A moment, not a duration: the branch waits while a rotation runs, and a duration would
        // only start counting once it is polled again.
        let rotation_tick =
            clock::sleep_until(&rotation_period, clock::now() + rotation_period.duration());
        tokio::pin!(rotation_tick);
        if self.exit.is_some() {
            self.report_crash();
            self.start_cleanup(self.record.fallback_stop);
        }

        loop {
            if self_release {
                match self.cleanup {
                    MonitorCleanup::Complete => {
                        return remove_monitor_dir(&self.paths, &self.record.subject);
                    }
                    // Keep the records as evidence for recovery.
                    MonitorCleanup::Unproven => return Ok(()),
                    MonitorCleanup::Pending => {}
                }
            }

            let watch = self.watch.as_mut().map(next_events);
            tokio::select! {
                Some(events) = OptionFuture::from(watch) => self.observe(events?, hooks),
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _address)) => {
                        let instance = self.record.instance.clone();
                        tokio::spawn(answer(stream, instance, commands.clone()));
                    }
                    // A persistent failure such as EMFILE stays ready; don't spin on it.
                    Err(_error) => clock::poll(ACCEPT_ERROR_BACKOFF).await,
                },
                Some(command) = requests.recv() => match command {
                    Command::State(reply) => {
                        // A previously live descendant can exit without another leader event.
                        if self.cleanup == MonitorCleanup::Unproven && self.exit.is_some() {
                            self.complete_cleanup(hooks);
                        }
                        let _send_result = reply.send(self.state());
                    }
                    Command::Stop(stop) => {
                        self.stop.get_or_insert(stop);
                        self.start_cleanup(stop);
                    }
                    Command::Release(reply) => {
                        let _send_result = reply.send(self.releasable());
                    }
                    // The reservation is still held, so no replacement can own these records.
                    Command::Exit => {
                        return remove_monitor_dir(&self.paths, &self.record.subject);
                    }
                },
                Some(stopped) = OptionFuture::from(self.executor.as_mut()) => {
                    self.executor = None;
                    self.finish_stop(stopped.map_err(DaemonError::from).flatten(), hooks);
                }
                Some(_) = OptionFuture::from(lifeline.as_mut()) => {
                    lifeline = None;
                    self_release = true;
                    self.start_cleanup(self.record.fallback_stop);
                }
                () = &mut rotation_tick, if self.rotation.is_none() => {
                    rotation_tick.set(clock::sleep_until(
                        &rotation_period,
                        clock::now() + rotation_period.duration(),
                    ));
                    match self.start_rotation(hooks) {
                        Ok(rotation) => self.rotation = Some(rotation),
                        Err(error) => self.log_rotation_error = Some(error.to_string()),
                    }
                }
                Some(rotated) = OptionFuture::from(self.rotation.as_mut()) => {
                    self.rotation = None;
                    let result = rotated.map_err(DaemonError::from).flatten();
                    self.log_rotation_error = result.err().map(|error| error.to_string());
                }
            }
        }
    }

    fn observe(&mut self, events: ProcessEvents, hooks: &MonitorHooks) {
        let Some(status) = events.exit else {
            return;
        };
        self.watch = None;
        self.exit = Some(MonitorExit::from(status));
        self.leader_exit.notify_one();
        self.report_crash();
        if self.stop_finished {
            self.complete_cleanup(hooks);
        } else {
            // The runtime exited on its own: stop whatever it left in its group.
            self.start_cleanup(self.record.fallback_stop);
        }
    }

    /// Tells the daemon if the runtime crashed, rather than exiting because something stopped it.
    fn report_crash(&self) {
        if self.stop.is_none() && self.exit.is_some_and(MonitorExit::is_crash) {
            let paths = self.paths.clone();
            // Best effort: without an answer, the daemon's next periodic scan finds the crash.
            tokio::spawn(async move { client::report_runtime_crash(&paths).await });
        }
    }

    /// Starts the one stop executor of this instance, unless it already ran. A repeated stop
    /// never resets its deadline, and a client disconnecting never cancels it.
    fn start_cleanup(&mut self, stop: MonitorStop) {
        if self.executor.is_some() || self.stop_finished {
            return;
        }
        let runtime = self.record.runtime;
        let gateway = (self.record.subject == "gateway"
            && self.exit.is_none()
            && stop.signal == StopSignal::Terminate
            && stop.grace_ms > 0)
            .then(|| {
                (
                    self.paths.gateway_admin_socket(),
                    self.record.boot_session_id.clone(),
                )
            });
        let postgres = subject_resource_name(&self.record.subject) == "postgres";
        // ponytail: Linux contains runtimes with process groups only, the same as macOS.
        // The original plan (2026-09-29, step 8) was a child subreaper plus cgroups:
        // - prctl(PR_SET_CHILD_SUBREAPER) in `pv monitor:run`, so descendants that
        //   leave the group (Postgres backends call setsid(), double-forked daemons)
        //   re-parent to the monitor instead of systemd/init. The monitor would then
        //   have to reap them and SIGKILL any survivors after the group kill. "No
        //   children left" (waitpid ECHILD) would prove the whole tree is gone.
        // - One cgroup v2 leaf per runtime under a delegated subtree: either
        //   `Delegate=yes` on pv-daemon.service, or one `systemd-run --user --scope`
        //   per monitor. `cgroup.kill` (kernel >= 5.14) is an atomic force-kill of
        //   every descendant, and `cgroup.events` `populated 0` proves the tree is
        //   empty even after the monitor dies. This interacts with
        //   `KillMode=process` (D18): a delegated subtree under pv-daemon.service
        //   is still inside the service's cgroup.
        // Revisit if any of these show up on Linux:
        // - processes survive `pv daemon:disable` / `pv uninstall`
        // - MySQL helpers outlive a reported stop (Postgres's hold a lock that shows it)
        // - a port is still held after a stop reported success
        // - "cleanup unproven" errors appear
        // The unreaped leader pins the group's id, so the group is still the runtime's.
        let leader_exit = self.leader_exit.clone();
        self.executor = Some(tokio::spawn(async move {
            let grace = stop.deadline();
            if let Some((endpoint, boot)) = gateway {
                // Give the whole group time to handle SIGTERM if Caddy stalls,
                // leaves descendants, or we cannot confirm the group exited.
                let admin = Deadline::after(&Limit::new("Gateway admin stop", stop.grace() / 4));
                if caddy_admin::request_stop(&endpoint, &admin, |stream| {
                    matches!(peer_is_process(stream, runtime, &boot), Ok(true))
                })
                .await
                    && matches!(
                        wait_for_process_group_exit(runtime.pid, &admin, Some(&leader_exit)).await,
                        Ok(true)
                    )
                {
                    return Ok(());
                }
            }
            stop_process_group(
                runtime.pid,
                stop.signal,
                &grace,
                postgres,
                Some(&leader_exit),
                || Ok(true),
            )
            .await
        }));
    }

    fn finish_stop(&mut self, stopped: Result<()>, hooks: &MonitorHooks) {
        self.stop_finished = true;
        if self.exit.is_some() {
            self.complete_cleanup(hooks);
        } else if stopped.is_err() {
            // Keep watching. The exit event can arrive after the last signal wait.
            self.cleanup = MonitorCleanup::Unproven;
        }
    }

    /// Proves the group empty one final time, then reaps the leader, exactly once.
    fn complete_cleanup(&mut self, hooks: &MonitorHooks) {
        let pid = self.record.runtime.pid;
        let group_empty = hooks
            .unknown_group_check_until
            .as_ref()
            .is_none_or(|path| path.exists())
            && matches!(platform::process_group_has_live_members(pid), Ok(false));
        self.cleanup = if group_empty && reap_process_if_child(pid).is_ok() {
            MonitorCleanup::Complete
        } else {
            MonitorCleanup::Unproven
        };
    }

    fn releasable(&self) -> std::result::Result<(), String> {
        if self.exit.is_some() && self.cleanup == MonitorCleanup::Complete {
            return Ok(());
        }

        Err("the runtime has not exited with its cleanup complete".to_owned())
    }

    fn start_rotation(&self, hooks: &MonitorHooks) -> Result<JoinHandle<Result<()>>> {
        let log = self.log.try_clone()?;
        let path = self.record.log_path.clone();
        let threshold = hooks.rotation_bytes.unwrap_or(rotation::ROTATION_BYTES);
        let hooks = hooks.clone();

        Ok(tokio::task::spawn_blocking(move || {
            rotation::rotate_if_needed(&log, &path, threshold, || {
                pause_blocking(&hooks, MonitorPause::RotationCopy);
            })
        }))
    }
}

async fn answer(
    stream: UnixStream,
    instance: String,
    commands: mpsc::Sender<Command>,
) -> Result<()> {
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

fn open_lifeline(fd: i32) -> Result<io::PipeReader> {
    if fd > 2
        && let Ok(lifeline) = fs::open_inherited_pipe(fd)
    {
        return Ok(lifeline);
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("lifeline descriptor {fd} is not an inherited pipe"),
    )
    .into())
}

fn watch_lifeline(mut lifeline: io::PipeReader) -> Result<oneshot::Receiver<()>> {
    let (closed, receiver) = oneshot::channel();
    std::thread::Builder::new()
        .name("pv-monitor-lifeline".to_owned())
        .spawn(move || {
            // Returns once every write end is closed: the controller holding it is gone.
            let _read_result = io::copy(&mut lifeline, &mut io::sink());
            let _send_result = closed.send(());
        })?;

    Ok(receiver)
}

/// Holds at `point` until the test continues it, but for 150 s at most, so a test that dies while
/// it holds leaves nothing paused: the monitor then carries on and sees the closed lifeline. That
/// outlasts the CI profile's 120 s limit on a test, so a stalled test can't pass because of it.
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

impl MonitorExit {
    /// Whether a runtime that PV didn't stop crashed. SIGTERM, or the exit 0 that follows it, means
    /// something else stopped it, such as a logout, when PV must not start it again right away.
    fn is_crash(self) -> bool {
        self != Self::Code(0) && self != Self::Signal(Signal::TERM.as_raw())
    }
}

impl From<ExitStatus> for MonitorExit {
    fn from(status: ExitStatus) -> Self {
        match status.code() {
            Some(code) => Self::Code(code),
            None => Self::Signal(status.signal().unwrap_or_default()),
        }
    }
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
