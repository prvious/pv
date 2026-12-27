use std::convert::identity;
use std::path::{Path, PathBuf};

use camino::{Utf8Path, Utf8PathBuf};

use crate::managed_file::managed_file_state;
use crate::{PlatformError, Result};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use self::linux as native;
#[cfg(target_os = "macos")]
use self::macos as native;

use native::PV_MARKER;
pub const DAEMON_REGISTRATION_NAME: &str = if cfg!(target_os = "linux") {
    "systemd user service"
} else {
    "LaunchAgent"
};

pub use native::{
    DAEMON_REGISTRATION_FILE_NAME, DAEMON_REGISTRATION_LABEL, DaemonRegistrationConfig,
    enable as enable_daemon_registration, restart as restart_daemon_registration,
    stop as stop_daemon_registration,
};

#[cfg(target_os = "linux")]
pub(crate) use native::check_user_manager;

managed_file_state! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    DaemonRegistrationFileState(value, expected, actual): DaemonRegistrationConfig,
    inspect_daemon_registration_file(DaemonRegistrationConfig, PV_MARKER, identity)
}

impl DaemonRegistrationFileState {
    /// Whether PV's own registration may hold ports 80 and 443. launchd opens them for a loaded
    /// LaunchAgent that declares them, including one that is stale for another reason.
    pub fn may_hold_low_ports(&self) -> bool {
        match self {
            Self::Current { .. } => true,
            #[cfg(target_os = "macos")]
            Self::Stale { path, .. } => native::declares_sockets(path),
            _ => false,
        }
    }
}

/// The registration file under `home`. On Linux this is the per-user unit directory systemd
/// searches unless its own login environment moves `XDG_CONFIG_HOME`, which a shell profile
/// can't do, so PV doesn't follow the shell's value.
pub fn daemon_registration_path(home: &Path) -> PathBuf {
    let directory = if cfg!(target_os = "linux") {
        ".config/systemd/user"
    } else {
        "Library/LaunchAgents"
    };
    home.join(directory).join(DAEMON_REGISTRATION_FILE_NAME)
}

/// Whether the user's service manager starts the registration at login. launchd loads every
/// LaunchAgent file; systemd also needs the unit's `default.target.wants` link. An inspection
/// error counts as enabled, so doctor never reports a problem it couldn't see.
pub fn daemon_registration_enabled(path: &Utf8Path) -> bool {
    !cfg!(target_os = "linux")
        || path.parent().is_none_or(|directory| {
            state::fs::path_entry_exists(
                &directory
                    .join("default.target.wants")
                    .join(DAEMON_REGISTRATION_FILE_NAME),
            )
            .unwrap_or(true)
        })
}

pub fn write_daemon_registration_file(
    path: &Utf8Path,
    config: &DaemonRegistrationConfig,
) -> Result<()> {
    state::fs::write_sensitive_file(path, &config.render()?).map_err(registration_file_error)
}

pub fn remove_daemon_registration(path: &Utf8Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    return native::remove(path);

    #[cfg(target_os = "macos")]
    delete_registration_file(path)
}

fn delete_registration_file(path: &Utf8Path) -> Result<()> {
    state::fs::remove_file_if_exists(path).map_err(|error| registration_file_error(error.into()))
}

fn registration_file_error(error: state::StateError) -> PlatformError {
    #[cfg(target_os = "linux")]
    return PlatformError::DaemonRegistrationFile(error);

    #[cfg(target_os = "macos")]
    PlatformError::LaunchAgent(error.to_string())
}
