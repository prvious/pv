use std::ffi::OsString;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::ptr;
use std::time::Duration;

use camino::Utf8PathBuf;
use rustix::process::{Signal, getpid, kill_process};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::clock;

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
};

/// A command started by `nohup` inherits an ignored SIGHUP. Registering a
/// handler for that signal would undo the caller's choice.
pub fn ignores_hangup() -> io::Result<bool> {
    let mut action = MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: A null second argument only queries the disposition. The third
    // points to writable storage for one sigaction, initialized on success.
    if unsafe { libc::sigaction(libc::SIGHUP, ptr::null(), action.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: sigaction succeeded and initialized the returned disposition.
    Ok(unsafe { action.assume_init() }.sa_sigaction == libc::SIG_IGN)
}

/// Wake a synchronous terminal read when the caller's signal handler has
/// requested cancellation. Run only with a SIGINT handler installed, and
/// abort this task as soon as the prompt ends.
pub async fn interrupt_prompt_on_cancel(mut cancel: watch::Receiver<bool>) {
    if cancel.wait_for(|cancelled| *cancelled).await.is_err() {
        return;
    }
    // The original signal may have reached a worker or arrived between
    // drawing the prompt and entering poll/select. A blocked console read
    // treats EINTR as Ctrl-C and restores the terminal before returning.
    loop {
        clock::poll(Duration::from_millis(50)).await;
        if kill_process(getpid(), Signal::INT).is_err() {
            return;
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessIdentity {
    /// On Linux, the unmodified UTF-8 procfs executable-link spelling. A trailing
    /// ` (deleted)` can be literal or kernel-added; the value need not resolve to
    /// the running image or prove the pathname used at execution.
    pub executable: Utf8PathBuf,
    pub argument_zero: String,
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

pub fn exec_replace(program: &Path, args: &[String]) -> io::Result<ExitCode> {
    exec_replace_with_env(program, args, &[])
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
