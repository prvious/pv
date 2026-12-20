#[cfg(target_os = "macos")]
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
use crate::PlatformError;
#[cfg(target_os = "macos")]
use crate::command::run_system_command_output_with_timeout;
use crate::{Result, loopback_tcp_port_available};

#[cfg(target_os = "linux")]
mod linux;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LowPortInspection {
    pub ports: Vec<LowPortState>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LowPortState {
    pub port: u16,
    pub available: bool,
    pub owners: Vec<PortOwner>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PortOwner {
    pub pid: u32,
    pub command: String,
}

impl LowPortState {
    pub fn new(port: u16, available: bool) -> Self {
        Self {
            port,
            available,
            owners: Vec::new(),
        }
    }

    pub fn conflict_message(&self) -> String {
        if self.owners.is_empty() {
            return format!(
                "Loopback TCP port {} is unavailable; PV could not identify a listening process.",
                self.port
            );
        }
        let owners = self
            .owners
            .iter()
            .map(|owner| format!("{} (pid {})", owner.command, owner.pid))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Loopback TCP port {} is unavailable. TCP listeners reported on this port: {owners}.",
            self.port
        )
    }
}

#[cfg(windows)]
pub fn inspect_low_ports() -> Result<LowPortInspection> {
    inspect_loopback_ports(&[crate::GATEWAY_HTTP_PORT, crate::GATEWAY_HTTPS_PORT])
}

/// A bind probe decides availability; listener inspection supplies diagnostics only.
pub(crate) fn inspect_loopback_ports(ports: &[u16]) -> Result<LowPortInspection> {
    let mut inspection = LowPortInspection {
        ports: ports
            .iter()
            .map(|&port| LowPortState::new(port, loopback_tcp_port_available(port)))
            .collect(),
    };
    if inspection.ports.iter().all(|port| port.available) {
        return Ok(inspection);
    }
    #[cfg(target_os = "macos")]
    {
        let port_list = ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        // One selector avoids failure when only some requested ports have listeners.
        let selector = format!("-iTCP:{port_list}");
        let output = run_system_command_output_with_timeout(
            "/usr/sbin/lsof",
            &["-nP", &selector, "-sTCP:LISTEN", "-F", "pcn"],
            Duration::from_secs(2),
            Some(1),
        )?;
        parse_lsof_owners(&output, &mut inspection.ports);
    }
    #[cfg(target_os = "linux")]
    linux::populate_owners(&mut inspection.ports)
        .map_err(|source| PlatformError::LowPortProcfs(Box::new(source)))?;
    #[cfg(windows)]
    {
        use crate::windows::system;
        // Binding is authoritative. Reporting an unavailable listener's name
        // can fail for a protected process or a reserved port range.
        const LISTENERS: &str = r#"
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Get-NetTCPConnection -State Listen -LocalPort ([uint16[]]$env:PV_PORTS.Split(',')) -ErrorAction SilentlyContinue |
    Where-Object { $_.LocalAddress -in '127.0.0.1','0.0.0.0','::' } | ForEach-Object {
        $process = Get-Process -Id $_.OwningProcess -ErrorAction SilentlyContinue
        if ($process) { [Console]::WriteLine("$($_.LocalPort) $($_.OwningProcess) $($process.Name)") }
    }
"#;
        let requested = ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        if let Ok(output) = crate::current_thread_runtime().and_then(|runtime| {
            runtime.block_on(system::run(LISTENERS, &[("PV_PORTS", &requested)]))
        }) {
            for line in output.lines() {
                if let Some((port, rest)) = line.split_once(' ')
                    && let Some((pid, name)) = rest.split_once(' ')
                    && let (Ok(port), Ok(pid)) = (port.parse(), pid.parse())
                {
                    record_owner(&mut inspection.ports, port, pid, name);
                }
            }
        }
    }
    Ok(inspection)
}

#[cfg(any(target_os = "macos", test))]
fn parse_lsof_owners(output: &str, ports: &mut [LowPortState]) {
    let mut pid = None;
    let mut command = None;
    for line in output.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse::<u32>().ok().filter(|&pid| pid > 0);
            command = None;
        } else if let Some(value) = line.strip_prefix('c') {
            command = (!value.is_empty()).then_some(value);
        } else if let Some(value) = line.strip_prefix('n')
            && let Some(pid) = pid
            && let Some(command) = command
            && let Some((address, port)) = value.rsplit_once(':')
            && matches!(address, "*" | "127.0.0.1" | "[::]")
            && let Ok(port) = port.parse::<u16>()
        {
            record_owner(ports, port, pid, command);
        }
    }
}

fn record_owner(ports: &mut [LowPortState], port: u16, pid: u32, command: &str) {
    if let Some(state) = ports
        .iter_mut()
        .find(|state| state.port == port && !state.available)
        // Bound diagnostics so the helper reply stays within its 16 KiB frame.
        && state.owners.len() < 8
        && !state.owners.iter().any(|owner| owner.pid == pid)
    {
        state.owners.push(PortOwner {
            pid,
            command: command.to_owned(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use insta::assert_debug_snapshot;

    use super::inspect_loopback_ports;
    use super::{LowPortInspection, LowPortState, parse_lsof_owners};

    #[test]
    fn lsof_fields_name_and_deduplicate_owners_without_deciding_availability() {
        for (name, fields) in [
            ("named_owner", "p412\ncnginx\nf5\nn127.0.0.1:80\n"),
            (
                "several_pids",
                "p412\ncnginx\nn*:80\np501\ncPython\nn127.0.0.1:443\n",
            ),
            (
                "nginx_master_workers",
                "p412\ncnginx\nn*:80\nn*:80\nn*:443\np413\ncnginx\nn*:80\nn*:443\np414\ncnginx\nn*:80\n",
            ),
            ("no_matching_owners", ""),
            (
                "mixed_ipv4_and_ipv6_wildcard",
                "p412\ncnginx\nn127.0.0.1:80\np501\ncPython\nn*:80\n",
            ),
            (
                "no_matching_owners",
                "p412\ncnginx\nn192.168.1.10:80\nn[::1]:443\nn*:48080\npinvalid\ncPython\nn*:80\np501\nn*:443\n",
            ),
        ] {
            let mut inspection = LowPortInspection {
                ports: vec![LowPortState::new(80, false), LowPortState::new(443, false)],
            };
            parse_lsof_owners(fields, &mut inspection.ports);
            let messages = inspection
                .ports
                .iter()
                .map(LowPortState::conflict_message)
                .collect::<Vec<_>>();
            assert_debug_snapshot!(name, (inspection, messages));
        }
    }

    #[test]
    fn lsof_owners_are_capped_and_free_ports_have_no_owners() {
        let fields = (1..=10)
            .map(|pid| format!("p{pid}\ncnginx\nn*:80\nn*:443\n"))
            .collect::<String>();
        let mut states = vec![LowPortState::new(80, false), LowPortState::new(443, true)];
        parse_lsof_owners(&fields, &mut states);
        assert_debug_snapshot!(states);
    }

    #[test]
    fn inspection_finds_one_held_port_when_the_other_is_free() -> anyhow::Result<()> {
        #[cfg(unix)]
        let port = pv_fake::port()?;
        #[cfg(windows)]
        let port = 0;
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        #[cfg(windows)]
        let port = listener.local_addr()?.port();
        #[cfg(windows)]
        let unused_port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
        #[cfg(unix)]
        let unused_port = pv_fake::port()?;
        let inspection = inspect_loopback_ports(&[port, unused_port])?;
        assert_eq!(inspection.ports.len(), 2);
        assert!(!inspection.ports[0].available);
        assert!(
            inspection.ports[0]
                .owners
                .iter()
                .any(|owner| owner.pid == std::process::id())
        );
        assert!(inspection.ports[1].available);
        assert!(inspection.ports[1].owners.is_empty());
        drop(listener);
        Ok(())
    }
}
