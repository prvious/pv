//! Each job has a single owner. Assignment precedes the first instruction in the child.
pub mod admin;
pub mod helper;
pub mod pipe;
pub(crate) mod process;
pub mod registration;
pub mod resolver;
pub(crate) mod roots;
pub mod shell;
pub(crate) mod system;

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

use process_wrap::tokio::{
    ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop, resume_process,
};
use tokio::process::{ChildStderr, ChildStdout, Command};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED};

use crate::clock::{self, Limit};

const CLEANUP_TIMEOUT: Limit = Limit::new("job cleanup", Duration::from_secs(5));

pub const INDEPENDENT_PROCESS_GROUP: u32 = CREATE_NEW_PROCESS_GROUP;

pub fn send_break(group: u32) -> io::Result<()> {
    if group == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal the entire console",
        ));
    }
    // SAFETY: The process group is the nonzero PID of our job leader.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, group) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub struct Job(Box<dyn ChildWrapper>);

impl Job {
    pub fn spawn(command: Command) -> io::Result<Self> {
        Self::create(command, 0)
    }

    /// Record the assigned child before permitting its first instruction.
    pub fn spawn_suspended(command: Command) -> io::Result<Self> {
        Self::create(command, CREATE_SUSPENDED)
    }

    fn create(command: Command, flags: u32) -> io::Result<Self> {
        let child = CommandWrap::from(command)
            .wrap(KillOnDrop)
            // PV receives Ctrl+C and cancels the job. A child handling the same
            // event first could otherwise report interruption as a command failure.
            .wrap(CreationFlags(CREATE_NEW_PROCESS_GROUP | flags))
            .wrap(JobObject)
            .spawn()?;
        Ok(Self(child))
    }

    pub fn resume(&mut self) -> io::Result<()> {
        let handle = self
            .0
            .process_handle()
            .ok_or_else(|| io::Error::other("runtime exited before publication"))?;
        resume_process(handle)
    }

    pub fn id(&self) -> Option<u32> {
        self.0.id()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.0.stdout().take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.0.stderr().take()
    }

    /// Observe the leader separately so a background descendant cannot keep a hook alive.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.0.inner_mut().wait().await
    }

    pub async fn wait_empty(&mut self) -> io::Result<ExitStatus> {
        self.0.wait().await
    }

    /// Terminate descendants as well, then wait for the kernel's active count to reach zero.
    pub async fn stop(&mut self) -> io::Result<()> {
        self.0.start_kill()?;
        clock::timeout(&CLEANUP_TIMEOUT, self.0.wait())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Windows job did not exit"))??;
        Ok(())
    }
}

pub fn powershell() -> io::Result<PathBuf> {
    Ok(system_directory()?.join(r"WindowsPowerShell\v1.0\powershell.exe"))
}

pub fn system_directory() -> io::Result<PathBuf> {
    let mut buffer = [0u16; 32768];
    // SAFETY: The writable buffer holds the reported number of UTF-16 code units.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if len >= buffer.len() {
        return Err(io::Error::other("Windows system directory is too long"));
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..len])))
}
