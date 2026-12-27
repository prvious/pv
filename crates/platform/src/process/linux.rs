use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

use camino::{Utf8Path, Utf8PathBuf};
use procfs::process::{FDTarget, Process, Stat, all_processes};
use procfs::{ProcError, ProcResult};
use rustix::process::{Pid, PidfdFlags, WaitId, WaitIdOptions, getuid, pidfd_open, waitid};

use super::{BootSessionId, ProcessEvents, ProcessIdentity, ProcessStartIdentity};
use crate::{PlatformError, Result};

const MAX_SNAPSHOT_ATTEMPTS: usize = 5;

pub fn current_boot_session_id() -> Result<BootSessionId> {
    let value = procfs::sys::kernel::random::boot_id()
        .map_err(|source| PlatformError::BootSessionInspection(io::Error::other(source)))?;
    value
        .trim()
        .to_owned()
        .try_into()
        .map_err(PlatformError::BootSessionInspection)
}

/// Wall-clock boot time in Unix seconds, for checking records that lack a kernel boot ID.
pub fn current_boot_time_secs() -> Result<u64> {
    procfs::boot_time_secs()
        .map_err(|source| PlatformError::BootSessionInspection(io::Error::other(source)))
}

/// Observes a child's exit without reaping it. Callers register this descriptor with
/// their event loop and recheck the process birth identity before signalling.
#[derive(Debug)]
pub struct ProcessExitWatch {
    descriptor: OwnedFd,
}

impl ProcessExitWatch {
    pub fn new(pid: u32) -> Result<Self> {
        let pid = native_pid(pid).map_err(inspection_error)?;
        let descriptor = pidfd_open(pid, PidfdFlags::empty()).map_err(inspection_error)?;
        Ok(Self { descriptor })
    }

    /// Reads the held status without consuming it. Only the child's parent can read it.
    pub fn try_events(&mut self) -> Result<ProcessEvents> {
        let Some(status) = waitid(
            WaitId::PidFd(self.descriptor.as_fd()),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .map_err(inspection_error)?
        else {
            return Ok(ProcessEvents::default());
        };
        let raw = if let Some(code) = status.exit_status() {
            code << 8
        } else if let Some(signal) = status.terminating_signal() {
            signal | if status.dumped() { 0x80 } else { 0 }
        } else {
            return Err(inspection_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "exit notification omitted process status",
            )));
        };
        Ok(ProcessEvents {
            exec: false,
            exit: Some(ExitStatus::from_raw(raw)),
        })
    }
}

impl AsFd for ProcessExitWatch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.descriptor.as_fd()
    }
}

impl AsRawFd for ProcessExitWatch {
    fn as_raw_fd(&self) -> RawFd {
        self.as_fd().as_raw_fd()
    }
}

pub fn inspect_process_start_identity(pid: u32) -> Result<Option<ProcessStartIdentity>> {
    let Some(process) = open_process(pid).map_err(inspection_error)? else {
        return Ok(None);
    };
    Ok(live_stat(&process)
        .map_err(inspection_error)?
        .map(|stat| start_identity(&stat)))
}

/// Whether the whole process exited and is waiting to be reaped, or is in Linux's dead state.
/// Returns `false` for a live or absent process.
pub fn process_is_zombie(pid: u32) -> Result<bool> {
    let Some(process) = open_process(pid).map_err(inspection_error)? else {
        return Ok(false);
    };
    Ok(read_stat(&process)
        .map_err(inspection_error)?
        .is_some_and(|stat| stat_is_zombie(&stat)))
}

fn stat_is_zombie(stat: &Stat) -> bool {
    // A zombie leader can still have running workers. Only one retained thread
    // establishes whole-process exit; an incomplete zero count is inconclusive.
    matches!(stat.state, 'Z' | 'X') && stat.num_threads == 1
}

/// Linux's kernel command name, retained for an unreaped process. This is a
/// truncated name, not an executable path or proof of process ownership.
pub fn inspect_process_comm(pid: u32) -> Result<Option<String>> {
    let Some(process) = open_process(pid).map_err(inspection_error)? else {
        return Ok(None);
    };
    Ok(read_stat(&process)
        .map_err(inspection_error)?
        .map(|stat| stat.comm))
}

pub fn inspect_process_identity(pid: u32) -> Result<Option<ProcessIdentity>> {
    inspect_identity(pid).map_err(inspection_error)
}

fn inspect_identity(pid: u32) -> ProcResult<Option<ProcessIdentity>> {
    let Some(process) = open_process(pid)? else {
        return Ok(None);
    };
    for _attempt in 0..MAX_SNAPSHOT_ATTEMPTS {
        let Some(before) = live_stat(&process)? else {
            return Ok(None);
        };
        let observation: ProcResult<_> = (|| {
            let executable = process.exe()?;
            let command_line = process.cmdline();
            Ok((executable, command_line, process.exe()?))
        })();
        let (executable, command_line, confirmed_executable) = match observation {
            Ok(observation) => observation,
            Err(_source) if live_stat(&process)?.is_none() => return Ok(None),
            Err(source) => return Err(source),
        };
        let Some(after) = live_stat(&process)? else {
            return Ok(None);
        };
        // Equal raw links bracket the argument read; same-path or ABA exec and
        // writable argument memory still prevent an atomic image snapshot.
        if before.starttime == after.starttime && executable == confirmed_executable {
            let mut arguments = command_line?.into_iter();
            let argument_zero = arguments
                .next()
                .ok_or_else(|| ProcError::Other(format!("process {pid} has no argument zero")))?;
            let executable = executable.into_os_string().into_string().map_err(|path| {
                ProcError::Other(format!("process executable is not UTF-8: {path:?}"))
            })?;
            return Ok(Some(ProcessIdentity {
                executable: Utf8PathBuf::from(executable),
                argument_zero,
                arguments: arguments.collect(),
                start_identity: start_identity(&before),
            }));
        }
    }
    Err(ProcError::Other(format!(
        "process {pid} identity changed during {MAX_SNAPSHOT_ATTEMPTS} inspections"
    )))
}

/// Whether a process group contains a member that can still run. Inspection failures are
/// errors, not evidence that the group has stopped. A zombie leader can still have live threads.
pub fn process_group_has_live_members(process_group: u32) -> Result<bool> {
    let process_group = native_pid(process_group)
        .map_err(inspection_error)?
        .as_raw_pid();
    // A process can fork and exit during enumeration. Only two complete scans
    // with no live member prove that the group has stopped.
    Ok(
        group_has_live_members(process_group).map_err(inspection_error)?
            || group_has_live_members(process_group).map_err(inspection_error)?,
    )
}

/// This account's processes that have `path` open. It can miss one that is starting or exiting.
pub fn processes_with_open_file(path: &Utf8Path) -> Result<Vec<u32>> {
    // procfs reports resolved paths.
    let path = state::fs::canonicalize(path).map_err(inspection_error)?;
    let mut pids = Vec::new();
    for process in all_processes().map_err(inspection_error)? {
        // Another account's files can't be read, and a process can exit meanwhile.
        if let Ok(process) = process
            && let Ok(mut files) = process.fd()
            && files.any(|file| {
                file.is_ok_and(|file| {
                    matches!(file.target, FDTarget::Path(target) if target == path.as_std_path())
                })
            })
        {
            pids.push(process.pid().unsigned_abs());
        }
    }
    Ok(pids)
}

fn group_has_live_members(process_group: i32) -> ProcResult<bool> {
    for process in all_processes()? {
        let process = match process {
            Ok(process) => process,
            Err(ProcError::NotFound(_)) => continue,
            Err(source) => return Err(source),
        };
        let stat = match process.stat() {
            Ok(stat) => stat,
            Err(ProcError::NotFound(_)) => continue,
            Err(ProcError::PermissionDenied(_)) if process.uid()? != getuid().as_raw() => continue,
            Err(source) => return Err(source),
        };
        if stat.pgrp == process_group && !stat_is_zombie(&stat) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn open_process(pid: u32) -> ProcResult<Option<Process>> {
    match Process::new(native_pid(pid)?.as_raw_pid()) {
        Ok(process) => Ok(Some(process)),
        Err(ProcError::NotFound(_)) => Ok(None),
        Err(source) => Err(source),
    }
}

/// Like macOS, an exited process that its parent has not reaped yet has no live identity.
fn live_stat(process: &Process) -> ProcResult<Option<Stat>> {
    Ok(read_stat(process)?.filter(|stat| !stat_is_zombie(stat)))
}

fn read_stat(process: &Process) -> ProcResult<Option<Stat>> {
    match process.stat() {
        Ok(stat) => Ok(Some(stat)),
        Err(ProcError::NotFound(_)) => Ok(None),
        Err(source) => Err(source),
    }
}

fn native_pid(pid: u32) -> ProcResult<Pid> {
    i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| ProcError::Other(format!("invalid process id {pid}")))
}

fn start_identity(stat: &Stat) -> ProcessStartIdentity {
    let ticks_per_second = procfs::ticks_per_second();
    ProcessStartIdentity {
        seconds: stat.starttime / ticks_per_second,
        microseconds: (stat.starttime % ticks_per_second) * 1_000_000 / ticks_per_second,
    }
}

fn inspection_error(source: impl std::error::Error + Send + Sync + 'static) -> PlatformError {
    PlatformError::ProcessIdentityInspection {
        source: Box::new(source),
    }
}
