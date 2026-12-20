use std::ffi::OsString;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{from_mut, null_mut};
use std::sync::OnceLock;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio_util::sync::CancellationToken;
use windows_service::define_windows_service;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_dispatcher;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

use super::{
    HELPER_PROTOCOL_VERSION, HELPER_TIMEOUT, MAX_MESSAGE, PIPE, PRIVILEGED_HELPER_VERSION,
    PrivilegedHelperStatus, Reply, Request, SERVICE_NAME, resolver_addresses,
};
use crate::clock;
use crate::windows::{roots, system};

static OWNER: OnceLock<String> = OnceLock::new();

define_windows_service!(service_entry, service_main);

/// The SID comes from the administrator-controlled service command line.
/// Never take it from the request or from StartService's arguments.
pub fn serve(owner: String) -> io::Result<()> {
    if !owner.starts_with("S-1-")
        || !owner[4..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
    {
        return Err(io::Error::other("invalid helper owner SID"));
    }
    OWNER
        .set(owner)
        .map_err(|_| io::Error::other("PV helper already started"))?;
    service_dispatcher::start(SERVICE_NAME, service_entry).map_err(io::Error::other)
}

fn service_main(_arguments: Vec<OsString>) {
    let Some(owner) = OWNER.get() else { return };
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let Ok(handle) =
        service_control_handler::register(SERVICE_NAME, move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                stop.cancel();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })
    else {
        return;
    };
    let status = |state, code| ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: ServiceExitCode::Win32(code),
        checkpoint: 0,
        wait_hint: Duration::ZERO,
        process_id: None,
    };
    let result = crate::current_thread_runtime().and_then(|runtime| {
        runtime.block_on(async {
            let mut listener = instance(owner, true)?;
            handle
                .set_service_status(status(ServiceState::Running, 0))
                .map_err(io::Error::other)?;
            loop {
                let connected = tokio::select! {
                    () = shutdown.cancelled() => return Ok::<_,io::Error>(()),
                    result = listener.connect() => result,
                };
                let stream = listener;
                listener = instance(owner, false)?;
                if connected.is_ok() {
                    // Serialize machine policy changes. Bound disconnected or stalled clients.
                    let _reply = clock::timeout(&HELPER_TIMEOUT, answer(owner, stream)).await;
                }
            }
        })
    });
    let _reported =
        handle.set_service_status(status(ServiceState::Stopped, u32::from(result.is_err())));
}

fn instance(owner: &str, first: bool) -> io::Result<NamedPipeServer> {
    let sddl: Vec<_> = format!("O:SYG:SYD:P(A;;GA;;;SY)(A;;GRGW;;;{owner})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = null_mut();
    // SAFETY: SDDL is NUL terminated and remains live for the conversion.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: The self-relative descriptor and attributes stay live throughout
    // CreateNamedPipeW. The conversion above allocated the descriptor locally.
    unsafe {
        let result = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(PIPE, from_mut(&mut attributes).cast());
        LocalFree(descriptor);
        result
    }
}

// An ACL grants access through *any* enabled SID. Compare TokenUser too,
// so an account carrying the owner's SID in its history cannot issue requests.
fn client_account(stream: &NamedPipeServer) -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: The server owns a connected pipe with a completed read. Stay
    // on this thread without yielding or dispatching until its identity is
    // restored. The token is opened for inspection only, as the service.
    let token = unsafe {
        if ImpersonateNamedPipeClient(stream.as_raw_handle()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
        let error = io::Error::last_os_error();
        if RevertToSelf() == 0 {
            // No further work may run under a client's security context.
            std::process::abort();
        }
        if opened == 0 {
            return Err(error);
        }
        OwnedHandle::from_raw_handle(token)
    };
    pv_fs::windows::token_user_sid(&token)
}

async fn answer(owner: &str, mut stream: NamedPipeServer) -> io::Result<()> {
    let length = stream.read_u32().await? as usize;
    if length > MAX_MESSAGE {
        return Err(io::Error::other("oversized helper request"));
    }
    let mut frame = vec![0; length];
    stream.read_exact(&mut frame).await?;
    if client_account(&stream)? != owner {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "PV belongs to another account",
        ));
    }
    let (version, request): (u32, Request) = serde_json::from_slice(&frame)?;
    let result = if version != HELPER_PROTOCOL_VERSION && !matches!(request, Request::Status) {
        Err("incompatible PV helper version".to_owned())
    } else {
        execute(request).await.map_err(|error| error.to_string())
    };
    let reply = serde_json::to_vec(&Reply {
        status: PrivilegedHelperStatus {
            version: PRIVILEGED_HELPER_VERSION.to_owned(),
            protocol_version: HELPER_PROTOCOL_VERSION,
            owner_sid: owner.to_owned(),
        },
        result,
    })?;
    stream.write_u32(reply.len() as u32).await?;
    stream.write_all(&reply).await
}

async fn execute(request: Request) -> io::Result<bool> {
    match request {
        Request::Status => Ok(false),
        Request::EnsureDns { address } => {
            if !resolver_addresses().any(|candidate| candidate == address) {
                return Err(io::Error::other("invalid PV resolver address"));
            }
            let result = system::run(
                include_str!("../nrpt.ps1"),
                &[
                    ("PV_DNS_ACTION", "ensure"),
                    ("PV_DNS_ADDRESS", &address.to_string()),
                ],
            )
            .await?;
            match result.as_str() {
                "changed" => Ok(true),
                "current" => Ok(false),
                _ => Err(io::Error::other(
                    "the Windows resolver did not confirm the change",
                )),
            }
        }
        Request::RemoveDns => {
            system::run(include_str!("../nrpt.ps1"), &[("PV_DNS_ACTION", "remove")]).await?;
            Ok(true)
        }
        Request::Trust { der, fingerprint } => {
            roots::trust(&der, &fingerprint).await?;
            Ok(true)
        }
        Request::Untrust { fingerprint } => {
            roots::remove(&fingerprint).await?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::{Request, client_account, execute};
    use crate::windows::pipe;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

    #[tokio::test]
    async fn identify_the_account_that_wrote_the_request() -> anyhow::Result<()> {
        let (_directory, paths) = state::testing::initialized_home()?;
        let endpoint = paths.run().join("request");
        let mut listener = pipe::Listener::bind(&endpoint)?;
        let mut client = ClientOptions::new()
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(pipe::name(&endpoint)?)?;
        let mut server = listener.accept().await?;
        client.write_u8(1).await?;
        server.read_u8().await?;
        assert_eq!(
            client_account(&server)?,
            pv_fs::windows::current_user_sid()?
        );
        Ok(())
    }

    #[tokio::test]
    async fn helper_rejects_non_pv_addresses_and_malformed_certificates() {
        for address in [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(10, 0, 0, 1),
        ] {
            assert!(execute(Request::EnsureDns { address }).await.is_err());
        }
        let invalid = Request::Trust {
            der: "aGVsbG8=".to_owned(),
            fingerprint: "00".repeat(32),
        };
        assert!(execute(invalid).await.is_err());
    }
}
