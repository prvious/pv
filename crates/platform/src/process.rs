use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};

use crate::PlatformError;

#[cfg(target_os = "macos")]
#[path = "process/macos.rs"]
mod implementation;

#[cfg(target_os = "linux")]
#[path = "process/linux.rs"]
mod implementation;

#[cfg(target_os = "linux")]
pub use implementation::inspect_process_comm;
pub use implementation::{
    ProcessExitWatch, current_boot_session_id, current_boot_time_secs, inspect_process_identity,
    inspect_process_start_identity, process_group_has_live_members, process_is_zombie,
    processes_with_open_file,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessIdentity {
    /// On Linux, the unmodified UTF-8 procfs executable-link spelling. A trailing
    /// ` (deleted)` can be literal or kernel-added; the value need not resolve to
    /// the running image or prove the pathname used at execution.
    pub executable: Utf8PathBuf,
    /// The arguments following `argv[0]`, preserving their original boundaries.
    pub arguments: Vec<String>,
    pub start_identity: ProcessStartIdentity,
}

/// A process birth token, meaningful only together with its [`BootSessionId`].
/// Linux measures it since boot; it is not a portable wall-clock timestamp.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessStartIdentity {
    pub seconds: u64,
    pub microseconds: u64,
}

/// Events observed by [`ProcessExitWatch::try_events`]. Linux observes exits only;
/// exec confirmation belongs to the monitor's gate protocol.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProcessEvents {
    /// The process replaced its program with `exec`. Its pid and birth identity are unchanged.
    pub exec: bool,
    /// The exact status of an exit the watch observed without reaping the process.
    pub exit: Option<std::process::ExitStatus>,
}

/// Identifies one kernel boot, independently of wall-clock changes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct BootSessionId(String);

impl TryFrom<String> for BootSessionId {
    type Error = io::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() != 36
            || !value.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
            || value.bytes().all(|byte| matches!(byte, b'0' | b'-'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid boot session UUID",
            ));
        }
        Ok(Self(value.to_ascii_uppercase()))
    }
}

impl From<BootSessionId> for String {
    fn from(value: BootSessionId) -> Self {
        value.0
    }
}

fn inspection_error(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> PlatformError {
    PlatformError::ProcessIdentityInspection {
        source: source.into(),
    }
}

pub fn exec_replace_with_env(
    program: &Path,
    args: &[String],
    env: &[(OsString, OsString)],
) -> io::Result<ExitCode> {
    let mut command = Command::new(program);
    command.args(args).envs(env.iter().cloned());

    Err(command.exec())
}
