//! Process groups for short-lived commands whose descendants must stop with them.

use std::io;
use std::process::Stdio;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process::{Child, Command};

/// An unreaped group leader keeps the group ID reserved even if the command exits first.
/// Losing the owner's pipe also kills the group if PV exits without running destructors.
pub struct CommandGroup {
    anchor: Child,
    id: Pid,
    signalled: bool,
}

impl CommandGroup {
    #[expect(
        clippy::disallowed_methods,
        reason = "the group owns its anchor until all members stop"
    )]
    pub fn start() -> io::Result<Self> {
        let anchor = Command::new("/bin/sh")
            .args(["-c", "while IFS= read -r _line; do :; done\nkill -KILL 0\n"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let id = anchor
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("process-group anchor has no process ID"))?;
        Ok(Self {
            anchor,
            id,
            signalled: false,
        })
    }

    pub fn id(&self) -> Pid {
        self.id
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "every child joins the anchored process group"
    )]
    pub fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        assert!(!self.signalled, "cannot join a stopped process group");
        command
            .process_group(self.id.as_raw_pid())
            .kill_on_drop(true)
            .spawn()
    }

    /// Signal only while we own the group. Never signal its numerical ID after reaping.
    pub fn signal(&mut self) -> io::Result<()> {
        if !self.signalled {
            match kill_process_group(self.id, Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(rustix::io::Errno::PERM)
                    if !crate::process_group_has_live_members(
                        self.id.as_raw_pid().unsigned_abs(),
                    )
                    .map_err(io::Error::other)? => {}
                Err(error) => return Err(error.into()),
            }
            self.signalled = true;
        }
        Ok(())
    }

    /// Stop the group and reap the anchor. The caller owns and reaps its direct child.
    pub async fn wait(&mut self) -> io::Result<()> {
        self.signal()?;
        self.anchor.wait().await?;
        Ok(())
    }

    /// The nonblocking counterpart to [`CommandGroup::wait`].
    pub fn try_wait(&mut self) -> io::Result<bool> {
        self.signal()?;
        Ok(self.anchor.try_wait()?.is_some())
    }
}

impl Drop for CommandGroup {
    fn drop(&mut self) {
        let _signal_result = self.signal();
        self.anchor.stdin.take();
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, CommandGroup, Stdio};
    use crate::clock::{self, real};
    use anyhow::{Context, Result};
    use camino_tempfile::tempdir;
    use std::time::Duration;

    #[tokio::test]
    async fn owner_pipe_closure_stops_the_command_and_its_descendants() -> Result<()> {
        let directory = tempdir()?;
        let mut group = CommandGroup::start()?;
        let mut child = group.spawn(Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 150 & descendant=$!; printf '%s' \"$descendant\" > pid.tmp; mv pid.tmp pid; wait \"$descendant\""])
            .current_dir(directory.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()))?;
        real::timeout(Duration::from_secs(5), async {
            while !state::fs::path_entry_exists(&directory.path().join("pid"))? {
                clock::poll(Duration::from_millis(10)).await;
            }
            drop(group.anchor.stdin.take().context("owner pipe")?);
            assert!(!child.wait().await?.success());
            // Prove the fallback worked before parent cleanup can signal anything.
            while crate::process_group_has_live_members(group.id().as_raw_pid().unsigned_abs())? {
                clock::poll(Duration::from_millis(10)).await;
            }
            group.wait().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("owner pipe did not stop the command group")??;
        Ok(())
    }
}
