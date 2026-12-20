use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::ClientOptions;
use windows_service::service::{ServiceAccess, ServiceState};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

use super::pipe;
use crate::ca::certificate_der_from_pem;
use crate::{PlatformError, current_thread_runtime};
mod install;
mod service;
pub use install::{
    PrivilegedHelperInstallOutcome, install_privileged_helper, remove_privileged_helper,
};
pub use service::serve;
pub const HELPER_PROTOCOL_VERSION: u32 = 5;
pub const PRIVILEGED_HELPER_VERSION: &str = "5.0.0";
use crate::clock::{self, Limit};

pub const SERVICE_NAME: &str = "PVHelper";
const PIPE: &str = r"\\.\pipe\PVHelper";
const HELPER_TIMEOUT: Limit = Limit::new("Windows helper", Duration::from_secs(15));
const MAX_MESSAGE: usize = 16 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "operation", deny_unknown_fields)]
enum Request {
    Status,
    EnsureDns { address: Ipv4Addr },
    RemoveDns,
    Trust { der: String, fingerprint: String },
    Untrust { fingerprint: String },
}

#[derive(Deserialize, Serialize)]
struct Reply {
    status: PrivilegedHelperStatus,
    result: Result<bool, String>,
}

#[derive(Debug, Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct PrivilegedHelperStatus {
    pub protocol_version: u32,
    pub version: String,
    pub owner_sid: String,
}

pub struct PrivilegedHelperClient;

impl PrivilegedHelperClient {
    fn call(self, operation: Request) -> crate::Result<PrivilegedHelperStatus> {
        let reply = current_thread_runtime()
            .map_err(PlatformError::PrivilegedHelperIo)?
            .block_on(request(operation))
            .map_err(PlatformError::PrivilegedHelperIo)?;
        reply
            .result
            .map_err(|message| PlatformError::PrivilegedHelperRejected { message })?;
        Ok(reply.status)
    }

    pub fn status(self) -> crate::Result<PrivilegedHelperStatus> {
        match self.call(Request::Status) {
            Err(PlatformError::PrivilegedHelperIo(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                if !install::registered()? {
                    return Err(PlatformError::PrivilegedHelperUnavailable);
                }
                Err(PlatformError::PrivilegedHelperIo(error))
            }
            other => other,
        }
    }

    pub fn remove_dns(self) -> crate::Result<()> {
        self.call(Request::RemoveDns).map(drop)
    }

    pub(crate) fn apply_ca(self, certificate_pem: &str, fingerprint: &str) -> crate::Result<()> {
        let der =
            certificate_der_from_pem(certificate_pem).map_err(PlatformError::PrivilegedHelperIo)?;
        self.call(Request::Trust {
            der: BASE64.encode(&der),
            fingerprint: fingerprint.to_owned(),
        })
        .map(drop)
    }

    pub(crate) fn remove_ca(self, fingerprint: &str) -> crate::Result<()> {
        self.call(Request::Untrust {
            fingerprint: fingerprint.to_owned(),
        })
        .map(drop)
    }
}

pub fn resolver_addresses() -> impl Iterator<Item = Ipv4Addr> {
    (2..=11).map(|last| Ipv4Addr::new(127, 0, 0, last))
}

pub async fn ensure_dns(address: Ipv4Addr) -> io::Result<bool> {
    if !resolver_addresses().any(|candidate| candidate == address) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid PV resolver address",
        ));
    }
    request(Request::EnsureDns { address })
        .await?
        .result
        .map_err(io::Error::other)
}

fn service_pid() -> io::Result<u32> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(io::Error::other)?;
    let status = manager
        .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)
        .and_then(|service| service.query_status())
        .map_err(io::Error::other)?;
    status
        .process_id
        .filter(|pid| *pid != 0 && status.current_state == ServiceState::Running)
        .ok_or_else(|| io::Error::other("PV helper is not running"))
}

async fn request(request: Request) -> io::Result<Reply> {
    clock::timeout(&HELPER_TIMEOUT, async {
        let mut stream = loop {
            match ClientOptions::new()
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(PIPE)
            {
                Ok(stream) => break stream,
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    clock::poll(Duration::from_millis(10)).await;
                }
                Err(error) => return Err(error),
            }
        };
        if pipe::server_pid(&stream)? != tokio::task::spawn_blocking(service_pid).await?? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "untrusted PV helper",
            ));
        }
        let bytes = serde_json::to_vec(&(HELPER_PROTOCOL_VERSION, request))?;
        if bytes.len() > MAX_MESSAGE {
            return Err(io::Error::other("oversized helper request"));
        }
        stream.write_u32(bytes.len() as u32).await?;
        stream.write_all(&bytes).await?;
        let length = stream.read_u32().await? as usize;
        if length > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized helper reply",
            ));
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await?;
        let reply: Reply = serde_json::from_slice(&bytes)?;
        if reply.status.owner_sid != pv_fs::windows::current_user_sid()? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "PV belongs to another Windows account",
            ));
        }
        Ok(reply)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "PV helper timed out"))?
}
