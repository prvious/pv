use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};
use windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation;
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};

/// Keep all 100 ns ticks from the kernel. Use this only in combination with the PID.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessStartIdentity(u64);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BootSessionId([u8; 16]);

/// Query the kernel's boot GUID. Wall clock changes must never authorize recovery.
pub fn current_boot_session_id() -> io::Result<BootSessionId> {
    // SYSTEM_BOOT_ENVIRONMENT_INFORMATION starts with BootIdentifier, followed
    // by FirmwareType, padding and BootFlags. Fail closed on a different ABI.
    const SYSTEM_BOOT_ENVIRONMENT_INFORMATION: i32 = 90;
    #[repr(C)]
    #[derive(Default)]
    struct BootEnvironment {
        identifier: [u8; 16],
        firmware: u32,
        flags: u64,
    }
    let mut environment = BootEnvironment::default();
    let mut returned = 0;
    let length = size_of::<BootEnvironment>() as u32;
    // SAFETY: Both output buffers are writable, aligned, and valid for the call.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_BOOT_ENVIRONMENT_INFORMATION,
            std::ptr::from_mut(&mut environment).cast(),
            length,
            &mut returned,
        )
    };
    if status != 0 || returned != length || environment.identifier == [0; 16] {
        return Err(io::Error::other(format!(
            "could not identify Windows boot session ({status:#x}, {returned} bytes)"
        )));
    }
    Ok(BootSessionId(environment.identifier))
}

#[derive(Debug)]
pub struct ProcessIdentity {
    pub executable: Utf8PathBuf,
    pub start_identity: ProcessStartIdentity,
}

fn live_process(pid: u32) -> io::Result<Option<(OwnedHandle, ProcessStartIdentity)>> {
    // SAFETY: OpenProcess takes scalar arguments and returns a new, non-inheritable handle.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if pid != 0 && error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(error);
    }
    // SAFETY: The call above succeeded and this is the handle's only owner.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: These distinct FILETIME outputs are writable for the duration of the call.
    if unsafe {
        GetProcessTimes(
            handle.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    // An exited process can still be opened while another process holds a handle.
    // SAFETY: The handle has SYNCHRONIZE access and stays open throughout the wait.
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_TIMEOUT => Ok(Some((handle, ProcessStartIdentity(ticks)))),
        WAIT_OBJECT_0 => Ok(None),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn inspect_process_start_identity(pid: u32) -> io::Result<Option<ProcessStartIdentity>> {
    Ok(live_process(pid)?.map(|(_, start)| start))
}

pub fn inspect_process_identity(pid: u32) -> io::Result<Option<ProcessIdentity>> {
    let Some((handle, start_identity)) = live_process(pid)? else {
        return Ok(None);
    };
    let mut image = vec![0u16; 32768];
    let mut length = image.len() as u32;
    // SAFETY: The buffer holds length UTF-16 units. Query the same handle used for creation time.
    if unsafe {
        QueryFullProcessImageNameW(
            handle.as_raw_handle(),
            PROCESS_NAME_WIN32,
            image.as_mut_ptr(),
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let executable = String::from_utf16(&image[..length as usize])
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        .into();
    Ok(Some(ProcessIdentity {
        executable,
        start_identity,
    }))
}
