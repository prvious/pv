use std::io;
use std::net::SocketAddrV4;

use state::{PvPaths, fs};

use super::{helper, system};
use crate::{
    PlatformError, ResolverConfig, ResolverFileState, SYSTEM_RESOLVER_TEST_PATH,
    current_thread_runtime,
};

pub fn address() -> io::Result<Option<SocketAddrV4>> {
    let paths = PvPaths::default_home().map_err(io::Error::other)?;
    let Some(value) =
        fs::read_optional_to_string(&paths.run().join("dns-address")).map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    let address: SocketAddrV4 = value.parse().map_err(io::Error::other)?;
    if address.port() != 53 || !helper::resolver_addresses().any(|ip| ip == *address.ip()) {
        return Err(io::Error::other("invalid PV DNS listener"));
    }
    Ok(Some(address))
}

pub fn apply(port: u16) -> crate::Result<()> {
    let listener = address()
        .map_err(PlatformError::PrivilegedHelperIo)?
        .filter(|address| address.port() == port)
        .ok_or_else(|| {
            PlatformError::SystemIntegration("Start the PV daemon before configuring DNS.".into())
        })?;
    current_thread_runtime()
        .and_then(|runtime| runtime.block_on(helper::ensure_dns(*listener.ip())))
        .map(drop)
        .map_err(PlatformError::PrivilegedHelperIo)
}

pub fn inspect(expected: Option<&ResolverConfig>) -> ResolverFileState {
    let path = SYSTEM_RESOLVER_TEST_PATH.into();
    let read = || {
        let server = if expected.is_some() {
            address()?
                .map(|address| address.ip().to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        current_thread_runtime()?.block_on(system::run(
            include_str!("nrpt.ps1"),
            &[("PV_DNS_ACTION", "inspect"), ("PV_DNS_ADDRESS", &server)],
        ))
    };
    match read().as_deref() {
        Ok("missing") => ResolverFileState::Missing { path },
        Ok("conflict") => ResolverFileState::Conflict { path },
        Ok("current") if expected.is_none_or(|config| config.port == 53) => {
            ResolverFileState::Current { path, port: 53 }
        }
        Ok("current" | "stale") => ResolverFileState::Stale {
            path,
            expected_port: expected.map(|config| config.port),
            actual_port: Some(53),
        },
        result => ResolverFileState::Unreadable {
            path,
            message: match result {
                Err(error) => error.to_string(),
                Ok(other) => format!("unexpected Windows DNS policy response: {other}"),
            },
        },
    }
}
