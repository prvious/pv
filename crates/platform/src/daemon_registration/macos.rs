use std::collections::BTreeMap;
use std::io;
use std::process::{Command, Output};

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};

use crate::{
    GATEWAY_HTTP_PORT, GATEWAY_HTTP_SOCKET, GATEWAY_HTTPS_PORT, GATEWAY_HTTPS_SOCKET,
    PlatformError, Result,
};

pub const DAEMON_REGISTRATION_LABEL: &str = "com.prvious.pv.daemon";
pub const DAEMON_REGISTRATION_FILE_NAME: &str = "com.prvious.pv.daemon.plist";
pub(super) const PV_MARKER: &str = "<!-- Managed by PV -->";
const DAEMON_COMMAND: &str = "daemon:run";
/// Runs the daemon, and the runtimes that inherit this from it, without launchd's default CPU and
/// I/O limits. `Adaptive` would lift them only while an XPC client waits, and PV has none.
const PROCESS_TYPE: &str = "Interactive";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonRegistrationConfig {
    pub program_path: Utf8PathBuf,
    pub stdout_path: Utf8PathBuf,
    pub stderr_path: Utf8PathBuf,
}

impl DaemonRegistrationConfig {
    pub fn for_paths(paths: &state::PvPaths) -> Self {
        Self::new(
            paths.active_pv_binary(),
            paths.daemon_registration_stdout_log(),
            paths.daemon_registration_stderr_log(),
        )
    }

    pub fn new(
        program_path: impl Into<Utf8PathBuf>,
        stdout_path: impl Into<Utf8PathBuf>,
        stderr_path: impl Into<Utf8PathBuf>,
    ) -> Self {
        Self {
            program_path: program_path.into(),
            stdout_path: stdout_path.into(),
            stderr_path: stderr_path.into(),
        }
    }

    pub fn render(&self) -> Result<String> {
        let mut content = Vec::new();
        plist::to_writer_xml(&mut content, &LaunchAgentPlist::from(self))
            .map_err(|error| PlatformError::LaunchAgent(error.to_string()))?;
        let content = String::from_utf8(content)
            .map_err(|error| PlatformError::LaunchAgent(error.to_string()))?;

        Ok(insert_pv_marker(&content))
    }

    pub fn parse(content: &str) -> Option<Self> {
        if !content.lines().any(|line| line.trim() == PV_MARKER) {
            return None;
        }

        plist::from_bytes::<LaunchAgentPlist>(content.as_bytes())
            .ok()
            .and_then(DaemonRegistrationConfig::try_from_plist)
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct LaunchAgentPlist {
    #[serde(rename = "Label")]
    label: String,
    #[serde(rename = "ProgramArguments")]
    program_arguments: Vec<String>,
    #[serde(rename = "KeepAlive")]
    keep_alive: bool,
    #[serde(rename = "RunAtLoad")]
    run_at_load: bool,
    /// A plist from before PV set this doesn't parse, so it is stale.
    #[serde(rename = "ProcessType")]
    process_type: String,
    #[serde(rename = "StandardOutPath")]
    stdout_path: String,
    #[serde(rename = "StandardErrorPath")]
    stderr_path: String,
    /// launchd opens these as root and hands them to the daemon, which passes them to the
    /// Gateway. A plist from before they existed doesn't parse, so it is stale.
    #[serde(rename = "Sockets")]
    sockets: BTreeMap<String, LaunchSocket>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct LaunchSocket {
    #[serde(rename = "SockNodeName")]
    node_name: String,
    #[serde(rename = "SockServiceName")]
    service_name: String,
    #[serde(rename = "SockFamily")]
    family: String,
    #[serde(rename = "SockType")]
    socket_type: String,
}

impl LaunchSocket {
    fn loopback(port: u16) -> Self {
        Self {
            node_name: "127.0.0.1".to_owned(),
            service_name: port.to_string(),
            family: "IPv4".to_owned(),
            socket_type: "stream".to_owned(),
        }
    }
}

fn gateway_sockets() -> BTreeMap<String, LaunchSocket> {
    BTreeMap::from([
        (
            GATEWAY_HTTP_SOCKET.to_owned(),
            LaunchSocket::loopback(GATEWAY_HTTP_PORT),
        ),
        (
            GATEWAY_HTTPS_SOCKET.to_owned(),
            LaunchSocket::loopback(GATEWAY_HTTPS_PORT),
        ),
    ])
}

impl From<&DaemonRegistrationConfig> for LaunchAgentPlist {
    fn from(config: &DaemonRegistrationConfig) -> Self {
        Self {
            label: DAEMON_REGISTRATION_LABEL.to_string(),
            program_arguments: vec![config.program_path.to_string(), DAEMON_COMMAND.to_string()],
            keep_alive: true,
            run_at_load: true,
            process_type: PROCESS_TYPE.to_owned(),
            stdout_path: config.stdout_path.to_string(),
            stderr_path: config.stderr_path.to_string(),
            sockets: gateway_sockets(),
        }
    }
}

impl DaemonRegistrationConfig {
    fn try_from_plist(plist: LaunchAgentPlist) -> Option<Self> {
        if plist.label != DAEMON_REGISTRATION_LABEL
            || !plist.keep_alive
            || !plist.run_at_load
            || plist.process_type != PROCESS_TYPE
            || plist.sockets != gateway_sockets()
        {
            return None;
        }

        let [program_path, daemon_command] = plist.program_arguments.as_slice() else {
            return None;
        };
        if daemon_command != DAEMON_COMMAND {
            return None;
        }

        Some(Self::new(
            program_path.as_str(),
            plist.stdout_path.as_str(),
            plist.stderr_path.as_str(),
        ))
    }
}

/// Whether launchd opens sockets for the LaunchAgent at `path`, even if the rest of it is stale.
pub(super) fn declares_sockets(path: &Utf8Path) -> bool {
    state::fs::read_optional_to_string(path)
        .ok()
        .flatten()
        .and_then(|content| plist::from_bytes::<plist::Dictionary>(content.as_bytes()).ok())
        .is_some_and(|plist| plist.contains_key("Sockets"))
}

fn insert_pv_marker(content: &str) -> String {
    if let Some((declaration, body)) = content.split_once('\n') {
        format!("{declaration}\n{PV_MARKER}\n{body}")
    } else {
        format!("{PV_MARKER}\n{content}")
    }
}

pub fn enable(path: &Utf8Path) -> Result<()> {
    let target = launchctl_gui_target();
    let plist_path = path.to_string();
    run_launchctl(&["bootstrap", &target, &plist_path])
}

pub fn stop() -> Result<()> {
    let service = launchctl_service_target();
    run_launchctl(&["bootout", &service])
}

pub fn restart() -> Result<()> {
    let service = launchctl_service_target();
    run_launchctl(&["kickstart", "-k", &service])
}

fn launchctl_gui_target() -> String {
    format!("gui/{}", rustix::process::getuid().as_raw())
}

fn launchctl_service_target() -> String {
    format!("{}/{}", launchctl_gui_target(), DAEMON_REGISTRATION_LABEL)
}

fn run_launchctl(args: &[&str]) -> Result<()> {
    let command = format!("/bin/launchctl {}", args.join(" "));
    let output = launchctl_output(args).map_err(|source| PlatformError::LaunchAgentCommand {
        command: command.clone(),
        source,
    })?;

    if output.status.success() {
        Ok(())
    } else if output.stderr.is_empty() {
        Err(PlatformError::LaunchAgentCommandStatus {
            command,
            status: output.status.to_string(),
        })
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

        Err(PlatformError::LaunchAgent(format!(
            "{command} exited with {status}: {stderr}",
            status = output.status,
        )))
    }
}

fn launchctl_output(args: &[&str]) -> io::Result<Output> {
    Command::new("/bin/launchctl").args(args).output()
}
