use std::net::{Ipv4Addr, SocketAddr};

use anyhow::Result;
use platform::GatewayListenerSource;
use rustix::io::{FdFlags, fcntl_getfd};

#[test]
fn bound_listeners_are_close_on_exec_on_their_exact_loopback_ports() -> Result<()> {
    let [http_port, https_port] = pv_fake::ports()?;

    let listeners = GatewayListenerSource::Bind {
        http_port,
        https_port,
    }
    .open()?;

    for (listener, port) in [(&listeners.http, http_port), (&listeners.https, https_port)] {
        assert!(fcntl_getfd(listener)?.contains(FdFlags::CLOEXEC));
        assert_eq!(
            socket2::SockRef::from(listener).local_addr()?.as_socket(),
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        );
    }

    Ok(())
}
