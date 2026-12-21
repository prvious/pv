//! Fixtures shared by the root integration test targets.

use std::io::{self, BufRead, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Output;
use std::time::Duration;

use anyhow::Result;
use assert_cmd::Command;
use camino::Utf8Path;
use platform::clock::{self, real};
use protocol::{DaemonCommand, DaemonRequest, PROTOCOL_VERSION};
use state::{Database, PvPaths};

pub(crate) const PREPARE_HOOK: &str = "serve: false\nhooks:\n  prepare:\n    - touch prepared\n";

pub(crate) const TRUST_HOOKS: &str = "serve: false\nhooks:\n  prepare:\n    - touch prepared\n  setup:\n    - \"touch set-up # \\e[2K\\rhidden\"\n";

pub(crate) fn assert_hook_trust(paths: &PvPaths, project: &Utf8Path, approved: bool) -> Result<()> {
    let database = Database::open(paths)?;
    let folder = state::fs::canonicalize(project)?;
    let commands = [
        "touch prepared".to_owned(),
        "touch set-up # \u{1b}[2K\rhidden".to_owned(),
    ];
    let pending = database.unapproved_hook_commands(&folder, &commands)?;
    let expected: &[String] = if approved { &[] } else { &commands };
    assert_eq!(pending, expected);
    assert!(database.projects()?.is_empty());
    assert!(database.recent_jobs()?.is_empty());
    assert!(!project.join("prepared").exists());
    assert!(!project.join("set-up").exists());
    assert!(!project.join(".env").exists());
    assert_eq!(
        state::fs::read_to_string(&project.join("pv.yml"))?,
        TRUST_HOOKS
    );
    Ok(())
}

/// Runs the built `pv` in `current_dir` with `home` as its home, without a
/// terminal.
pub(crate) fn run_pv_in(args: &[&str], current_dir: &Utf8Path, home: &Utf8Path) -> Result<Output> {
    let mut command = Command::cargo_bin("pv")?;
    command.env_remove("NO_COLOR");
    command.env("HOME", home.as_str());
    command.current_dir(current_dir);
    command.timeout(Duration::from_secs(20));

    Ok(command.args(args).output()?)
}

/// Read one command from a real CLI process with a bounded wait.
pub(crate) fn daemon_request(listener: &UnixListener) -> Result<(UnixStream, DaemonCommand)> {
    listener.set_nonblocking(true)?;
    let deadline = real::now() + Duration::from_secs(20);
    let socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && real::now() < deadline => {
                clock::poll_blocking(Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    };
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(&socket).read_line(&mut line)?;
    let request: DaemonRequest = serde_json::from_str(&line)?;
    assert_eq!(request.protocol_version, PROTOCOL_VERSION);
    Ok((socket, request.command))
}
