use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use platform::clock;
use rustix::fs::FileType;
#[cfg(target_os = "macos")]
use rustix::fs::{Mode, OFlags};
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::events::{EventKind, EventLog};
use crate::{
    BUILD_ID, DESCENDANT_FLAG, Lifeline, Persona, Scenario, ScenarioFile, events_path, gateway,
    lifeline, mailpit, mysql, postgres, redis, rustfs, scenario_path, tcp_holder,
};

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

    let runtime = platform::current_thread_runtime()?;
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
    let busy_backend = scenario.settings.postgres_busy_backend;
    let descendant = if scenario.settings.descendant || busy_backend {
        Some(spawn_descendant(&argv, &events, busy_backend)?)
    } else {
        None
    };

    // Signals end a fake even while it is paused during startup.
    let started = tokio::select! {
        started = start_persona(&scenario, &argv, &events, inherited) => started?,
        received = signals.next() => Started::Exited(record_signal(received, &events)?),
    };
    let code = match started {
        Started::Exited(code) => code,
        Started::Serving => record_signal(signals.next().await, &events)?,
        Started::ServingPostgres(clients) => {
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
        Started::ServingUntilSigterm => loop {
            let received = signals.next().await;
            let code = record_signal(received, &events)?;
            if received == "SIGTERM" {
                break code;
            }
        },
    };
    if let Some(descendant) = descendant {
        descendant.stop()?;
    }
    events.record(EventKind::Exit { code })?;

    Ok(ExitCode::from(code))
}

/// What a persona does once it has started.
pub(crate) enum Started {
    /// Exit now with this code.
    Exited(u8),
    /// Serve until SIGTERM or SIGINT.
    Serving,
    /// Serve until SIGINT or SIGQUIT, or after SIGTERM until its clients have disconnected.
    ServingPostgres(postgres::Clients),
    /// Serve until SIGTERM, ignoring SIGINT as MySQL does.
    ServingUntilSigterm,
}

pub(crate) async fn hold(until: Option<&Utf8Path>, events: &EventLog) -> Result<()> {
    if let Some(until) = until
        && !state::fs::path_entry_exists(until)?
    {
        events.record(EventKind::Held {
            until: until.to_owned(),
        })?;
        while !state::fs::path_entry_exists(until)? {
            clock::poll(Duration::from_millis(10)).await;
        }
    }
    Ok(())
}

async fn start_persona(
    scenario: &Scenario,
    argv: &[String],
    events: &EventLog,
    inherited: gateway::InheritedListeners,
) -> Result<Started> {
    let settings = &scenario.settings;
    hold(settings.start_hold_until.as_deref(), events).await?;
    match scenario.persona {
        Persona::LongRunning => Ok(Started::Serving),
        Persona::TcpHolder => tcp_holder::start(settings, events).await,
        Persona::Caddy | Persona::FrankenPhp => {
            gateway::start(argv, settings, events, inherited).await
        }
        Persona::RedisServer => redis::start(argv).await,
        Persona::Mailpit => mailpit::start(argv, settings.mailpit_after_response, events).await,
        Persona::Rustfs => rustfs::start(argv, settings).await,
        Persona::Initdb => postgres::initdb(argv).map(Started::Exited),
        Persona::Postgres => postgres::start(argv, settings).await,
        Persona::Mysqld => mysql::start(argv).await,
    }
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
    busy_backend: bool,
}

impl Descendant {
    /// Closes the pipe, which makes the descendant exit, and reaps it, so it doesn't linger as a
    /// zombie where nothing reaps orphans.
    fn stop(mut self) -> Result<()> {
        drop(self.pipe);
        if self.busy_backend {
            self.process.kill()?;
        }
        self.process.wait()?;

        Ok(())
    }
}

/// Starts this fake again as a descendant in its process group. The descendant watches the read
/// end of a pipe whose write end only this process holds, so it exits when this process does. A
/// busy backend gets its own process group and doesn't watch the pipe.
#[expect(
    clippy::disallowed_methods,
    reason = "the fake closes its descendant pipe and waits for the child on shutdown"
)]
fn spawn_descendant(argv: &[String], events: &EventLog, busy_backend: bool) -> Result<Descendant> {
    let Some(executable) = argv.first() else {
        bail!("started without an argv[0]");
    };
    let Lifeline { read, write } = Lifeline::new()?;
    let mut command = Command::new(executable);
    command
        .args([DESCENDANT_FLAG, &read.as_raw_fd().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if busy_backend {
        command.process_group(0);
    }
    let process = command.spawn()?;
    events.record(EventKind::DescendantSpawned {
        descendant_pid: process.id(),
    })?;

    Ok(Descendant {
        process,
        pipe: write,
        busy_backend,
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
    if scenario.settings.postgres_busy_backend {
        loop {
            signals.next().await;
        }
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

#[cfg(target_os = "macos")]
const DESCRIPTOR_DIRECTORY: &str = "/dev/fd";

/// Opening `/dev/fd/<fd>` duplicates the descriptor. Check the duplicate, never the path: macOS
/// shares the vnode behind `/dev/fd/<fd>` between processes, so stat on it races.
#[cfg(target_os = "macos")]
fn is_socket(path: &Utf8Path) -> bool {
    rustix::fs::open(
        path.as_std_path(),
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .and_then(|duplicate| rustix::fs::fstat(&duplicate))
    .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Socket)
}
