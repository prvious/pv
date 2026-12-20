//! Builds a runtime monitor with test hooks along with the daemon's tests; see
//! `pv_fake::example_binary`. It runs the entry points of `pv monitor:run` and `pv monitor:gate`
//! with the [`daemon::MonitorHooks`] a test writes to `pv-monitor-hooks.json` in its PV home.

use std::io::{self, Write as _};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use camino::Utf8PathBuf;
#[cfg(unix)]
use daemon::MONITOR_GATE_COMMAND;
use daemon::{DaemonError, MONITOR_RUN_COMMAND, MonitorHooks};
use platform::clock::{self, FakeClock, Limit};
use state::PvPaths;

const HOOKS_FILE: &str = "pv-monitor-hooks.json";

fn main() -> ExitCode {
    let command = std::env::args().nth(1);
    let result = PvPaths::default_home()
        .map_err(DaemonError::from)
        .and_then(|paths| {
            let hooks = hooks(&paths);
            match command.as_deref() {
                Some(MONITOR_RUN_COMMAND) => {
                    start_clock_driver(&paths)?;
                    daemon::run_monitor_blocking(paths, hooks)
                }
                #[cfg(unix)]
                Some(MONITOR_GATE_COMMAND) => daemon::run_monitor_gate(&hooks),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("usage: pv-monitor {MONITOR_RUN_COMMAND}"),
                )
                .into()),
            }
        });

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _write_result = writeln!(io::stderr(), "pv-monitor: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The clock is process-local. Let the test advance the monitor's clock after observing a signal.
fn start_clock_driver(paths: &PvPaths) -> daemon::Result<()> {
    let directory = paths.home().join("pv-monitor-clock");
    if !state::fs::path_is_directory(&directory)? {
        return Ok(());
    }

    let clock = clock::install_fake_for_test();
    let runtime = platform::current_thread_runtime()?;
    thread::Builder::new()
        .name("pv-monitor-clock".to_owned())
        .spawn(move || {
            if let Err(error) = runtime.block_on(advance_clock(clock, directory)) {
                let _write_result = writeln!(io::stderr(), "pv-monitor clock: {error}");
            }
        })?;

    Ok(())
}

async fn advance_clock(clock: &'static FakeClock, directory: Utf8PathBuf) -> anyhow::Result<()> {
    // A restarted runtime has a new monitor but shares the same clock directory.
    // Each monitor must handle each requested stage once.
    let mut stages = vec![
        ("gateway-stop", "Gateway admin stop"),
        ("stop-grace", "stop grace"),
        ("immediate-shutdown", "PostgreSQL immediate shutdown"),
    ];
    while !stages.is_empty() {
        let Some(index) = stages
            .iter()
            .position(|(file, _)| directory.join(file).exists())
        else {
            clock::poll(Duration::from_millis(10)).await;
            continue;
        };
        let (file, name) = stages.remove(index);
        let request = directory.join(file);
        let before = clock::now();
        // Polling clients keep connecting while the clock jumps past their request limit.
        clock
            .advance_when_waiting_unless(
                &Limit::new(name, Duration::ZERO),
                &Limit::new("monitor request", Duration::ZERO),
            )
            .await?;
        state::fs::write_sensitive_file(
            &request.with_extension("elapsed"),
            &clock::elapsed(before).as_millis().to_string(),
        )?;
    }
    Ok(())
}

fn hooks(paths: &PvPaths) -> MonitorHooks {
    state::fs::read_to_string(&paths.home().join(HOOKS_FILE))
        .ok()
        .and_then(|hooks| serde_json::from_str(&hooks).ok())
        .unwrap_or_default()
}
