use std::io;
use std::mem;
use std::os::windows::io::AsRawHandle;
use std::time::Duration;

use camino::Utf8Path;
use pv_fs::windows::{entry_identity, verify_private_pipe, with_private_security};
use sha2::{Digest, Sha256};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};

use crate::clock;

pub struct Listener {
    name: String,
    next: NamedPipeServer,
}

pub fn name(endpoint: &Utf8Path) -> io::Result<String> {
    let (Some(directory), Some(file)) = (endpoint.parent(), endpoint.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing pipe endpoint",
        ));
    };
    // The CLI and a sign-in task can spell the same Windows profile differently.
    let (volume, index) = entry_identity(directory)?;
    let hash = Sha256::new()
        .chain_update(volume.to_le_bytes())
        .chain_update(index.to_le_bytes())
        .chain_update(file.as_bytes())
        .finalize();
    Ok(format!(r"\\.\pipe\pv-{hash:x}"))
}

fn instance(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true);
    with_private_security(0, |attributes| {
        // SAFETY: The descriptor and its SID and ACL live through CreateNamedPipeW.
        unsafe {
            options.create_with_security_attributes_raw(name, std::ptr::from_mut(attributes).cast())
        }
    })
}

impl Listener {
    pub fn bind(endpoint: &Utf8Path) -> io::Result<Self> {
        let name = name(endpoint)?;
        let next = instance(&name, true)?;
        Ok(Self { name, next })
    }

    pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        let connected = self.next.connect().await;
        // Keep the name claimed even if a short-lived client disconnected
        // before ConnectNamedPipe. That instance cannot be used again.
        let server = mem::replace(&mut self.next, instance(&self.name, false)?);
        connected?;
        Ok(server)
    }
}

pub fn client_pid(server: &NamedPipeServer) -> io::Result<u32> {
    let mut pid = 0;
    // SAFETY: The server owns a connected pipe and pid is a writable DWORD.
    if unsafe { GetNamedPipeClientProcessId(server.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

pub fn server_pid(client: &NamedPipeClient) -> io::Result<u32> {
    let mut pid = 0;
    // SAFETY: The client owns a connected pipe and pid is a writable DWORD.
    if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// The caller supplies the request deadline, including waits for a free instance.
pub async fn connect(endpoint: &Utf8Path) -> io::Result<NamedPipeClient> {
    let name = name(endpoint)?;
    let mut options = ClientOptions::new();
    // SECURITY_ANONYMOUS. Tokio sets SECURITY_SQOS_PRESENT for us.
    options.security_qos_flags(0);
    loop {
        match options.open(&name) {
            Ok(client) => {
                verify_private_pipe(&client)?;
                return Ok(client);
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                clock::poll(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error),
        }
    }
}
