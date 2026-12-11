use std::os::fd::{AsRawFd, OwnedFd};
use std::process::{Child, ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use platform::clock;
use rustix::fs::FileType;
#[cfg(not(target_os = "linux"))]
use rustix::fs::{Mode, OFlags};
use rustix::io::{FdFlags, fcntl_setfd};
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::events::{EventKind, EventLog};
use crate::{
    BUILD_ID, DESCENDANT_FLAG, Pause, Persona, Scenario, ScenarioFile, events_path, gateway,
    lifeline, mailpit, mysql, postgres, redis, rustfs, scenario_path, tcp_holder,
};

#[expect(
    clippy::disallowed_types,
    reason = "pv-fake starts its own descendant, as a runtime starts a worker process"
)]
type DescendantCommand = std::process::Command;

pub(crate) fn run() -> Result<ExitCode> {
    let argv = std::env::args_os()
        .map(|argument| {
            argument
                .into_string()
                .map_err(|argument| anyhow!("argument {argument:?} is not UTF-8"))
        })
        .collect::<Result<Vec<_>>>()?;
    let Some(executable) = argv.first().map(Utf8PathBuf::from) else {
        bail!("started without an argv[0]");
    };
    if !executable.is_absolute() {
        bail!(
            "started as {executable}; start pv-fake by absolute path so it can find its scenario"
        );
    }
    let scenario_path = scenario_path(&executable);
    if !state::fs::path_is_file(&scenario_path)? {
        bail!("no scenario file at {scenario_path}; install fakes with pv_fake::install");
    }
    let scenario_file: ScenarioFile<serde_json::Value> =
        serde_json::from_str(&state::fs::read_to_string(&scenario_path)?)
            .with_context(|| format!("parsing {scenario_path}"))?;
    if scenario_file.build_id != BUILD_ID {
        bail!(
            "{executable} is an older pv-fake build than the one that installed it; rebuild the \
             daemon's examples (`cargo nextest run -p daemon` without `--test`, or `cargo build -p \
             daemon --examples`)"
        );
    }
    let scenario: Scenario = serde_json::from_value(scenario_file.scenario)
        .with_context(|| format!("parsing {scenario_path}"))?;
    let events = EventLog::new(events_path(&executable));
    // Before the runtime opens its own descriptors, which would take free numbers.
    let inherited_sockets = inherited_sockets()?;
    let inherited = match scenario.persona {
        Persona::Caddy | Persona::FrankenPhp => gateway::InheritedListeners::adopt(&argv)?,
        _ => gateway::InheritedListeners::default(),
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = match argv.as_slice() {
        [_executable, flag, parent_fd] if flag == DESCENDANT_FLAG => {
            let parent_fd = parent_fd
                .parse()
                .with_context(|| format!("descendant parent pipe {parent_fd}"))?;
            runtime.block_on(run_descendant(scenario, parent_fd, events))
        }
        _ => runtime.block_on(run_persona(
            scenario,
            argv,
            events,
            inherited,
            inherited_sockets,
        )),
    };
    // The lifeline watcher blocks on its pipe until the test process exits; don't wait for it.
    runtime.shutdown_background();

    result
}

async fn run_persona(
    scenario: Scenario,
    argv: Vec<String>,
    events: EventLog,
    inherited: gateway::InheritedListeners,
    inherited_sockets: Vec<i32>,
) -> Result<ExitCode> {
    // Install handlers first, so a SIGTERM that arrives during startup is handled, not fatal.
    let mut signals = Signals::new()?;
    let lifeline_armed = match scenario.lifeline_fd {
        Some(fd) => lifeline::arm(fd, events.clone(), EventKind::LifelineFired),
        None => false,
    };
    events.record(EventKind::Started {
        persona: scenario.persona,
        argv: argv.clone(),
        lifeline_armed,
        inherited_sockets,
    })?;
    let descendant = if scenario.settings.descendant {
        Some(spawn_descendant(&argv, &events)?)
    } else {
        None
    };

    // Signals end a fake even while it is paused during startup.
    let started = tokio::select! {
        started = start_persona(&scenario, &argv, &events, inherited) => Ok(started?),
        received = signals.next() => Err(received),
    };
    let code = match started {
        Ok(Started::Exited(code)) => code,
        Ok(Started::Serving) => record_signal(signals.next().await, &events)?,
        Ok(Started::ServingPostgres(clients)) => {
            events.record(EventKind::TcpReady {
                address: clients.address,
            })?;
            loop {
                let received = signals.next().await;
                let code = record_signal(received, &events)?;
                if (received == "SIGINT" && scenario.settings.postgres_ignore_sigint)
                    || (received == "SIGQUIT" && scenario.settings.postgres_ignore_sigquit)
                {
                    continue;
                }
                // PostgreSQL's smart shutdown: after SIGTERM it keeps serving its open clients until
                // they disconnect. ponytail: any second signal ends the wait; PostgreSQL ends it on
                // SIGINT and waits on through another SIGTERM, which PV never sends.
                if received == "SIGTERM" {
                    tokio::select! {
                        () = clients.closed() => {}
                        received = signals.next() => {
                            record_signal(received, &events)?;
                        }
                    }
                }
                break code;
            }
        }
        Ok(Started::ServingUntilSigterm) => loop {
            let received = signals.next().await;
            let code = record_signal(received, &events)?;
            if received == "SIGTERM" {
                break code;
            }
        },
        Err(received) => record_signal(received, &events)?,
    };
    if let Some(descendant) = descendant {
        descendant.stop()?;
    }
    events.record(EventKind::Exit { code })?;

    Ok(ExitCode::from(code))
}

/// What a persona does once it has started.
enum Started {
    /// Exit now with this code.
    Exited(u8),
    /// Serve until SIGTERM or SIGINT.
    Serving,
    /// Serve until SIGINT or SIGQUIT, or after SIGTERM until its clients have disconnected.
    ServingPostgres(postgres::Clients),
    /// Serve until SIGTERM, ignoring SIGINT as MySQL does.
    ServingUntilSigterm,
}

pub(crate) async fn hold(pause: &Pause, events: &EventLog) -> Result<()> {
    events.record(EventKind::Held {
        until: pause.until.clone(),
    })?;
    while !state::fs::path_entry_exists(&pause.until)? {
        clock::poll(Duration::from_millis(10)).await;
    }
    Ok(())
}

async fn start_persona(
    scenario: &Scenario,
    argv: &[String],
    events: &EventLog,
    inherited: gateway::InheritedListeners,
) -> Result<Started> {
    if let Some(pause) = &scenario.settings.start_pause {
        hold(pause, events).await?;
    }
    let exit_code = match scenario.persona {
        Persona::LongRunning => None,
        Persona::TcpHolder => {
            tcp_holder::start(&scenario.settings, events).await?;
            None
        }
        Persona::Caddy | Persona::FrankenPhp => {
            gateway::start(argv, &scenario.settings, events, inherited).await?
        }
        Persona::RedisServer => redis::start(argv).await?,
        Persona::Mailpit => mailpit::start(argv).await?,
        Persona::PvFakeMailpit => mailpit::start_pv_fake(argv, &scenario.settings, events).await?,
        Persona::Rustfs => rustfs::start(argv, &scenario.settings).await?,
        Persona::Initdb => Some(postgres::initdb(argv)?),
        Persona::Postgres => {
            return Ok(match postgres::start(argv, &scenario.settings).await? {
                postgres::Postgres::Exited(code) => Started::Exited(code),
                postgres::Postgres::Serving(clients) => Started::ServingPostgres(clients),
            });
        }
        Persona::Mysqld => {
            return Ok(match mysql::start(argv).await? {
                mysql::Mysqld::Initialized(code) => Started::Exited(code),
                mysql::Mysqld::Serving => Started::ServingUntilSigterm,
            });
        }
    };

    Ok(exit_code.map_or(Started::Serving, Started::Exited))
}

fn record_signal(received: &str, events: &EventLog) -> Result<u8> {
    events.record(EventKind::Signal {
        signal: received.to_owned(),
    })?;

    Ok(0)
}

/// A descendant this fake started, with the write end of the pipe it watches.
struct Descendant {
    process: Child,
    pipe: OwnedFd,
}

impl Descendant {
    /// Closes the pipe, which makes the descendant exit, and reaps it, so it doesn't linger as a
    /// zombie where nothing reaps orphans.
    fn stop(mut self) -> Result<()> {
        drop(self.pipe);
        self.process.wait()?;

        Ok(())
    }
}

/// Starts this fake again as a descendant in its process group. The descendant watches the read
/// end of a pipe whose write end only this process holds, so it exits when this process does.
fn spawn_descendant(argv: &[String], events: &EventLog) -> Result<Descendant> {
    let Some(executable) = argv.first() else {
        bail!("started without an argv[0]");
    };
    let (read, write) = rustix::pipe::pipe()?;
    // ponytail: close-on-exec lands one syscall late, as for the lifeline; nothing else in this
    // process spawns, so no other child can inherit the write end in between.
    fcntl_setfd(&write, FdFlags::CLOEXEC)?;
    let process = DescendantCommand::new(executable)
        .args([DESCENDANT_FLAG, &read.as_raw_fd().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    events.record(EventKind::DescendantSpawned {
        descendant_pid: i32::try_from(process.id())?,
    })?;

    Ok(Descendant {
        process,
        pipe: write,
    })
}

/// A descendant stays alive, doing nothing, until its parent fake or the installing test process
/// is gone, or it is signaled.
async fn run_descendant(scenario: Scenario, parent_fd: i32, events: EventLog) -> Result<ExitCode> {
    let mut signals = Signals::new()?;
    let resident_mib = scenario.settings.descendant_resident_mib;
    let mut resident = vec![0_u8; usize::try_from(resident_mib)? * 1024 * 1024];
    // Writing one byte per page makes every page resident.
    for byte in resident.iter_mut().step_by(4096) {
        *byte = 1;
    }
    if resident_mib > 0 {
        events.record(EventKind::DescendantResident)?;
    }
    if let Some(fd) = scenario.lifeline_fd {
        lifeline::arm(fd, events.clone(), EventKind::LifelineFired);
    }
    lifeline::arm(parent_fd, events, EventKind::ParentExited);
    signals.next().await;
    std::hint::black_box(&resident);

    Ok(ExitCode::SUCCESS)
}

struct Signals {
    terminate: Signal,
    interrupt: Signal,
    quit: Signal,
}

impl Signals {
    fn new() -> Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
            quit: signal(SignalKind::quit())?,
        })
    }

    async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.quit.recv() => "SIGQUIT",
        }
    }
}

/// The descriptors from 3 up that this process inherited as sockets.
fn inherited_sockets() -> Result<Vec<i32>> {
    let mut sockets = Vec::new();
    for path in state::fs::read_dir_paths(Utf8Path::new(DESCRIPTOR_DIRECTORY))? {
        if let Some(fd) = path.file_name().and_then(|name| name.parse::<i32>().ok())
            && fd > 2
            && is_socket(&path)
        {
            sockets.push(fd);
        }
    }
    sockets.sort_unstable();

    Ok(sockets)
}

#[cfg(target_os = "linux")]
const DESCRIPTOR_DIRECTORY: &str = "/proc/self/fd";

/// Stat follows `/proc/self/fd/<fd>` to the descriptor's socket.
#[cfg(target_os = "linux")]
fn is_socket(path: &Utf8Path) -> bool {
    rustix::fs::stat(path.as_std_path())
        .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Socket)
}

#[cfg(not(target_os = "linux"))]
const DESCRIPTOR_DIRECTORY: &str = "/dev/fd";

/// Opening `/dev/fd/<fd>` duplicates the descriptor. Check the duplicate, never the path: macOS
/// shares the vnode behind `/dev/fd/<fd>` between processes, so stat on it races.
#[cfg(not(target_os = "linux"))]
fn is_socket(path: &Utf8Path) -> bool {
    rustix::fs::open(
        path.as_std_path(),
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .and_then(|duplicate| rustix::fs::fstat(&duplicate))
    .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Socket)
}
