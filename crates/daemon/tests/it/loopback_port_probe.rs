//! Bind-conflict acceptance tests observe a separate process, regardless of signing ancestry.

use std::io::Read;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use anyhow::Result;
use platform::loopback_tcp_port_available;
use pv_fake::{TcpHolder, TcpHolderConfig};
use socket2::{Domain, Protocol, Socket, Type};

#[test]
fn probes_separate_process_socket_classes() -> Result<()> {
    let loopback = TcpHolderConfig::listening("127.0.0.1:0".parse()?);
    let wildcard = TcpHolderConfig::listening("0.0.0.0:0".parse()?);
    let dual_stack = TcpHolderConfig::listening("[::]:0".parse()?);
    for (mut config, expected) in [
        (loopback, false),
        (wildcard, false),
        (
            TcpHolderConfig {
                reuse_port: true,
                ..wildcard
            },
            false,
        ),
        (
            TcpHolderConfig {
                reuse_address: true,
                ..wildcard
            },
            false,
        ),
        (dual_stack, false),
        (
            TcpHolderConfig {
                listen: false,
                ..loopback
            },
            false,
        ),
        (
            TcpHolderConfig {
                ipv6_only: true,
                ..dual_stack
            },
            true,
        ),
        (TcpHolderConfig::listening("[::1]:0".parse()?), true),
    ] {
        // IPv6-only holders need a port that is also free in IPv4's port space.
        if expected {
            config.address.set_port(pv_fake::port()?);
        }
        let (mut holder, address) = TcpHolder::start(config)?;
        let available = loopback_tcp_port_available(address.port());
        holder.stop()?;
        assert_eq!(available, expected, "{config:?}");
    }
    Ok(())
}

#[test]
fn server_time_wait_does_not_churn_the_port() -> Result<()> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from(([127, 0, 0, 1], pv_fake::port()?)).into())?;
    socket.listen(1)?;
    let listener = TcpListener::from(socket);
    let address = listener.local_addr()?;
    let mut client = TcpStream::connect(address)?;
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (mut server, _) = listener.accept()?;
    server.set_read_timeout(Some(Duration::from_secs(5)))?;
    server.shutdown(Shutdown::Write)?;
    client.read_to_end(&mut Vec::new())?;
    client.shutdown(Shutdown::Write)?;
    server.read_to_end(&mut Vec::new())?;
    drop(server);
    drop(client);
    drop(listener);
    // An explicit non-reuse bind proves the server-side TIME_WAIT still holds the port.
    let plain = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    plain.set_reuse_address(false)?;
    assert!(plain.bind(&address.into()).is_err());
    assert!(loopback_tcp_port_available(address.port()));
    Ok(())
}

#[test]
fn killed_server_with_connected_client_does_not_churn_the_port() -> Result<()> {
    let (mut holder, address) = TcpHolder::start(TcpHolderConfig {
        reuse_address: true,
        ..TcpHolderConfig::listening(([127, 0, 0, 1], pv_fake::port()?).into())
    })?;
    let client = TcpStream::connect(address)?;
    holder.wait_accepted()?;
    holder.stop()?;
    // Keep the client socket alive while probing after SIGKILL has reaped the server.
    let available = loopback_tcp_port_available(address.port());
    drop(client);
    assert!(available);
    Ok(())
}
