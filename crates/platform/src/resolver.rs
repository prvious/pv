#[cfg(unix)]
use std::net::Ipv4Addr;

#[cfg(any(target_os = "macos", all(test, unix)))]
use camino::Utf8Path;
use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
use crate::PlatformError;
use crate::Result;
#[cfg(target_os = "macos")]
use crate::command::run_system_command;
use crate::managed_file::managed_file_state;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{
    DNS_MUTATION_TIMEOUT, apply_resolver_config_privileged, remove_resolver_config_privileged,
};
#[cfg(target_os = "linux")]
pub use linux::{start_resolver_link, stop_resolver_link};

#[cfg(target_os = "linux")]
pub const SYSTEM_RESOLVER_TEST_PATH: &str = "/etc/systemd/system/pv-dns.service";
#[cfg(target_os = "macos")]
pub const SYSTEM_RESOLVER_TEST_PATH: &str = "/etc/resolver/test";
#[cfg(windows)]
pub const SYSTEM_RESOLVER_TEST_PATH: &str = "NRPT/.test";
#[cfg(unix)]
const PV_MARKER: &str = "# Managed by PV";
/// Fixed DNS listener address; DNS A answers remain `127.0.0.1` on every platform.
#[cfg(target_os = "linux")]
pub const DNS_LISTEN_ADDRESS: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
#[cfg(target_os = "macos")]
pub const DNS_LISTEN_ADDRESS: Ipv4Addr = Ipv4Addr::LOCALHOST;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ResolverConfig {
    pub port: u16,
}

managed_file_state! {
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    ResolverFileState(port, expected_port, actual_port): u16,
    #[cfg(any(target_os = "macos", all(test, unix)))]
    inspect_resolver_file(ResolverConfig, PV_MARKER, |config: ResolverConfig| config.port)
}

impl ResolverConfig {
    pub const fn new(port: u16) -> Self {
        Self { port }
    }

    #[cfg(unix)]
    pub fn render(&self) -> String {
        format!(
            "{PV_MARKER}\nnameserver {}\nport {}\n",
            Ipv4Addr::LOCALHOST,
            self.port
        )
    }

    #[cfg(unix)]
    pub fn parse(content: &str) -> Option<Self> {
        let mut port = None;
        let mut has_nameserver = false;
        let mut active_line_count = 0;
        let nameserver = format!("nameserver {}", Ipv4Addr::LOCALHOST);

        for line in content.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            active_line_count += 1;

            if line.starts_with("nameserver ") {
                if line != nameserver || has_nameserver {
                    return None;
                }
                has_nameserver = true;
                continue;
            }

            let value = line.strip_prefix("port ")?;

            if port.replace(value.parse::<u16>().ok()?).is_some() {
                return None;
            }
        }

        if active_line_count == 2 && has_nameserver {
            port.map(Self::new)
        } else {
            None
        }
    }
}

/// The system's `.test` resolver configuration: `/etc/resolver/test` on macOS; `pv-dns.service` and
/// the `pv0` link on Linux. Reading it needs no privileges.
pub fn inspect_system_resolver(expected: Option<&ResolverConfig>) -> ResolverFileState {
    #[cfg(windows)]
    return crate::windows::resolver::inspect(expected);
    #[cfg(target_os = "linux")]
    return linux::inspect(expected);
    #[cfg(target_os = "macos")]
    inspect_resolver_file(Utf8Path::new(SYSTEM_RESOLVER_TEST_PATH), expected)
}

/// Points the system's `.test` lookups at PV's resolver on `port`, through the helper.
pub fn apply_system_resolver(port: u16) -> Result<()> {
    #[cfg(windows)]
    return crate::windows::resolver::apply(port);
    #[cfg(unix)]
    crate::PrivilegedHelperClient.apply_dns(&ResolverConfig::new(port))
}

/// Removes PV's `.test` resolver configuration, through the helper.
pub fn remove_system_resolver() -> Result<()> {
    crate::PrivilegedHelperClient.remove_dns()
}

#[cfg(target_os = "macos")]
fn owned_resolver_present(path: &Utf8Path) -> Result<bool> {
    match inspect_resolver_file(path, None) {
        ResolverFileState::Missing { .. } => Ok(false),
        ResolverFileState::Current { .. } | ResolverFileState::Stale { .. } => Ok(true),
        ResolverFileState::Conflict { path } => Err(PlatformError::SystemIntegration(format!(
            "system resolver config is not PV-owned: {path}"
        ))),
        ResolverFileState::Unreadable { path, message } => Err(PlatformError::SystemIntegration(
            format!("system resolver config could not be inspected: {path}: {message}"),
        )),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn apply_resolver_config_privileged(config: &ResolverConfig) -> Result<()> {
    let system_path = Utf8Path::new(SYSTEM_RESOLVER_TEST_PATH);
    owned_resolver_present(system_path)?;
    crate::helper::validate_root_owned_file_if_present(system_path)?;

    let prepared_path = Utf8Path::new("/Library/Application Support/PV/resolver.test");
    crate::helper::write_root_work_file(prepared_path, &config.render())?;
    run_system_command("/bin/mkdir", &["-p", "/etc/resolver"])?;
    run_system_command(
        "/usr/bin/install",
        &[
            "-o",
            "root",
            "-g",
            "wheel",
            "-m",
            "0644",
            prepared_path.as_str(),
            SYSTEM_RESOLVER_TEST_PATH,
        ],
    )?;

    match inspect_resolver_file(system_path, Some(config)) {
        ResolverFileState::Current { .. } => Ok(()),
        state => Err(PlatformError::SystemIntegration(format!(
            "resolver config did not match after helper apply: {state:?}"
        ))),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn remove_resolver_config_privileged() -> Result<()> {
    let system_path = Utf8Path::new(SYSTEM_RESOLVER_TEST_PATH);
    if !owned_resolver_present(system_path)? {
        return Ok(());
    }
    crate::helper::validate_root_owned_file_if_present(system_path)?;
    run_system_command("/bin/rm", &["-f", SYSTEM_RESOLVER_TEST_PATH])
}

#[cfg(all(test, unix))]
mod tests {
    use camino_tempfile::tempdir;

    use super::{ResolverConfig, inspect_resolver_file};

    #[test]
    fn resolver_file_inspection_reports_missing_current_stale_conflict_and_unreadable()
    -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let current_path = tempdir.path().join("current");
        let stale_path = tempdir.path().join("stale");
        let wrong_nameserver_path = tempdir.path().join("wrong-nameserver");
        let mixed_nameservers_path = tempdir.path().join("mixed-nameservers");
        let conflict_path = tempdir.path().join("conflict");
        let unreadable_path = tempdir.path().join("directory");
        let expected = ResolverConfig::new(35353);

        state::fs::write_sensitive_file(&current_path, &expected.render())?;
        state::fs::write_sensitive_file(&stale_path, &ResolverConfig::new(45000).render())?;
        state::fs::write_sensitive_file(
            &wrong_nameserver_path,
            "# Managed by PV\nnameserver 10.0.0.1\nport 35353\n",
        )?;
        state::fs::write_sensitive_file(
            &mixed_nameservers_path,
            "# Managed by PV\nnameserver 127.0.0.1\nnameserver 10.0.0.1\nport 35353\n",
        )?;
        state::fs::write_sensitive_file(&conflict_path, "nameserver 127.0.0.1\nport 35353\n")?;
        state::fs::write_sensitive_file(&unreadable_path.join("child"), "child\n")?;

        let states = [
            tempdir.path().join("missing"),
            current_path,
            stale_path,
            wrong_nameserver_path,
            mixed_nameservers_path,
            conflict_path,
            unreadable_path,
        ]
        .iter()
        .map(|path| {
            format!("{:?}", inspect_resolver_file(path, Some(&expected)))
                .replace(tempdir.path().as_str(), "<tempdir>")
        })
        .collect::<Vec<_>>();

        insta::assert_debug_snapshot!(states);

        Ok(())
    }
}
