//! Ties each fake's lifetime to the test process that installed it.
//!
//! The test process owns a pipe. The write end is close-on-exec, so it never leaves the test
//! process. The read end is inherited by everything the test spawns, including runtimes the
//! daemon supervisor starts. A fake blocks reading it, and the read returns end-of-file only once
//! every write end is closed. A test can drop a private lifeline to crash a single runtime.
//! Exiting for any reason, SIGKILL included, closes every lifeline.

use std::io;
use std::os::fd::OwnedFd;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, ensure};
use platform::clock::{self, real};
use rustix::io::{FdFlags, fcntl_dupfd_cloexec, fcntl_setfd};
use rustix::process::{Signal, getpgrp, getpid, kill_process, kill_process_group};

use crate::events::{EventKind, EventLog};

/// An inheritable pipe shared by the fakes that should stop together.
pub struct Lifeline {
    pub read: OwnedFd,
    pub write: OwnedFd,
}

pub(crate) fn shared() -> Result<&'static Lifeline> {
    static SHARED: LazyLock<rustix::io::Result<Lifeline>> = LazyLock::new(Lifeline::new);
    Ok(SHARED.as_ref().map_err(|error| *error)?)
}

impl Lifeline {
    pub fn new() -> rustix::io::Result<Self> {
        let (read, write) = rustix::pipe::pipe()?;
        // ponytail: macOS has no pipe2, so close-on-exec lands one syscall late. A process spawned in
        // that instant would hold the pipe open and keep fakes alive. If a leak is ever traced here,
        // switch to a per-install named FIFO that the test opens with O_CLOEXEC and fakes open by path.
        fcntl_setfd(&write, FdFlags::CLOEXEC)?;
        // The Gateway's monitor maps its listeners to descriptors 3 and 4, which would replace a read
        // end that `pipe` put there, so the inherited read end lives at 10 or above.
        let read = {
            let moved = fcntl_dupfd_cloexec(&read, 10)?;
            fcntl_setfd(&moved, FdFlags::empty())?;
            moved
        };
        Ok(Self { read, write })
    }

    /// Crash the fake, leaving the monitor and its recovery records alone.
    pub async fn close_and_wait(self, pid: u32) -> Result<()> {
        drop(self);
        let deadline = real::now() + Duration::from_secs(5);
        while platform::process_group_has_live_members(pid)? {
            ensure!(
                real::now() < deadline,
                "fake process group {pid} did not exit"
            );
            clock::poll(Duration::from_millis(10)).await;
        }
        Ok(())
    }
}

/// Watches the inherited pipe `fd` in the background, recording `fired` once every write end is
/// closed. A lost test process kills the fake; a descendant whose parent fake is gone exits 0, as
/// a worker does when its master exits, so its status is the same whether the group's SIGTERM or
/// the closed pipe reaches it first. Returns whether it is armed.
pub(crate) fn arm(fd: i32, events: EventLog, fired: EventKind) -> bool {
    let Ok(mut pipe) = state::fs::open_inherited_pipe(fd) else {
        // Nothing to watch, e.g. a fake started by hand; it must not treat this as parent loss.
        return false;
    };

    tokio::task::spawn_blocking(move || {
        // Returns once every write end is closed: the process holding it is gone.
        let _read_result = io::copy(&mut pipe, &mut io::sink());
        let parent_exited = fired == EventKind::ParentExited;
        let _record_result = events.record(fired);
        if parent_exited {
            std::process::exit(0);
        }
        terminate();
    });

    true
}

fn terminate() {
    let pid = getpid();
    // A supervised runtime leads its own process group, so take the whole group down, as the
    // daemon's config validation anchor does. A fake started directly by a test is in the test's
    // group and only kills itself.
    if getpgrp() == pid {
        let _group_result = kill_process_group(pid, Signal::KILL);
    }
    let _process_result = kill_process(pid, Signal::KILL);
}
