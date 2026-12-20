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
use super::{BootSessionId, RecordedProcess};
use platform::{GatewayListeners, ProcessEvents, ProcessExitWatch};
use protocol::{DaemonTransport, ProtocolError, transport, write_line};
use serde::{Deserialize, Serialize};
use state::{MonitorReservation, PvPaths, fs};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

#[cfg(target_os = "linux")]
use super::POLL_INTERVAL;
use super::{
    ACCEPT_ERROR_BACKOFF, Command, MONITOR_GATE_COMMAND, MONITOR_RUN_COMMAND, Message,
    MonitorCleanup, MonitorErrorKind, MonitorExit, MonitorHooks, MonitorPause, MonitorRecord,
    MonitorStart, MonitorState, MonitorStop, PROTOCOL_VERSION, ROTATION_INTERVAL, ReplyResult,
    STARTUP_REQUEST_TIMEOUT, answer, monitor_socket, pause, pause_blocking, process_matches,
    read_record, record_path, recorded_process, remove_monitor_dir, reservation_error, rotation,
    send_startup, startup_failed,
};
use crate::supervisor::{
    clear_inherited_php_ini, reap_process_if_child,
    stop_process_group, subject_resource_name, wait_for_process_group_exit,
};
use crate::{DaemonError, Result, StopSignal, caddy_admin, startup_error_after_cleanup};

const EXEC_TIMEOUT: Limit = Limit::new("monitor exec", Duration::from_secs(10));
#[cfg(target_os = "macos")]
const GATE_FAILURE_TIMEOUT: Limit = Limit::new("monitor gate failure", Duration::from_millis(100));
const EXITING_LEADER_TIMEOUT: Limit = Limit::new("monitor exiting leader", Duration::from_secs(1));
#[derive(Deserialize, Serialize)]
struct GatePermission {
    command: Utf8PathBuf,
    arguments: Vec<String>,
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
    stream.set_nonblocking(true)?;
    let startup = transport(UnixStream::from_std(stream)?);
    send_startup(startup, request).await
}

pub(super) fn peer_is_monitor(stream: &UnixStream, record: &MonitorRecord) -> Result<bool> {
    peer_is_process(stream, record.monitor, &record.boot_session_id)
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

    let error = std::process::Command::new(&permission.command)
        .args(&permission.arguments)
        .stdin(Stdio::null())
        .exec();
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
        if self.stop_finished {
            self.complete_cleanup(hooks);
        } else {
            // The runtime exited on its own: stop whatever it left in its group.
            self.start_cleanup(self.record.fallback_stop);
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
        // - Postgres backends or MySQL helpers outlive a reported stop
        // - a port is still held after a stop reported success
        // - "cleanup unproven" errors appear
        // - a logout leaves Postgres monitor records that only a reboot clears (spec O1)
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
impl From<ExitStatus> for MonitorExit {
    fn from(status: ExitStatus) -> Self {
        match status.code() {
            Some(code) => Self::Code(code),
            None => Self::Signal(status.signal().unwrap_or_default()),
        }
    }
}
