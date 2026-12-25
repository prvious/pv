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

use super::{BootSessionId, ProcessEvents, ProcessIdentity, ProcessStartIdentity};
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
            return Err(exit_watch_error(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid process id",
            )));
        }
        let queue = Kqueue::new().map_err(exit_watch_error)?;
        let change = process_event(
            pid,
            EvFlags::EV_ADD | EvFlags::EV_CLEAR,
            FilterFlag::NOTE_EXEC | FilterFlag::NOTE_EXIT | FilterFlag::NOTE_EXITSTATUS,
        );
        queue
            .kevent(&[change], &mut [], Some(zero_timeout()))
            .map_err(exit_watch_error)?;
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
            .map_err(exit_watch_error)?;
        if count == 0 {
            return Ok(ProcessEvents::default());
        }
        let event = events[0];
        let data = i32::try_from(event.data()).map_err(exit_watch_error)?;
        if event.flags().contains(EvFlags::EV_ERROR) {
            return Err(exit_watch_error(io::Error::from_raw_os_error(data)));
        }
        let flags = event.fflags();
        let exit = if flags.contains(FilterFlag::NOTE_EXIT) {
            if !flags.contains(FilterFlag::NOTE_EXITSTATUS) {
                return Err(exit_watch_error(io::Error::other(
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

fn exit_watch_error(source: impl std::error::Error + Send + Sync + 'static) -> PlatformError {
    PlatformError::ProcessIdentityInspection {
        source: Box::new(source),
    }
}

/// Whether a process group contains a member that can still run. Inspection failures are
/// errors, not evidence that the group has stopped. A zombie leader can still have live threads.
pub fn process_group_has_live_members(process_group: u32) -> Result<bool> {
    inspect_group_members(process_group).map_err(|source| {
        PlatformError::ProcessIdentityInspection {
            source: Box::new(source),
        }
    })
}

fn inspect_group_members(process_group: u32) -> InspectionResult<bool> {
    let native_group = i32::try_from(process_group)
        .ok()
        .filter(|process_group| *process_group > 0)
        .ok_or(InspectionError::InvalidPid { pid: process_group })?;
    let mut members = vec![0_i32; 64];
    let mut previous_zombies = None;
    for _attempt in 0..MAX_SNAPSHOT_ATTEMPTS {
        let buffer_size =
            i32::try_from(members.len() * mem::size_of::<libc::pid_t>()).map_err(|_source| {
                InspectionError::ProcessInfoTooLarge {
                    size: members.len(),
                }
            })?;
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
            return Err(InspectionError::GroupEnumeration {
                process_group,
                source,
            });
        }
        let count = usize::try_from(count)
            .map_err(|_source| InspectionError::GroupSnapshotIncomplete { process_group })?;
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
    Err(InspectionError::GroupSnapshotIncomplete { process_group })
}

/// This account's processes that have `path` open. It can miss one that is starting or exiting.
pub fn processes_with_open_file(path: &Utf8Path) -> Result<Vec<u32>> {
    let search_error = |source| PlatformError::ProcessIdentityInspection {
        source: Box::new(InspectionError::OpenFileSearch {
            path: path.to_owned(),
            source,
        }),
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
    inspect_process_identity_inner(pid).map_err(|source| PlatformError::ProcessIdentityInspection {
        source: Box::new(source),
    })
}

pub fn inspect_process_start_identity(pid: u32) -> Result<Option<ProcessStartIdentity>> {
    let native_pid =
        i32::try_from(pid).map_err(|_source| PlatformError::ProcessIdentityInspection {
            source: Box::new(InspectionError::InvalidPid { pid }),
        })?;
    process_start_identity(native_pid).map_err(|source| PlatformError::ProcessIdentityInspection {
        source: Box::new(source),
    })
}

fn inspect_process_identity_inner(pid: u32) -> InspectionResult<Option<ProcessIdentity>> {
    let native_pid = i32::try_from(pid).map_err(|_source| InspectionError::InvalidPid { pid })?;

    for _attempt in 1..=MAX_SNAPSHOT_ATTEMPTS {
        let Some(start_identity) = process_start_identity(native_pid)? else {
            return Ok(None);
        };
        let Some((executable, argument_zero, arguments)) = process_arguments(native_pid)? else {
            return Ok(None);
        };
        let Some(confirmed_start_identity) = process_start_identity(native_pid)? else {
            return Ok(None);
        };

        if start_identity == confirmed_start_identity {
            return Ok(Some(ProcessIdentity {
                executable,
                argument_zero,
                arguments,
                start_identity,
            }));
        }
    }

    Err(InspectionError::UnstableIdentity {
        pid,
        attempts: MAX_SNAPSHOT_ATTEMPTS,
    })
}

/// Whether the whole process exited and is waiting to be reaped, or is in Linux's dead state.
/// Returns `false` for a live or absent process.
pub fn process_is_zombie(pid: u32) -> Result<bool> {
    let native_pid =
        i32::try_from(pid).map_err(|_source| PlatformError::ProcessIdentityInspection {
            source: Box::new(InspectionError::InvalidPid { pid }),
        })?;
    // Argument 1 asks macOS to look among processes that have exited but not been reaped too.
    let process_info = process_bsdinfo(native_pid, 1).map_err(|source| {
        PlatformError::ProcessIdentityInspection {
            source: Box::new(source),
        }
    })?;

    Ok(process_info.is_some_and(|process_info| process_info.pbi_status == libc::SZOMB))
}

fn process_start_identity(pid: libc::pid_t) -> InspectionResult<Option<ProcessStartIdentity>> {
    let Some(process_info) = process_bsdinfo(pid, 0)? else {
        return Ok(None);
    };
    if process_info.pbi_start_tvsec == 0 || process_info.pbi_start_tvusec >= MICROSECONDS_PER_SECOND
    {
        return Err(InspectionError::InvalidStartIdentity {
            seconds: process_info.pbi_start_tvsec,
            microseconds: process_info.pbi_start_tvusec,
        });
    }

    Ok(Some(ProcessStartIdentity {
        seconds: process_info.pbi_start_tvsec,
        microseconds: process_info.pbi_start_tvusec,
    }))
}

/// The process's BSD info, or `None` when macOS finds no such process. `argument` is
/// `PROC_PIDTBSDINFO`'s lookup argument.
fn process_bsdinfo(
    pid: libc::pid_t,
    argument: u64,
) -> InspectionResult<Option<libc::proc_bsdinfo>> {
    let expected = mem::size_of::<libc::proc_bsdinfo>();
    let buffer_size = i32::try_from(expected)
        .map_err(|_source| InspectionError::ProcessInfoTooLarge { size: expected })?;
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

        return Err(InspectionError::ProcessInfo { pid, source });
    }
    let actual = usize::try_from(actual)
        .map_err(|_source| InspectionError::InvalidProcessInfoSize { expected, actual })?;
    if actual != expected {
        return Err(InspectionError::IncompleteProcessInfo { expected, actual });
    }

    // SAFETY: `proc_pidinfo` returned the exact `proc_bsdinfo` byte size above,
    // proving that macOS initialized the complete value.
    let process_info = unsafe { process_info.assume_init() };
    let expected_pid =
        u32::try_from(pid).map_err(|_source| InspectionError::InvalidNativePid { pid })?;
    if process_info.pbi_pid != expected_pid {
        return Err(InspectionError::ProcessIdMismatch {
            expected: expected_pid,
            actual: process_info.pbi_pid,
        });
    }

    Ok(Some(process_info))
}

fn process_arguments(
    pid: libc::pid_t,
) -> InspectionResult<Option<(Utf8PathBuf, String, Vec<String>)>> {
    for attempt in 1..=MAX_SNAPSHOT_ATTEMPTS {
        let capacity = match query_process_arguments(pid, None) {
            Ok(capacity) => capacity,
            Err(source) if process_not_found(&source) => {
                return Ok(None);
            }
            Err(source) if argument_query_is_retryable(&source, attempt) => {
                clock::poll_blocking(SNAPSHOT_RETRY_DELAY);
                continue;
            }
            Err(source) if argument_query_is_unavailable(&source) => return Ok(None),
            Err(source) => return Err(InspectionError::ArgumentSize { pid, source }),
        };
        let mut buffer = vec![0; capacity];

        match query_process_arguments(pid, Some(&mut buffer)) {
            Ok(actual) if actual <= capacity => {
                buffer.truncate(actual);
                return parse_process_arguments(&buffer).map(Some);
            }
            Ok(actual) => {
                return Err(InspectionError::InvalidArgumentSize { capacity, actual });
            }
            Err(source) if process_not_found(&source) => {
                return Ok(None);
            }
            Err(source) if argument_query_is_retryable(&source, attempt) => {
                clock::poll_blocking(SNAPSHOT_RETRY_DELAY);
            }
            Err(source) if argument_query_is_unavailable(&source) => return Ok(None),
            Err(source) => return Err(InspectionError::ArgumentRead { pid, source }),
        }
    }

    Err(InspectionError::ArgumentSnapshotUnstable {
        pid,
        attempts: MAX_SNAPSHOT_ATTEMPTS,
    })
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

fn parse_process_arguments(buffer: &[u8]) -> InspectionResult<(Utf8PathBuf, String, Vec<String>)> {
    let argument_count_size = mem::size_of::<libc::c_int>();
    let Some(argument_count_bytes) = buffer.get(..argument_count_size) else {
        return Err(InspectionError::ArgumentBufferTooShort {
            minimum: argument_count_size,
            actual: buffer.len(),
        });
    };
    let mut encoded_argument_count = [0; mem::size_of::<libc::c_int>()];
    encoded_argument_count.copy_from_slice(argument_count_bytes);
    let argument_count = libc::c_int::from_ne_bytes(encoded_argument_count);
    let argument_count = usize::try_from(argument_count)
        .map_err(|_source| InspectionError::InvalidArgumentCount { argument_count })?;
    if argument_count == 0 {
        return Err(InspectionError::InvalidArgumentCount { argument_count: 0 });
    }

    let encoded = &buffer[argument_count_size..];
    let Some(executable_end) = encoded.iter().position(|byte| *byte == 0) else {
        return Err(InspectionError::MissingExecutableTerminator);
    };
    if executable_end == 0 {
        return Err(InspectionError::MissingExecutable);
    }
    let executable =
        str::from_utf8(&encoded[..executable_end]).map_err(InspectionError::NonUtf8Executable)?;
    let mut encoded_arguments = &encoded[executable_end + 1..];
    while encoded_arguments.first() == Some(&0) {
        encoded_arguments = &encoded_arguments[1..];
    }

    let mut arguments = Vec::with_capacity(argument_count);
    for index in 0..argument_count {
        let Some(argument_end) = encoded_arguments.iter().position(|byte| *byte == 0) else {
            return Err(InspectionError::MissingArgumentTerminator { index });
        };
        let argument = str::from_utf8(&encoded_arguments[..argument_end])
            .map_err(|source| InspectionError::NonUtf8Argument { index, source })?;
        arguments.push(argument.to_string());
        encoded_arguments = &encoded_arguments[argument_end + 1..];
    }

    let mut arguments = arguments.into_iter();
    let Some(argument_zero) = arguments.next() else {
        return Err(InspectionError::InvalidArgumentCount { argument_count: 0 });
    };

    Ok((
        Utf8PathBuf::from(executable),
        argument_zero,
        arguments.collect(),
    ))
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

type InspectionResult<T> = std::result::Result<T, InspectionError>;

#[derive(Debug, Error)]
enum InspectionError {
    #[error("could not inspect process group {process_group}: {source}")]
    GroupEnumeration {
        process_group: u32,
        #[source]
        source: io::Error,
    },

    #[error("could not find the processes that have {path} open: {source}")]
    OpenFileSearch {
        path: Utf8PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("process group {process_group} did not fit a complete bounded snapshot")]
    GroupSnapshotIncomplete { process_group: u32 },

    #[error("process id {pid} exceeds the macOS process id range")]
    InvalidPid { pid: u32 },

    #[error("native process id {pid} cannot be represented as an unsigned process id")]
    InvalidNativePid { pid: libc::pid_t },

    #[error("macOS process information size {size} exceeds the native API limit")]
    ProcessInfoTooLarge { size: usize },

    #[error("could not read macOS process information for pid {pid}: {source}")]
    ProcessInfo {
        pid: libc::pid_t,
        #[source]
        source: io::Error,
    },

    #[error("macOS returned invalid process information size {actual}; expected {expected}")]
    InvalidProcessInfoSize {
        expected: usize,
        actual: libc::c_int,
    },

    #[error("macOS returned {actual} process information bytes; expected {expected}")]
    IncompleteProcessInfo { expected: usize, actual: usize },

    #[error("macOS returned process id {actual} while inspecting pid {expected}")]
    ProcessIdMismatch { expected: u32, actual: u32 },

    #[error(
        "macOS returned invalid process-start identity {seconds} seconds and {microseconds} microseconds"
    )]
    InvalidStartIdentity { seconds: u64, microseconds: u64 },

    #[error("could not query argument size for pid {pid}: {source}")]
    ArgumentSize {
        pid: libc::pid_t,
        #[source]
        source: io::Error,
    },

    #[error("could not read arguments for pid {pid}: {source}")]
    ArgumentRead {
        pid: libc::pid_t,
        #[source]
        source: io::Error,
    },

    #[error("macOS returned {actual} argument bytes for a {capacity}-byte buffer")]
    InvalidArgumentSize { capacity: usize, actual: usize },

    #[error("macOS process arguments changed during {attempts} consecutive reads for pid {pid}")]
    ArgumentSnapshotUnstable { pid: libc::pid_t, attempts: usize },

    #[error("process identity changed during {attempts} consecutive reads for pid {pid}")]
    UnstableIdentity { pid: u32, attempts: usize },

    #[error("process argument buffer is too short: expected at least {minimum}, received {actual}")]
    ArgumentBufferTooShort { minimum: usize, actual: usize },

    #[error("process argument buffer reported invalid argument count {argument_count}")]
    InvalidArgumentCount { argument_count: libc::c_int },

    #[error("process argument buffer is missing the executable path terminator")]
    MissingExecutableTerminator,

    #[error("process argument buffer contains an empty executable path")]
    MissingExecutable,

    #[error("process executable path is not valid UTF-8: {0}")]
    NonUtf8Executable(#[source] str::Utf8Error),

    #[error("process argument {index} is missing its terminator")]
    MissingArgumentTerminator { index: usize },

    #[error("process argument {index} is not valid UTF-8: {source}")]
    NonUtf8Argument {
        index: usize,
        #[source]
        source: str::Utf8Error,
    },
}
