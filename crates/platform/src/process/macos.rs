use std::ffi::{CString, c_char, c_int, c_void};
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::ptr;
use std::str;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use nix::errno::Errno;
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use thiserror::Error;

use super::{
    BootSessionId, ProcessEvents, ProcessIdentity, ProcessStartIdentity, inspection_error,
};
use crate::{PlatformError, Result, clock};

const MAX_SNAPSHOT_ATTEMPTS: usize = 5;
const MICROSECONDS_PER_SECOND: u64 = 1_000_000;
const SNAPSHOT_RETRY_DELAY: Duration = Duration::from_millis(1);
/// `PROC_ALL_PIDS` from `<sys/proc_info.h>`.
const PROC_ALL_PIDS: u32 = 1;

// From `<libproc.h>`. The `libc` crate doesn't declare it.
unsafe extern "C" {
    fn proc_listpidspath(
        kind: u32,
        kind_info: u32,
        path: *const c_char,
        path_flags: u32,
        buffer: *mut c_void,
        buffer_size: c_int,
    ) -> c_int;
}

pub fn current_boot_session_id() -> Result<BootSessionId> {
    read_boot_session_id().map_err(PlatformError::BootSessionInspection)
}

/// Wall-clock boot time in Unix seconds, for checking records that lack a kernel boot ID.
pub fn current_boot_time_secs() -> Result<u64> {
    let mut boot_time = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut length = mem::size_of_val(&boot_time);
    // SAFETY: kern.boottime is a read-only key returning a timeval. The pointer and
    // length describe the writable timeval above, with no buffer for a new value.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut boot_time).cast(),
            &mut length,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return Err(PlatformError::BootSessionInspection(
            io::Error::last_os_error(),
        ));
    }
    if length != mem::size_of_val(&boot_time) || boot_time.tv_sec <= 0 {
        return Err(PlatformError::BootSessionInspection(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid kernel boot time",
        )));
    }
    u64::try_from(boot_time.tv_sec)
        .map_err(|source| PlatformError::BootSessionInspection(io::Error::other(source)))
}

fn read_boot_session_id() -> io::Result<BootSessionId> {
    let mut buffer = [0_u8; 37];
    let mut length = buffer.len();
    // SAFETY: The name is a NUL-terminated read-only sysctl key. The buffer and
    // length point to valid writable storage. Null/zero new-value arguments
    // ensure that this query cannot change kernel state.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut length,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    if length != buffer.len() || buffer[36] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid boot session UUID length",
        ));
    }
    str::from_utf8(&buffer[..36])
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        .to_owned()
        .try_into()
}

/// Observes a future exit without reaping the process. Register before signalling,
/// then recheck the process birth identity: registration alone does not prove ownership.
#[derive(Debug)]
pub struct ProcessExitWatch {
    queue: Kqueue,
    pid: u32,
}

impl ProcessExitWatch {
    /// Watches `pid`'s exec as well as its exit, for a child that cannot exec until the watch
    /// exists. Events accumulate until [`ProcessExitWatch::try_events`] collects them, and the
    /// watch's descriptor becomes readable while any are pending.
    pub fn new(pid: u32) -> Result<Self> {
        if pid == 0 || i32::try_from(pid).is_err() {
            return Err(inspection_error(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid process id",
            )));
        }
        let queue = Kqueue::new().map_err(inspection_error)?;
        let change = process_event(
            pid,
            EvFlags::EV_ADD | EvFlags::EV_CLEAR,
            FilterFlag::NOTE_EXEC | FilterFlag::NOTE_EXIT | FilterFlag::NOTE_EXITSTATUS,
        );
        queue
            .kevent(&[change], &mut [], Some(zero_timeout()))
            .map_err(inspection_error)?;
        Ok(Self { queue, pid })
    }

    /// Collects pending events without reaping the process.
    pub fn try_events(&mut self) -> Result<ProcessEvents> {
        let mut events = [process_event(
            self.pid,
            EvFlags::empty(),
            FilterFlag::empty(),
        )];
        let count = self
            .queue
            .kevent(&[], &mut events, Some(zero_timeout()))
            .map_err(inspection_error)?;
        if count == 0 {
            return Ok(ProcessEvents::default());
        }
        let event = events[0];
        let data = i32::try_from(event.data()).map_err(inspection_error)?;
        if event.flags().contains(EvFlags::EV_ERROR) {
            return Err(inspection_error(io::Error::from_raw_os_error(data)));
        }
        let flags = event.fflags();
        let exit = if flags.contains(FilterFlag::NOTE_EXIT) {
            if !flags.contains(FilterFlag::NOTE_EXITSTATUS) {
                return Err(inspection_error(io::Error::other(
                    "exit event omitted process status",
                )));
            }
            Some(ExitStatus::from_raw(data))
        } else {
            None
        };
        Ok(ProcessEvents {
            exec: flags.contains(FilterFlag::NOTE_EXEC),
            exit,
        })
    }
}

impl AsRawFd for ProcessExitWatch {
    fn as_raw_fd(&self) -> RawFd {
        self.queue.as_fd().as_raw_fd()
    }
}

fn process_event(pid: u32, flags: EvFlags, filter_flags: FilterFlag) -> KEvent {
    KEvent::new(
        pid as usize,
        EventFilter::EVFILT_PROC,
        flags,
        filter_flags,
        0,
        0,
    )
}

const fn zero_timeout() -> libc::timespec {
    libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    }
}

#[derive(Debug, Error)]
#[error("{context}: {source}")]
struct InspectionError<E> {
    context: String,
    source: E,
}

fn native_pid(pid: u32) -> Result<libc::pid_t> {
    i32::try_from(pid).map_err(|_| {
        inspection_error(format!(
            "process id {pid} exceeds the macOS process id range"
        ))
    })
}

/// Whether a process group contains a member that can still run. Inspection failures are
/// errors, not evidence that the group has stopped. A zombie leader can still have live threads.
pub fn process_group_has_live_members(process_group: u32) -> Result<bool> {
    let native_group = native_pid(process_group)?;
    if native_group == 0 {
        return Err(inspection_error(
            "process id 0 exceeds the macOS process id range",
        ));
    }
    let mut members = vec![0_i32; 64];
    let mut previous_zombies = None;
    for _attempt in 0..MAX_SNAPSHOT_ATTEMPTS {
        let buffer_size =
            i32::try_from(mem::size_of_val(members.as_slice())).map_err(inspection_error)?;
        // libproc maps errors to zero as well as using zero for an empty group.
        // Clear errno so an empty successful snapshot does not reuse an earlier error.
        Errno::clear();
        // SAFETY: `members` is initialized writable storage for `buffer_size` bytes.
        // The positive group id selects only that process group. The count is checked
        // against the buffer capacity before any returned elements are inspected.
        let count = unsafe {
            libc::proc_listpgrppids(native_group, members.as_mut_ptr().cast(), buffer_size)
        };
        let source = io::Error::last_os_error();
        if count < 0 || (count == 0 && source.raw_os_error() != Some(0)) {
            return Err(inspection_error(InspectionError {
                context: format!("could not inspect process group {process_group}"),
                source,
            }));
        }
        let count = count as usize;
        if count >= members.len() {
            members.resize(members.len() * 2, 0);
            continue;
        }
        if count == 0 {
            return Ok(false);
        }
        let mut zombies = Vec::new();
        let mut stable = true;
        for member in &members[..count] {
            match process_bsdinfo(*member, 1)? {
                Some(info) if info.pbi_pgid == process_group => {
                    if info.pbi_status != libc::SZOMB {
                        return Ok(true);
                    }
                    zombies.push((*member, info.pbi_start_tvsec, info.pbi_start_tvusec));
                }
                _ => stable = false,
            }
        }
        zombies.sort_unstable();
        if stable && previous_zombies.as_ref() == Some(&zombies) {
            return Ok(false);
        }
        // A member can fork then exit between enumeration and inspection. A fresh
        // snapshot must be empty or contain the same already-dead identities.
        previous_zombies = stable.then_some(zombies);
    }
    Err(inspection_error(format!(
        "process group {process_group} did not fit a complete bounded snapshot"
    )))
}

/// This account's processes that have `path` open. It can miss one that is starting or exiting.
pub fn processes_with_open_file(path: &Utf8Path) -> Result<Vec<u32>> {
    let search_error = |source| {
        inspection_error(InspectionError {
            context: format!("could not find the processes that have {path} open"),
            source,
        })
    };
    let native_path =
        CString::new(path.as_str()).map_err(|error| search_error(io::Error::other(error)))?;
    let mut pids = vec![0_i32; 64];
    loop {
        let buffer_size = c_int::try_from(mem::size_of_val(pids.as_slice()))
            .map_err(|error| search_error(io::Error::other(error)))?;
        // SAFETY: `native_path` is NUL-terminated and outlives the call, and `pids` is initialized
        // writable storage for `buffer_size` bytes. The returned byte count is checked against
        // the buffer before any element is used.
        let written = unsafe {
            proc_listpidspath(
                PROC_ALL_PIDS,
                0,
                native_path.as_ptr(),
                0,
                pids.as_mut_ptr().cast(),
                buffer_size,
            )
        };
        let written = usize::try_from(written)
            .map_err(|_negative| search_error(io::Error::last_os_error()))?;
        let count = written / mem::size_of::<libc::pid_t>();
        if count < pids.len() {
            pids.truncate(count);
            return Ok(pids.into_iter().map(i32::unsigned_abs).collect());
        }
        // A full buffer may have left some out.
        pids.resize(pids.len() * 2, 0);
    }
}

pub fn inspect_process_identity(pid: u32) -> Result<Option<ProcessIdentity>> {
    let native_pid = native_pid(pid)?;
    for _attempt in 1..=MAX_SNAPSHOT_ATTEMPTS {
        let Some(start_identity) = process_start_identity(native_pid)? else {
            return Ok(None);
        };
        let Some((executable, arguments)) = process_arguments(native_pid)? else {
            return Ok(None);
        };
        let Some(confirmed_start_identity) = process_start_identity(native_pid)? else {
            return Ok(None);
        };

        if start_identity == confirmed_start_identity {
            return Ok(Some(ProcessIdentity {
                executable,
                arguments,
                start_identity,
            }));
        }
    }

    Err(inspection_error(format!(
        "process identity changed during {MAX_SNAPSHOT_ATTEMPTS} consecutive reads for pid {pid}"
    )))
}

pub fn inspect_process_start_identity(pid: u32) -> Result<Option<ProcessStartIdentity>> {
    process_start_identity(native_pid(pid)?)
}

/// Whether the whole process exited and is waiting to be reaped.
/// Returns `false` for a live or absent process.
pub fn process_is_zombie(pid: u32) -> Result<bool> {
    // Argument 1 also includes processes that have exited but haven't been reaped.
    let process_info = process_bsdinfo(native_pid(pid)?, 1)?;
    Ok(process_info.is_some_and(|process_info| process_info.pbi_status == libc::SZOMB))
}

fn process_start_identity(pid: libc::pid_t) -> Result<Option<ProcessStartIdentity>> {
    let Some(process_info) = process_bsdinfo(pid, 0)? else {
        return Ok(None);
    };
    let seconds = process_info.pbi_start_tvsec;
    let microseconds = process_info.pbi_start_tvusec;
    if seconds == 0 || microseconds >= MICROSECONDS_PER_SECOND {
        return Err(inspection_error(format!(
            "macOS returned invalid process-start identity {seconds} seconds and {microseconds} microseconds"
        )));
    }

    Ok(Some(ProcessStartIdentity {
        seconds,
        microseconds,
    }))
}

/// The process's BSD info, or `None` when macOS finds no such process. `argument` is
/// `PROC_PIDTBSDINFO`'s lookup argument.
fn process_bsdinfo(pid: libc::pid_t, argument: u64) -> Result<Option<libc::proc_bsdinfo>> {
    let buffer_size =
        i32::try_from(mem::size_of::<libc::proc_bsdinfo>()).map_err(inspection_error)?;
    let mut process_info = MaybeUninit::<libc::proc_bsdinfo>::uninit();

    // SAFETY: `process_info` points to uninitialized storage large enough for one
    // `proc_bsdinfo`, and `buffer_size` describes that exact writable region.
    // The value is read only after macOS reports that it initialized every byte.
    let actual = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            argument,
            process_info.as_mut_ptr().cast(),
            buffer_size,
        )
    };

    if actual <= 0 {
        let source = io::Error::last_os_error();
        if process_not_found(&source) {
            return Ok(None);
        }

        return Err(inspection_error(InspectionError {
            context: format!("could not read macOS process information for pid {pid}"),
            source,
        }));
    }
    if actual != buffer_size {
        return Err(inspection_error(format!(
            "macOS returned {actual} process information bytes; expected {buffer_size}"
        )));
    }

    // SAFETY: `proc_pidinfo` returned the exact `proc_bsdinfo` byte size above,
    // proving that macOS initialized the complete value.
    let process_info = unsafe { process_info.assume_init() };
    let expected_pid = u32::try_from(pid).map_err(|_| {
        inspection_error(format!(
            "native process id {pid} cannot be represented as an unsigned process id"
        ))
    })?;
    if process_info.pbi_pid != expected_pid {
        return Err(inspection_error(format!(
            "macOS returned process id {} while inspecting pid {expected_pid}",
            process_info.pbi_pid
        )));
    }

    Ok(Some(process_info))
}

fn process_arguments(pid: libc::pid_t) -> Result<Option<(Utf8PathBuf, Vec<String>)>> {
    let read = || {
        let capacity =
            query_process_arguments(pid, None).map_err(|source| ("query argument size", source))?;
        let mut buffer = vec![0; capacity];
        let actual = query_process_arguments(pid, Some(&mut buffer))
            .map_err(|source| ("read arguments", source))?;
        Ok((buffer, actual))
    };
    for attempt in 1..=MAX_SNAPSHOT_ATTEMPTS {
        match read() {
            Ok((buffer, actual)) => {
                let bytes = buffer.get(..actual).ok_or_else(|| {
                    inspection_error(format!(
                        "macOS returned {actual} argument bytes for a {}-byte buffer",
                        buffer.len()
                    ))
                })?;
                return parse_process_arguments(bytes).map(Some);
            }
            Err((_, source)) if process_not_found(&source) => return Ok(None),
            Err((_, source)) if argument_query_is_retryable(&source, attempt) => {
                clock::poll_blocking(SNAPSHOT_RETRY_DELAY);
            }
            Err((_, source)) if argument_query_is_unavailable(&source) => return Ok(None),
            Err((operation, source)) => {
                return Err(inspection_error(InspectionError {
                    context: format!("could not {operation} for pid {pid}"),
                    source,
                }));
            }
        }
    }

    Err(inspection_error(format!(
        "macOS process arguments changed during {MAX_SNAPSHOT_ATTEMPTS} consecutive reads for pid {pid}"
    )))
}

fn query_process_arguments(pid: libc::pid_t, buffer: Option<&mut [u8]>) -> io::Result<usize> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut length = buffer.as_ref().map_or(0, |bytes| bytes.len());
    let pointer = buffer.map_or(ptr::null_mut(), |bytes| bytes.as_mut_ptr().cast());

    // SAFETY: `mib` contains the documented read-only KERN_PROCARGS2 query,
    // `length` points to valid writable storage, and `pointer` is either null for
    // the size query or covers `length` writable bytes for the data query. Both
    // new-value arguments are null/zero because this query does not mutate state.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            pointer,
            &mut length,
            ptr::null_mut(),
            0,
        )
    };

    if status == 0 {
        Ok(length)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn parse_process_arguments(buffer: &[u8]) -> Result<(Utf8PathBuf, Vec<String>)> {
    let Some((argument_count_bytes, encoded)) = buffer.split_first_chunk() else {
        return Err(inspection_error(format!(
            "process argument buffer is too short: expected at least {}, received {}",
            mem::size_of::<libc::c_int>(),
            buffer.len()
        )));
    };
    let argument_count = libc::c_int::from_ne_bytes(*argument_count_bytes);
    if argument_count <= 0 {
        return Err(inspection_error(format!(
            "process argument buffer reported invalid argument count {argument_count}"
        )));
    }

    let Some(executable_end) = encoded.iter().position(|byte| *byte == 0) else {
        return Err(inspection_error(
            "process argument buffer is missing the executable path terminator",
        ));
    };
    if executable_end == 0 {
        return Err(inspection_error(
            "process argument buffer contains an empty executable path",
        ));
    }
    let executable = str::from_utf8(&encoded[..executable_end]).map_err(|source| {
        inspection_error(InspectionError {
            context: "process executable path is not valid UTF-8".to_owned(),
            source,
        })
    })?;
    let mut encoded_arguments = &encoded[executable_end + 1..];
    while encoded_arguments.first() == Some(&0) {
        encoded_arguments = &encoded_arguments[1..];
    }

    let mut arguments = Vec::with_capacity(argument_count as usize - 1);
    for index in 0..argument_count {
        let Some(argument_end) = encoded_arguments.iter().position(|byte| *byte == 0) else {
            return Err(inspection_error(format!(
                "process argument {index} is missing its terminator"
            )));
        };
        let argument = str::from_utf8(&encoded_arguments[..argument_end]).map_err(|source| {
            inspection_error(InspectionError {
                context: format!("process argument {index} is not valid UTF-8"),
                source,
            })
        })?;
        if index > 0 {
            arguments.push(argument.to_string());
        }
        encoded_arguments = &encoded_arguments[argument_end + 1..];
    }

    Ok((Utf8PathBuf::from(executable), arguments))
}

fn process_not_found(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

fn argument_query_is_unavailable(error: &io::Error) -> bool {
    // KERN_PROCARGS2 can transiently report EINVAL while a live process changes state.
    error.raw_os_error() == Some(libc::EINVAL)
}

fn argument_query_is_transient(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EIO) | Some(libc::ENOMEM))
}

fn argument_query_is_retryable(error: &io::Error, attempt: usize) -> bool {
    argument_query_is_transient(error)
        || (argument_query_is_unavailable(error) && attempt < MAX_SNAPSHOT_ATTEMPTS)
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{
        MAX_SNAPSHOT_ATTEMPTS, argument_query_is_retryable, argument_query_is_unavailable,
    };

    #[test]
    fn argument_query_einval_is_retried_before_identity_becomes_unavailable() {
        let error = io::Error::from_raw_os_error(libc::EINVAL);

        assert!(argument_query_is_retryable(&error, 1));
        assert!(!argument_query_is_retryable(&error, MAX_SNAPSHOT_ATTEMPTS));
        assert!(argument_query_is_unavailable(&error));
        assert!(!argument_query_is_unavailable(
            &io::Error::from_raw_os_error(libc::EACCES)
        ));
    }
}
