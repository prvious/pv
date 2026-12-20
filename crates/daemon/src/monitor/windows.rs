//! The monitor alone owns the job. Dropping the controller cannot kill its runtime.
use std::io;
use std::os::windows::io::AsHandle;
use std::process::Stdio;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use futures_util::StreamExt as _;
use platform::clock::{self, Deadline, Limit};
use platform::windows::{Job, pipe};
use protocol::{ProtocolError, transport, write_line};
use state::{MonitorReservation, PvPaths, fs};
use tokio::net::windows::named_pipe::NamedPipeClient;
use tokio::process::Command as Process;
use tokio::sync::mpsc;

use super::{
    ACCEPT_ERROR_BACKOFF, Command, MONITOR_RUN_COMMAND, Message, MonitorCleanup, MonitorErrorKind,
    MonitorExit, MonitorHooks, MonitorPause, MonitorRecord, MonitorStart, MonitorState,
    MonitorStop, PROTOCOL_VERSION, ROTATION_INTERVAL, ReplyResult, STARTUP_REPLY_TIMEOUT,
    STARTUP_REQUEST_TIMEOUT, answer, monitor_socket, pause, process_matches, read_record,
    record_path, recorded_process, remove_monitor_dir, reservation_error, rotation, send_startup,
    startup_failed,
};
use crate::supervisor::{clear_inherited_php_ini, subject_resource_name};
use crate::{DaemonError, Result, StopSignal, caddy_admin, startup_error_after_cleanup};

const STARTUP_INSTANCE: &str = "PV_MONITOR_STARTUP_INSTANCE";

pub(super) fn peer_is_monitor(client: &NamedPipeClient, record: &MonitorRecord) -> Result<bool> {
    Ok(pipe::server_pid(client)? == record.monitor.pid
        && process_matches(record.monitor)?
        && platform::current_boot_session_id()? == record.boot_session_id)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the controller launches the independent monitor and retains its handle through startup"
)]
pub async fn start_monitor(
    paths: &PvPaths,
    executable: &Utf8Path,
    start: MonitorStart,
) -> Result<MonitorState> {
    let subject = start.subject.clone();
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
    let mut listener = pipe::Listener::bind(&paths.monitors().join(&instance))?;
    let mut monitor = Process::new(executable)
        .arg(MONITOR_RUN_COMMAND)
        .env("USERPROFILE", paths.home())
        .env(STARTUP_INSTANCE, &instance)
        .stdin(reservation.child_stdio()?)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(platform::windows::INDEPENDENT_PROCESS_GROUP)
        .spawn()?;
    let request = Message::new(instance, start);
    let handshake = async {
        let stream = listener.accept().await?;
        // Never send the private runtime environment to a different process.
        if Some(pipe::client_pid(&stream)?) != monitor.id() {
            return Err(startup_failed(&subject, "unexpected startup peer"));
        }
        send_startup(transport(stream), &request).await
    };
    let result = clock::timeout(&STARTUP_REPLY_TIMEOUT, handshake)
        .await
        .unwrap_or_else(|_| Err(startup_failed(&subject, "monitor startup timed out")));
    match result {
        Ok(state) => Ok(state),
        Err(error) => {
            let cleanup = match monitor.kill().await {
                Ok(()) => recover_reserved(paths, &subject),
                Err(error) => Err(error.into()),
            };
            Err(startup_error_after_cleanup(error, cleanup))
        }
    }
}

pub async fn recover_monitor(paths: &PvPaths, subject: &str) -> Result<()> {
    let _reservation = MonitorReservation::acquire(paths, subject)
        .map_err(|error| reservation_error(subject, error))?;
    recover_reserved(paths, subject)
}

fn recover_reserved(paths: &PvPaths, subject: &str) -> Result<()> {
    if let Some(record) = read_record(paths, subject)?
        && record.boot_session_id == platform::current_boot_session_id()?
    {
        // Losing the reservation proves the monitor exited. A launcher can exit
        // before its server, so its disappearance alone cannot authorize reuse.
        return Err(DaemonError::RuntimeCleanupUnproven {
            pid: record.runtime.pid,
            reason: "the monitor exited before confirming its job was empty; restart Windows before recovering this runtime".to_owned(),
        });
    }
    remove_monitor_dir(paths, subject)
}

pub fn run_monitor_blocking(paths: PvPaths, hooks: MonitorHooks) -> Result<()> {
    let runtime = platform::current_thread_runtime()?;
    let result = runtime.block_on(run_monitor(&paths, &hooks));
    runtime.shutdown_background();
    result
}

async fn run_monitor(paths: &PvPaths, hooks: &MonitorHooks) -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the controller passes a single-use pipe identifier to this process"
    )]
    let instance = std::env::var(STARTUP_INSTANCE).map_err(io::Error::other)?;
    if instance.len() != 32 || !instance.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::other("invalid startup instance").into());
    }
    let receive = async {
        let mut startup = transport(pipe::connect(&paths.monitors().join(&instance)).await?);
        let line = startup
            .next()
            .await
            .ok_or_else(|| io::Error::other("controller disconnected"))?
            .map_err(ProtocolError::from)?;
        let request: Message<MonitorStart> = serde_json::from_str(&line)?;
        if request.version != PROTOCOL_VERSION || request.instance != instance {
            return Err(startup_failed(
                &request.body.subject,
                "invalid startup request",
            ));
        }
        Ok((startup, request))
    };
    let (mut startup, request) = clock::timeout(&STARTUP_REQUEST_TIMEOUT, receive)
        .await
        .map_err(|_| DaemonError::ProtocolTimedOut {
            phase: "monitor startup request",
        })??;
    let monitor = Monitor::start(paths, request, hooks).await;
    let reply = match &monitor {
        Ok(monitor) => ReplyResult::State(monitor.state.clone()),
        Err(error) => ReplyResult::Error {
            kind: MonitorErrorKind::StartupFailed,
            message: error.to_string(),
        },
    };
    let _sent = write_line(&mut startup, &Message::new(instance, reply)).await;
    drop(startup);
    monitor?.run(paths, hooks).await
}

#[expect(
    clippy::disallowed_types,
    reason = "monitor retains the open log independently of runtime appends"
)]
struct Monitor {
    _reservation: MonitorReservation,
    listener: pipe::Listener,
    record: MonitorRecord,
    state: MonitorState,
    job: Option<Job>,
    log: std::fs::File,
}

impl Monitor {
    async fn start(
        paths: &PvPaths,
        request: Message<MonitorStart>,
        hooks: &MonitorHooks,
    ) -> Result<Self> {
        let start = request.body;
        let subject = &start.subject;
        let reservation = MonitorReservation::adopt(
            paths,
            subject,
            io::stdin().as_handle().try_clone_to_owned()?.into(),
        )?;
        fs::ensure_user_dir(&paths.monitor_dir(subject))?;
        let listener = pipe::Listener::bind(&monitor_socket(paths, subject)?)?;
        let log = fs::open_private_append_file(&start.log_path)?;
        let rotation = pv_fs::windows::rotation_handle(&log)?;
        let mut command = Process::new(&start.command);
        clear_inherited_php_ini(command.as_std_mut());
        if subject_resource_name(subject) == "rustfs"
            && let Some((volume, options)) = start.arguments.split_last()
            && let Some(directory) = Utf8Path::new(volume).parent()
            && let Some(name) = Utf8Path::new(volume).file_name()
        {
            // RustFS splits absolute volume paths at spaces even when the
            // entire path is a single Windows argument.
            command.current_dir(directory).args(options).arg(name);
        } else {
            command.args(&start.arguments);
        }
        command
            .env_remove(STARTUP_INSTANCE)
            .envs(&start.private_environment)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        let mut job = Job::spawn_suspended(command)?;
        let runtime_pid = job
            .id()
            .ok_or_else(|| startup_failed(subject, "missing runtime PID"))?;
        let monitor_pid = std::process::id();
        let record = MonitorRecord {
            version: PROTOCOL_VERSION,
            subject: subject.clone(),
            instance: request.instance,
            boot_session_id: platform::current_boot_session_id()?,
            monitor: recorded_process(monitor_pid)?,
            runtime: recorded_process(runtime_pid)?,
            command: start.command,
            arguments: start.arguments,
            log_path: start.log_path,
            fallback_stop: start.fallback_stop,
        };
        pause(hooks, MonitorPause::BeforePublication).await;
        fs::write_sensitive_file(
            &record_path(paths, subject),
            &serde_json::to_string(&record)?,
        )?;
        pause(hooks, MonitorPause::BeforePermission).await;
        if let Err(error) = job.resume() {
            job.stop().await?;
            remove_monitor_dir(paths, subject)?;
            return Err(error.into());
        }
        pause(hooks, MonitorPause::AfterPermission).await;
        let state = MonitorState {
            subject: start.subject,
            monitor_pid,
            runtime_pid,
            stop: None,
            exit: None,
            cleanup: MonitorCleanup::Pending,
            log_rotation_error: None,
        };
        Ok(Self {
            _reservation: reservation,
            listener,
            record,
            state,
            job: Some(job),
            log: rotation,
        })
    }

    async fn run(mut self, paths: &PvPaths, hooks: &MonitorHooks) -> Result<()> {
        let (commands, mut requests) = mpsc::channel(16);
        let period = Limit::new(
            "monitor log rotation",
            hooks
                .rotation_interval_ms
                .map_or(ROTATION_INTERVAL, Duration::from_millis),
        );
        let mut next = clock::now() + period.duration();
        let mut cleanup = None;
        let mut rotating = None;
        loop {
            tokio::select! {
                accepted = self.listener.accept() => match accepted {
                    Ok(stream) => { tokio::spawn(answer(stream, self.record.instance.clone(), commands.clone())); }
                    Err(_) => clock::poll(ACCEPT_ERROR_BACKOFF).await,
                },
                Some(command) = requests.recv() => match command {
                    Command::State(reply) => { let _sent = reply.send(self.state.clone()); }
                    Command::Stop(stop) => {
                        self.state.stop.get_or_insert(stop);
                        if let Some(job) = self.job.take() {
                            cleanup = Some(tokio::spawn(finish_job(job, self.record.clone(), Some((stop, paths.gateway_admin_socket())), None)));
                        }
                    }
                    Command::Release(reply) => {
                        let result = if self.state.cleanup == MonitorCleanup::Complete {
                            Ok(())
                        } else {
                            Err("the runtime has not exited with its cleanup complete".to_owned())
                        };
                        let _sent = reply.send(result);
                    }
                    Command::Exit => return remove_monitor_dir(paths, &self.record.subject),
                },
                Some(status) = futures_util::future::OptionFuture::from(self.job.as_mut().map(Job::wait)) => {
                    let exit = status?.code().map(MonitorExit::Code);
                    self.state.exit = exit;
                    if let Some(job) = self.job.take() {
                        cleanup = Some(tokio::spawn(finish_job(job, self.record.clone(), None, exit)));
                    }
                }
                Some(result) = futures_util::future::OptionFuture::from(cleanup.as_mut()) => {
                    cleanup = None;
                    let (exit, complete) = result?;
                    self.state.exit = exit;
                    self.state.cleanup = if complete && hooks.unknown_group_check_until.as_ref().is_none_or(|path| path.exists()) {
                        MonitorCleanup::Complete
                    } else {
                        MonitorCleanup::Unproven
                    };
                }
                () = clock::sleep_until(&period, next), if rotating.is_none() => {
                    next = clock::now() + period.duration();
                    match rotation::start(&self.log, &self.record.log_path, hooks) {
                        Ok(handle) => rotating = Some(handle),
                        Err(error) => self.state.log_rotation_error = Some(error.to_string()),
                    }
                }
                Some(result) = futures_util::future::OptionFuture::from(rotating.as_mut()) => {
                    rotating = None;
                    self.state.log_rotation_error = result?.err().map(|error| error.to_string());
                }
            }
        }
    }
}

async fn finish_job(
    mut job: Job,
    record: MonitorRecord,
    stop: Option<(MonitorStop, Utf8PathBuf)>,
    mut exit: Option<MonitorExit>,
) -> (Option<MonitorExit>, bool) {
    if let Some((stop, endpoint)) = stop {
        let deadline = stop.deadline();
        let grace = Limit::new("runtime graceful stop", stop.grace());
        if record.subject == "gateway" && stop.signal == StopSignal::Terminate && stop.grace_ms > 0
        {
            // Preserve the Unix budget for the fallback if Caddy stalls.
            let admin = Deadline::after(&Limit::new("Gateway admin stop", stop.grace() / 4));
            if caddy_admin::request_stop(&endpoint, &admin, |stream| {
                stream.peer_pid().ok() == Some(record.runtime.pid)
                    && matches!(process_matches(record.runtime), Ok(true))
                    && platform::current_boot_session_id().ok() == Some(record.boot_session_id)
            })
            .await
                && let Ok(Ok(status)) = admin.timeout(&grace, job.wait_empty()).await
            {
                return (status.code().map(MonitorExit::Code), true);
            }
        }
        let graceful = async {
            request_shutdown(&record).await?;
            job.wait_empty().await
        };
        if let Ok(Ok(status)) = deadline.timeout(&grace, graceful).await {
            return (status.code().map(MonitorExit::Code), true);
        }
    }
    let complete = job.stop().await.is_ok();
    if exit.is_none() && complete {
        // A forced Windows job termination can report exit code zero.
        // Never present that as a successful graceful database shutdown.
        exit = Some(MonitorExit::Forced);
    }
    (exit, complete)
}

async fn request_shutdown(record: &MonitorRecord) -> io::Result<()> {
    match subject_resource_name(&record.subject) {
        "postgres" => {
            let data = option_value(record, "-D")?;
            let mut command = Process::new(record.command.with_file_name("pg_ctl.exe"));
            command
                .args(["stop", "-D", data, "-m", "fast", "-w"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut stop = Job::spawn(command)?;
            if !stop.wait_empty().await?.success() {
                return Err(io::Error::other("pg_ctl failed to request fast shutdown"));
            }
            Ok(())
        }
        "mysql" => {
            let port = option_value(record, "--port")?
                .parse::<u16>()
                .map_err(io::Error::other)?;
            crate::managed_resources::shutdown_mysql(
                port,
                Utf8Path::new(option_value(record, "--datadir")?),
            )
            .await
        }
        _ => platform::windows::send_break(record.runtime.pid),
    }
}

fn option_value<'a>(record: &'a MonitorRecord, name: &str) -> io::Result<&'a str> {
    record
        .arguments
        .windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str())
        .ok_or_else(|| io::Error::other(format!("missing runtime argument {name}")))
}
