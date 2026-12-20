use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use camino::Utf8Path;
use nix::libc;
use nix::unistd::{Uid, User};
use rustix::fs::{Mode, OFlags, open};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio_util::sync::CancellationToken;

use super::{HookEnvironment, HookError, capture, environment_error};
use crate::CommandGroup;
use crate::clock::{self, Deadline, Limit};

const CLEANUP_TIMEOUT: Limit = Limit::new("hook process-group cleanup", Duration::from_secs(5));
const START_MARKER: &[u8] = b"__PV_HOOK_ENV_START__\0";
const END_MARKER: &[u8] = b"__PV_HOOK_ENV_END__\0";
const CAPTURE_SCRIPT: &str = "cd \"$PV_HOOK_PROJECT\" && printf '__PV_HOOK_ENV_START__\\0' && /usr/bin/env -0 && printf '__PV_HOOK_ENV_END__\\0'";
nix::ioctl_none_bad!(detach_terminal, libc::TIOCNOTTY);

pub fn login_shell() -> Result<PathBuf, HookError> {
    User::from_uid(Uid::current())
        .map_err(|error| environment_error(error.to_string(), &[]))?
        .map(|user| user.shell)
        .ok_or_else(|| environment_error("account record not found", &[]))
}

/// Captures once per run, independently of the shell used to execute commands.
///
/// On the owner's Mac, login-shell capture took 0.16 s and found `pnpm`, `node`, `composer`,
/// and `php`, all missing from the daemon's bare `PATH`.
pub async fn capture_environment(
    shell: &Path,
    home: &Utf8Path,
    project_path: &Utf8Path,
    shutdown: &CancellationToken,
) -> Result<HookEnvironment, HookError> {
    if shutdown.is_cancelled() {
        return Err(HookError::Interrupted);
    }
    let mut command = Command::new(shell);
    command
        .args(["-i", "-l", "-c", CAPTURE_SCRIPT])
        .current_dir(home)
        .env("HOME", home)
        .env("PV_HOOK_PROJECT", project_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    capture(command, shutdown).await
}

fn detach_controlling_terminal(command: &mut Command) {
    // SAFETY: This child-only callback uses only open/ioctl/close and errno access, without
    // allocation or locks. The child is not its session leader, so TIOCNOTTY detaches only it
    // from the inherited terminal; the descriptor remains owned until the ioctl finishes.
    unsafe {
        command.pre_exec(|| {
            let terminal = match open(
                c"/dev/tty",
                OFlags::RDONLY | OFlags::NOCTTY | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(terminal) => terminal,
                Err(rustix::io::Errno::NXIO) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            detach_terminal(terminal.as_raw_fd()).map_err(io::Error::from)?;
            Ok(())
        });
    }
}

// Pipe errors abort capture. A framing error is reported only if the shell exits successfully.
pub(super) async fn read_environment_entries(
    output: &mut (impl AsyncBufRead + Unpin),
) -> io::Result<Result<Vec<u8>, &'static str>> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(START_MARKER) {
        bytes.clear();
        if output.read_until(0, &mut bytes).await? == 0 {
            return Ok(Err("missing start marker"));
        }
    }
    bytes.clear();
    loop {
        let start = bytes.len();
        if output.read_until(0, &mut bytes).await? == 0 {
            return Ok(Err("missing end marker"));
        }
        if &bytes[start..] == END_MARKER {
            bytes.truncate(start);
            return Ok(Ok(bytes));
        }
    }
}

pub(super) fn parse_environment(entries: &[u8]) -> Result<HookEnvironment, &'static str> {
    let mut values = BTreeMap::new();
    for entry in entries
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(separator) = entry.iter().position(|byte| *byte == b'=') else {
            return Err("invalid environment entry");
        };
        let key = &entry[..separator];
        if matches!(
            key,
            b"PWD" | b"OLDPWD" | b"SHLVL" | b"_" | b"PV_HOOK_PROJECT"
        ) {
            continue;
        }
        values.insert(
            OsString::from_vec(key.to_vec()),
            OsString::from_vec(entry[separator + 1..].to_vec()),
        );
    }
    Ok(HookEnvironment { values })
}

pub(super) fn interpreter(script: &str) -> io::Result<Command> {
    let mut command = Command::new(state::HOOK_SHELL);
    command.args(["-c", script]);
    Ok(command)
}

pub(super) struct HookProcess {
    group: CommandGroup,
    child: Child,
}

impl HookProcess {
    pub(super) fn spawn(mut command: Command) -> io::Result<Self> {
        detach_controlling_terminal(&mut command);
        let group = CommandGroup::start()?;
        let child = group.spawn(&mut command)?;
        Ok(Self { group, child })
    }

    pub(super) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub(super) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub(super) async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    pub(super) async fn stop(&mut self) -> io::Result<()> {
        self.group.signal()?;
        // A command can leave its process group, so also stop the direct child.
        self.child.start_kill()?;
        self.child.wait().await?;
        self.group.wait().await?;
        let deadline = Deadline::after(&CLEANUP_TIMEOUT);
        let id = self.group.id().as_raw_nonzero();
        while crate::process_group_has_live_members(id.get().unsigned_abs())
            .map_err(|error| io::Error::other(format!("hook process group {id}: {error}")))?
        {
            if deadline.is_expired() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("hook process group {id} did not exit"),
                ));
            }
            clock::poll(Duration::from_millis(10)).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    #[cfg(target_os = "macos")]
    use std::process::Stdio;
    #[cfg(target_os = "macos")]
    use std::time::Duration;

    #[cfg(target_os = "macos")]
    use anyhow::Context;
    #[cfg(target_os = "macos")]
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[cfg(target_os = "macos")]
    use crate::clock::real;

    #[cfg(target_os = "macos")]
    use super::{Command, HookProcess};
    use super::{HookError, parse_environment};
    use crate::hooks::finish_cleanup;

    #[test]
    fn hook_cleanup_keeps_command_cleanup_and_interruption_outcomes_apart() {
        let cleanup_failure =
            || -> io::Result<()> { Err(io::Error::other("could not stop group")) };
        let command_failure = || -> Result<(), HookError> {
            Err(HookError::CommandFailed {
                command: "exit 7".to_string(),
                status: "exit status: 7".to_string(),
            })
        };
        let outcomes = [
            (
                "cleanup fails after success",
                finish_cleanup(Ok(()), cleanup_failure(), false),
            ),
            (
                "cleanup fails after command failure",
                finish_cleanup(command_failure(), cleanup_failure(), false),
            ),
            (
                "interrupted, cleanup succeeds",
                finish_cleanup(Ok(()), Ok(()), true),
            ),
            (
                "interrupted, cleanup fails",
                finish_cleanup(Ok(()), cleanup_failure(), true),
            ),
        ];
        insta::assert_debug_snapshot!(outcomes);
    }

    #[test]
    fn capture_drops_shell_bookkeeping_without_changing_values() {
        let environment = parse_environment(
            b"PWD=stale\0OLDPWD=stale\0SHLVL=99\0_=shell\0PV_HOOK_PROJECT=temporary\0MULTILINE=first\nsecond=value\0",
        ).unwrap();
        let values = environment.values.into_iter().collect::<Vec<_>>();
        insta::assert_debug_snapshot!(values);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn hook_cleanup_kills_a_direct_child_that_left_the_group() -> anyhow::Result<()> {
        let mut command = Command::new("python3");
        command
            .args([
                "-c",
                "import os,time; os.setsid(); print('ready', flush=True); time.sleep(150)",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut process = HookProcess::spawn(command)?;
        let stdout = process.child.stdout.take().context("child stdout")?;
        let mut ready = String::new();
        real::timeout(
            Duration::from_secs(5),
            BufReader::new(stdout).read_line(&mut ready),
        )
        .await??;
        assert_eq!(ready, "ready\n");
        real::timeout(Duration::from_secs(5), process.stop()).await??;
        Ok(())
    }
}
