use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Duration;

use hickory_proto::op::{Message, ResponseCode};
use hickory_proto::rr::rdata::{A, SOA};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use hickory_proto::serialize::binary::BinEncodable;
use platform::clock;
#[cfg(windows)]
use platform::windows::helper;
#[cfg(unix)]
use platform::{
    DNS_LISTEN_ADDRESS, ResolverConfig, ResolverFileState, loopback_tcp_port_available,
};
use state::PvPaths;
#[cfg(windows)]
use state::fs;
#[cfg(unix)]
use state::{Database, PortOwner, PortRequest};
#[cfg(windows)]
use std::net::{Ipv4Addr, TcpListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(windows)]
use tokio::net::TcpSocket;
use tokio::net::{TcpListener as TokioTcpListener, TcpStream, UdpSocket as TokioUdpSocket};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::{DaemonError, DaemonTask, DnsRepair, Result, structured_log};

pub const DNS_TTL_SECONDS: u32 = 5;
const DNS_TCP_ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);
#[cfg(unix)]
const DNS_BIND_ATTEMPTS: usize = 10;
// Winsock fails recv_from on truncation. Receive a whole datagram even for
// EDNS clients and malformed requests so one packet cannot stop the resolver.
const UDP_PACKET_BUFFER_BYTES: usize = u16::MAX as usize;

pub(super) async fn start(paths: &PvPaths, dns_repair: DnsRepair) -> Result<DaemonTask> {
    let (udp_socket, tcp_listener) = bind_assigned_dns_sockets(paths, dns_repair).await?;
    Ok(DaemonTask::spawn(|shutdown| {
        run_dns_resolver(udp_socket, tcp_listener, shutdown)
    }))
}

#[cfg(unix)]
async fn bind_assigned_dns_sockets(
    paths: &PvPaths,
    dns_repair: DnsRepair,
) -> Result<(TokioUdpSocket, TokioTcpListener)> {
    let assigned = Database::open(paths)?.dns_port()?;
    if let Some(port) = assigned {
        return match bind_dns_sockets(port).await {
            Err(error)
                if dns_repair == DnsRepair::Helper && dns_bind_error_is_addr_in_use(&error) =>
            {
                move_dns_port(paths, port, error).await
            }
            result => result,
        };
    }

    let mut attempts = 0;
    loop {
        let assignment =
            Database::open(paths)?.assign_port(PortRequest::pv_dns(), dns_port_available)?;
        attempts += 1;
        match bind_dns_sockets(assignment.port).await {
            Err(error) if dns_bind_error_is_addr_in_use(&error) => {
                Database::open(paths)?.release_port(PortOwner::Dns)?;
                if attempts == DNS_BIND_ATTEMPTS {
                    return Err(error);
                }
            }
            result => return result,
        }
    }
}

/// Another program took the assigned DNS port. Binds the next free candidate, points the system's
/// `.test` lookups at it through the helper, and only then records it in `pv.db`. When the helper
/// fails, the candidate is dropped and startup fails as it would without the move.
#[cfg(unix)]
async fn move_dns_port(
    paths: &PvPaths,
    assigned: u16,
    bind_error: DaemonError,
) -> Result<(TokioUdpSocket, TokioTcpListener)> {
    let held = Database::open(paths)?
        .assigned_ports()?
        .into_iter()
        .map(|assignment| assignment.port)
        .collect::<Vec<_>>();
    let request = PortRequest::pv_dns();
    let candidates = request
        .candidates()
        .filter(|candidate| *candidate != assigned && !held.contains(candidate))
        .take(DNS_BIND_ATTEMPTS);
    for candidate in candidates {
        let sockets = match bind_dns_sockets(candidate).await {
            Ok(sockets) => sockets,
            Err(error) if dns_bind_error_is_addr_in_use(&error) => continue,
            Err(error) => return Err(error),
        };
        if let Err(source) =
            tokio::task::spawn_blocking(move || platform::apply_system_resolver(candidate)).await?
        {
            return Err(DaemonError::DnsPortMove {
                port: candidate,
                bind_error: Box::new(bind_error),
                source,
            });
        }
        Database::open(paths)?.move_dns_port(candidate)?;
        structured_log::dns_port_moved(paths, assigned, candidate);
        return Ok(sockets);
    }
    Err(bind_error)
}

/// What the health tick does about the system's `.test` resolver configuration.
#[derive(Debug, Eq, PartialEq)]
#[cfg(unix)]
enum ResolverRepair {
    LeaveAlone,
    Apply,
    Report,
}

#[cfg(unix)]
fn resolver_repair(state: &ResolverFileState) -> ResolverRepair {
    match state {
        ResolverFileState::Current { .. } => ResolverRepair::LeaveAlone,
        ResolverFileState::Missing { .. } | ResolverFileState::Stale { .. } => {
            ResolverRepair::Apply
        }
        ResolverFileState::Conflict { .. } | ResolverFileState::Unreadable { .. } => {
            ResolverRepair::Report
        }
    }
}

/// Points the system's `.test` lookups back at PV's DNS port when they're missing or stale, through
/// the helper. Another tool's configuration and a failed read are only logged. The next tick tries
/// again; `pv status` and `pv doctor` keep reporting what's wrong.
#[cfg(unix)]
pub(crate) async fn keep_system_resolver(paths: &PvPaths) {
    // Read-only, so the tick never takes the write lock a migration check would.
    let assigned = Database::open_read_only(paths)
        .and_then(|database| database.as_ref().map_or(Ok(None), Database::dns_port));
    let port = match assigned {
        Ok(Some(port)) => port,
        Ok(None) => return,
        Err(error) => {
            structured_log::runtime_health_scan_failed(paths, &error.to_string());
            return;
        }
    };
    let inspected = tokio::task::spawn_blocking(move || {
        platform::inspect_system_resolver(Some(&ResolverConfig::new(port)))
    })
    .await;
    let state = match inspected {
        Ok(state) => state,
        Err(error) => {
            structured_log::dns_resolver_not_repaired(paths, port, &error.to_string());
            return;
        }
    };
    match resolver_repair(&state) {
        ResolverRepair::LeaveAlone => {}
        ResolverRepair::Apply => {
            match tokio::task::spawn_blocking(move || platform::apply_system_resolver(port)).await {
                Ok(Ok(())) => structured_log::dns_resolver_repaired(paths, port),
                Ok(Err(error)) => {
                    structured_log::dns_resolver_not_repaired(paths, port, &error.to_string());
                }
                Err(error) => {
                    structured_log::dns_resolver_not_repaired(paths, port, &error.to_string());
                }
            }
        }
        ResolverRepair::Report => {
            structured_log::dns_resolver_not_repaired(paths, port, &format!("{state:?}"));
        }
    }
}

#[cfg(unix)]
async fn bind_dns_sockets(port: u16) -> Result<(TokioUdpSocket, TokioTcpListener)> {
    let address = SocketAddrV4::new(DNS_LISTEN_ADDRESS, port);
    let udp_socket =
        TokioUdpSocket::bind(address)
            .await
            .map_err(|source| DaemonError::DnsBind {
                protocol: "UDP",
                port,
                source,
            })?;
    let tcp_listener =
        TokioTcpListener::bind(address)
            .await
            .map_err(|source| DaemonError::DnsBind {
                protocol: "TCP",
                port,
                source,
            })?;

    Ok((udp_socket, tcp_listener))
}

#[cfg(unix)]
fn dns_bind_error_is_addr_in_use(error: &DaemonError) -> bool {
    matches!(
        error,
        DaemonError::DnsBind { source, .. } if source.kind() == io::ErrorKind::AddrInUse
    )
}

#[cfg(windows)]
async fn bind_assigned_dns_sockets(
    paths: &PvPaths,
    dns_repair: DnsRepair,
) -> Result<(TokioUdpSocket, TokioTcpListener)> {
    // NRPT selects an IP, never a port. Hold both sockets before asking the
    // helper to change policy. Isolated daemons use an ephemeral port.
    let port = if dns_repair == DnsRepair::Helper {
        53
    } else {
        0
    };
    if port != 0 {
        check_wildcard_binds(port)?;
    }
    let mut last_error = None;
    for ip in helper::resolver_addresses() {
        let bind = async {
            // Windows allocates consecutive ephemeral UDP ports, sometimes
            // inside a range reserved for TCP. Sample a fresh candidate for
            // each isolated attempt, leaving production NRPT fixed at 53.
            let port = if port == 0 {
                let mut bytes = [0; 2];
                getrandom::fill(&mut bytes).map_err(io::Error::other)?;
                let candidate = u16::from_ne_bytes(bytes) | 0xc000;
                check_wildcard_binds(candidate)?;
                candidate
            } else {
                port
            };
            let udp = TokioUdpSocket::bind((ip, port)).await?;
            let tcp = TokioTcpListener::bind(udp.local_addr()?).await?;
            Ok::<_, io::Error>((udp, tcp))
        };
        match bind.await {
            Ok((udp, tcp)) => {
                if dns_repair == DnsRepair::Helper {
                    helper::ensure_dns(ip).await?;
                }
                fs::write_sensitive_file(
                    &paths.run().join("dns-address"),
                    &udp.local_addr()?.to_string(),
                )?;
                return Ok((udp, tcp));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                ) =>
            {
                last_error = Some(error)
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::other(format!(
        "could not bind PV DNS on a loopback address at port {port}: {}",
        last_error.expect("the resolver address range is nonempty")
    ))
    .into())
}

#[cfg(windows)]
pub(crate) async fn keep_system_resolver(paths: &PvPaths) {
    let repair = async {
        let address: SocketAddrV4 = fs::read_to_string(&paths.run().join("dns-address"))?
            .parse()
            .map_err(io::Error::other)?;
        Ok::<_, DaemonError>(helper::ensure_dns(*address.ip()).await?)
    };
    match repair.await {
        Ok(true) => structured_log::dns_resolver_repaired(paths, 53),
        Ok(false) => {}
        Err(error) => structured_log::dns_resolver_not_repaired(paths, 53, &error.to_string()),
    }
}

#[cfg(windows)]
fn check_wildcard_binds(port: u16) -> io::Result<()> {
    // Same-account Winsock binds can shadow a wildcard listener on a
    // specific address. Probe the wildcard separately without listening.
    let address = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    drop(UdpSocket::bind(address)?);
    TcpSocket::new_v4()?.bind(address.into())
}

#[cfg(windows)]
pub fn dns_port_available(port: u16) -> bool {
    check_wildcard_binds(port).is_ok()
        && helper::resolver_addresses().any(|ip| {
            let address = SocketAddrV4::new(ip, port);
            UdpSocket::bind(address).is_ok() && TcpListener::bind(address).is_ok()
        })
}

fn response_bytes(request: &[u8]) -> Result<Vec<u8>> {
    let request = Message::from_vec(request)?;
    let mut response = Message::response(request.metadata.id, request.metadata.op_code);
    response.metadata.recursion_desired = request.metadata.recursion_desired;
    response.metadata.authoritative = true;
    response.metadata.recursion_available = false;
    response.metadata.response_code = ResponseCode::NoError;
    response.add_queries(request.queries.iter().cloned());

    let zone = Name::from_ascii("test.")?;
    let soa = Record::from_rdata(
        zone.clone(),
        DNS_TTL_SECONDS,
        RData::SOA(SOA::new(
            zone.clone(),
            Name::from_ascii("hostmaster.test.")?,
            1,
            5,
            5,
            5,
            DNS_TTL_SECONDS,
        )),
    );
    for query in &request.queries {
        if !is_test_name(query.name()) {
            continue;
        }
        if query.query_type() == RecordType::A {
            response.add_answer(Record::from_rdata(
                query.name().clone(),
                DNS_TTL_SECONDS,
                RData::A(A::new(127, 0, 0, 1)),
            ));
        } else if query.query_type() == RecordType::SOA && query.name() == &zone {
            response.add_answer(soa.clone());
        } else if response.authorities.is_empty() {
            // RFC 2308: authoritative NODATA needs the zone SOA for negative caching.
            response.add_authority(soa.clone());
        }
    }

    Ok(response.to_bytes()?)
}

async fn run_dns_resolver(
    udp_socket: TokioUdpSocket,
    tcp_listener: TokioTcpListener,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    let mut udp_buffer = vec![0; UDP_PACKET_BUFFER_BYTES];
    let mut tcp_connections = JoinSet::new();

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                tcp_connections.abort_all();
                while tcp_connections.join_next().await.is_some() {}

                return Ok(());
            }
            received = udp_socket.recv_from(&mut udp_buffer) => {
                // ICMP port unreachable for a previous reply can surface on
                // the next Windows receive after that client closed its socket.
                #[cfg(windows)]
                if matches!(&received, Err(error) if error.kind() == io::ErrorKind::ConnectionReset) {
                    continue;
                }
                let (length, address) = received?;
                handle_udp_datagram(&udp_socket, &udp_buffer[..length], address).await;
            }
            accepted = tcp_listener.accept() => {
                match accepted {
                    Ok((stream, _address)) => {
                        tcp_connections.spawn(handle_tcp_connection(stream));
                    }
                    Err(_error) => {
                        clock::poll(DNS_TCP_ACCEPT_ERROR_BACKOFF).await;
                    }
                }
            }
            joined = tcp_connections.join_next(), if !tcp_connections.is_empty() => {
                match joined {
                    Some(Ok(Ok(()))) | None => {}
                    Some(Ok(Err(_error))) => {}
                    Some(Err(error)) if error.is_panic() => return Err(error.into()),
                    Some(Err(_error)) => {}
                }
            }
        }
    }
}

async fn handle_udp_datagram(socket: &TokioUdpSocket, request: &[u8], address: SocketAddr) {
    let Ok(response) = response_bytes(request) else {
        return;
    };

    let _send_result = socket.send_to(&response, address).await;
}

async fn handle_tcp_connection(mut stream: TcpStream) -> Result<()> {
    let mut length_prefix = [0; 2];
    stream.read_exact(&mut length_prefix).await?;
    let request_length = usize::from(u16::from_be_bytes(length_prefix));
    let mut request = vec![0; request_length];
    stream.read_exact(&mut request).await?;

    let response = response_bytes(&request)?;
    let response_length = u16::try_from(response.len()).map_err(|_error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "DNS TCP response exceeded 65535 bytes",
        )
    })?;
    stream.write_all(&response_length.to_be_bytes()).await?;
    stream.write_all(&response).await?;
    stream.shutdown().await?;

    Ok(())
}

#[cfg(unix)]
pub fn dns_port_available(port: u16) -> bool {
    let address = SocketAddrV4::new(DNS_LISTEN_ADDRESS, port);
    let Ok(_udp_socket) = UdpSocket::bind(address) else {
        return false;
    };

    loopback_tcp_port_available(port)
}

fn is_test_name(name: &Name) -> bool {
    let ascii_name = name.to_ascii();
    let normalized_name = ascii_name.trim_end_matches('.').to_ascii_lowercase();

    normalized_name == "test" || normalized_name.ends_with(".test")
}

#[cfg(all(test, unix))]
mod tests {
    use insta::assert_debug_snapshot;
    use platform::ResolverFileState;

    use super::resolver_repair;

    /// The health tick repairs only a missing or stale PV configuration and logs anything else.
    #[test]
    fn the_health_tick_applies_only_missing_or_stale_resolver_configuration() {
        let path = || "/etc/resolver/test".into();
        let decisions = [
            ResolverFileState::Current {
                path: path(),
                port: 15353,
            },
            ResolverFileState::Missing { path: path() },
            ResolverFileState::Stale {
                path: path(),
                expected_port: Some(15353),
                actual_port: Some(15354),
            },
            ResolverFileState::Conflict { path: path() },
            ResolverFileState::Unreadable {
                path: path(),
                message: "permission denied".to_owned(),
            },
        ]
        .map(|state| (format!("{state:?}"), resolver_repair(&state)));

        assert_debug_snapshot!(decisions);
    }
}
