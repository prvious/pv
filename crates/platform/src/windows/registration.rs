use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use state::PvPaths;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

use super::{pipe, system};
use crate::clock::{self, Limit};
use crate::error::integration_error;
use crate::managed_file::managed_file_state;
use crate::{Result, current_thread_runtime};

pub const DAEMON_REGISTRATION_NAME: &str = "sign-in task";
const STOP_LIMIT: Limit = Limit::new("Windows daemon stop request", Duration::from_secs(5));

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonRegistrationConfig {
    program: Utf8PathBuf,
}

impl DaemonRegistrationConfig {
    pub fn for_paths(paths: &PvPaths) -> Self {
        Self {
            program: paths.active_pv_binary(),
        }
    }
}

managed_file_state! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    DaemonRegistrationFileState(value, expected, actual): DaemonRegistrationConfig,
    #[cfg(unix)]
    inspect_daemon_registration_file(DaemonRegistrationConfig, PV_MARKER, identity)
}

pub fn daemon_registration_path(_home: &Path) -> PathBuf {
    let account =
        pv_fs::windows::current_user_sid().unwrap_or_else(|_| "unknown account".to_owned());
    PathBuf::from(format!(r"Task Scheduler\PV daemon {account}"))
}

fn task(action: &str, config: &DaemonRegistrationConfig) -> Result<String> {
    current_thread_runtime()
        .and_then(|runtime| {
            runtime.block_on(system::run(
                include_str!("task.ps1"),
                &[
                    ("PV_TASK_ACTION", action),
                    ("PV_DAEMON_EXE", config.program.as_str()),
                ],
            ))
        })
        .map_err(integration_error)
}

fn current() -> Result<DaemonRegistrationConfig> {
    Ok(DaemonRegistrationConfig::for_paths(
        &PvPaths::default_home().map_err(integration_error)?,
    ))
}

pub fn inspect_daemon_registration_file(
    path: &Utf8Path,
    expected: Option<&DaemonRegistrationConfig>,
) -> DaemonRegistrationFileState {
    use DaemonRegistrationFileState as State;
    let path = path.to_owned();
    let config = match expected.cloned().map_or_else(current, Ok) {
        Ok(config) => config,
        Err(error) => {
            return State::Unreadable {
                path,
                message: error.to_string(),
            };
        }
    };
    match task("inspect", &config).as_deref() {
        Ok("missing") => State::Missing { path },
        Ok("conflict") => State::Conflict { path },
        Ok("current" | "disabled") => State::Current {
            path,
            value: config,
        },
        Ok("stale") => State::Stale {
            path,
            expected: Some(config),
            actual: None,
        },
        Ok(other) => State::Unreadable {
            path,
            message: format!("unexpected Task Scheduler response: {other}"),
        },
        Err(error) => State::Unreadable {
            path,
            message: error.to_string(),
        },
    }
}

pub fn daemon_registration_enabled(_path: &Utf8Path) -> bool {
    matches!(
        current()
            .and_then(|config| task("inspect", &config))
            .as_deref(),
        Ok("current")
    )
}

pub fn write_daemon_registration_file(
    _path: &Utf8Path,
    config: &DaemonRegistrationConfig,
) -> Result<()> {
    task("register", config).map(drop)
}

pub fn enable_daemon_registration(_path: &Utf8Path) -> Result<()> {
    task("enable", &current()?).map(drop)
}

pub fn remove_daemon_registration(_path: &Utf8Path) -> Result<()> {
    task("remove", &current()?).map(drop)
}

pub fn restart_daemon_registration() -> Result<()> {
    task("start", &current()?).map(drop)
}

pub fn stop_daemon_registration() -> Result<()> {
    let paths = PvPaths::default_home().map_err(integration_error)?;
    task("disable", &DaemonRegistrationConfig::for_paths(&paths))?;
    current_thread_runtime()
        .map_err(integration_error)?
        .block_on(request_stop(&paths))
        .map_err(integration_error)
}

// Task Scheduler's hard stop can also terminate descendants. Only the
// daemon listens on this private endpoint. Its monitors remain independent.
pub fn bind_stop(paths: &PvPaths) -> Result<pipe::Listener> {
    // A sign-in can follow cleanup of transient state. The pipe name
    // depends on the directory's file ID, even before the database opens.
    state::fs::ensure_user_dir(paths.run()).map_err(integration_error)?;
    pipe::Listener::bind(&paths.run().join("daemon-stop")).map_err(integration_error)
}

pub async fn request_stop(paths: &PvPaths) -> io::Result<()> {
    let send = async {
        let mut client = match pipe::connect(&paths.run().join("daemon-stop")).await {
            Ok(client) => client,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        client.write_u8(1).await?;
        client.read_u8().await.map(drop)
    };
    clock::timeout(&STOP_LIMIT, send)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "daemon stop request timed out"))?
}

pub async fn wait_for_stop(mut listener: pipe::Listener) -> io::Result<()> {
    loop {
        let mut stream = listener.accept().await?;
        if let Ok(Ok(1)) = clock::timeout(&STOP_LIMIT, stream.read_u8()).await {
            let _acknowledged = stream.write_u8(1).await;
            return Ok(());
        }
    }
}

/// Task Scheduler starts a console executable in its own window. Never hide
/// a terminal shared with an interactive shell or any other process.
pub fn hide_private_console() {
    let mut pid = 0;
    // SAFETY: The process list buffer holds one DWORD. Only act on the
    // current console when that one entry is the calling process itself.
    unsafe {
        if GetConsoleProcessList(&mut pid, 1) == 1 && pid == std::process::id() {
            let window = GetConsoleWindow();
            if !window.is_null() {
                ShowWindow(window, SW_HIDE);
            }
        }
    }
}
