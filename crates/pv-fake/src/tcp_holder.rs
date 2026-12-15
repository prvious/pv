use std::future::pending;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use camino_tempfile::{Utf8TempDir, tempdir};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;

use crate::events::{EventKind, EventLog};
use crate::{
    ChildGuard, FakeSettings, InstalledFake, Persona, fake::Started, install_with_settings,
};

/// A TCP socket held by a separate process for port-availability acceptance tests.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TcpHolderConfig {
    pub address: SocketAddr,
    pub reuse_address: bool,
    pub reuse_port: bool,
    pub ipv6_only: bool,
    pub listen: bool,
}

impl TcpHolderConfig {
    pub fn listening(address: SocketAddr) -> Self {
        Self {
            address,
            reuse_address: false,
            reuse_port: false,
            ipv6_only: false,
            listen: true,
        }
    }
}

/// Keeps the fake and its event log alive until its process has been reaped.
pub struct TcpHolder {
    child: ChildGuard,
    fake: InstalledFake,
    _directory: Utf8TempDir,
}

impl TcpHolder {
    pub fn start(config: TcpHolderConfig) -> Result<(Self, SocketAddr)> {
        let directory = tempdir()?;
        let fake = install_with_settings(
            &directory.path().join("tcp-holder"),
            Persona::TcpHolder,
            FakeSettings {
                tcp_holder: Some(config),
                ..FakeSettings::default()
            },
        )?;
        let child = ChildGuard::spawn(
            Command::new(fake.executable())
                .stdin(Stdio::null())
                .stdout(Stdio::null()),
        )?;
        let mut holder = Self {
            child,
            fake,
            _directory: directory,
        };
        let address = holder
            .child
            .wait_for_event(&holder.fake, |event| match event {
                EventKind::TcpReady { address } => Some(*address),
                _ => None,
            })?;
        Ok((holder, address))
    }

    pub fn pid(&self) -> u32 {
        self.child.0.id()
    }

    pub fn wait_accepted(&mut self) -> Result<()> {
        self.child.wait_for_event(&self.fake, |event| {
            matches!(event, EventKind::TcpAccepted).then_some(())
        })
    }

    pub fn stop(&mut self) -> Result<()> {
        Ok(self.child.stop()?)
    }
}

pub(crate) async fn start(settings: &FakeSettings, events: &EventLog) -> Result<Started> {
    let config = settings
        .tcp_holder
        .as_ref()
        .context("TCP holder has no socket configuration")?;
    let socket = Socket::new(
        Domain::for_address(config.address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    socket.set_reuse_address(config.reuse_address)?;
    socket.set_reuse_port(config.reuse_port)?;
    if config.address.is_ipv6() {
        socket.set_only_v6(config.ipv6_only)?;
    }
    socket.bind(&config.address.into())?;
    if config.listen {
        socket.listen(128)?;
    }
    let address = socket
        .local_addr()?
        .as_socket()
        .context("TCP holder address is not IP")?;
    events.record(EventKind::TcpReady { address })?;
    let _client = if config.listen {
        socket.set_nonblocking(true)?;
        let listener = TcpListener::from_std(StdTcpListener::from(socket.try_clone()?))?;
        let client = crate::accept(&listener).await;
        events.record(EventKind::TcpAccepted)?;
        Some(client)
    } else {
        None
    };
    // The persona future owns both sockets until the fake's signal handler cancels it.
    pending().await
}
