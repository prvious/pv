#![cfg(windows)]

#[path = "windows/databases.rs"]
mod databases;

use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use std::time::Duration;

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use daemon::{
    HostIntegration, MonitorCleanup, MonitorStart, MonitorStop, RunningDaemon, RuntimeCatalog,
    StopSignal,
};
use hickory_proto::op::{Message, MessageType, OpCode, Query};
use hickory_proto::rr::{Name, RData, RecordType};
use hickory_proto::serialize::binary::BinEncodable;
use platform::clock::{self, Limit};
use platform::windows::powershell;
use state::testing::initialized_home;
use state::{MonitorReservation, PvPaths, fs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

const DEADLINE: Limit = Limit::new("Windows integration", Duration::from_secs(15));

#[tokio::test]
async fn a_wildcard_listener_prevents_claiming_the_dns_port() -> Result<()> {
    let udp = UdpSocket::bind("0.0.0.0:0").await?;
    assert!(!daemon::dns_port_available(udp.local_addr()?.port()));
    let tcp = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    assert!(!daemon::dns_port_available(tcp.local_addr()?.port()));
    Ok(())
}

#[tokio::test]
async fn daemon_serves_private_requests_and_dns_on_both_transports() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let daemon = RunningDaemon::start_with_catalog(
        paths.clone(),
        HostIntegration::isolated([0, 0]),
        RuntimeCatalog::without_adapters()?,
    )
    .await?;
    let check = async {
        daemon::health(&paths).await?;
        let address: SocketAddrV4 =
            fs::read_to_string(&paths.run().join("dns-address"))?.parse()?;
        assert!(address.ip().is_loopback());
        let mut request = Message::new(42, MessageType::Query, OpCode::Query);
        request.add_query(Query::query(
            Name::from_ascii("api.example.test.")?,
            RecordType::A,
        ));
        let bytes = request.to_bytes()?;
        let udp = UdpSocket::bind("127.0.0.1:0").await?;
        udp.connect(address).await?;
        udp.send(&[0xff; 4096]).await?;
        udp.send(&bytes).await?;
        let mut reply = [0; 512];
        let count = udp.recv(&mut reply).await?;
        let response = Message::from_vec(&reply[..count])?;
        assert_eq!(response.answers.len(), 1);
        assert!(matches!(&response.answers[0].data, RData::A(ip) if ip.0.is_loopback()));
        let mut tcp = TcpStream::connect(address).await?;
        tcp.write_u16(u16::try_from(bytes.len())?).await?;
        tcp.write_all(&bytes).await?;
        let mut buffer = vec![0; usize::from(tcp.read_u16().await?)];
        tcp.read_exact(&mut buffer).await?;
        assert_eq!(buffer, &reply[..count]);
        Ok::<_, anyhow::Error>(())
    };
    let result = clock::timeout(&DEADLINE, check).await;
    daemon.shutdown().await?;
    result??;
    assert!(daemon::health(&paths).await.is_err());
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "locate the compiled monitor example next to the integration test binary"
)]
fn monitor_example() -> Result<Utf8PathBuf> {
    let test = Utf8PathBuf::try_from(std::env::current_exe()?)?;
    test.ancestors()
        .skip(1)
        .map(|directory| directory.join("examples/pv-monitor.exe"))
        .find(|binary| binary.is_file())
        .context("build the pv-monitor example first")
}

struct Cleanup<'a> {
    paths: &'a PvPaths,
    subject: &'a str,
    stop: MonitorStop,
    released: bool,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        // The monitor survives the test runtime. Use an independent runtime
        // to clean up even during unwinding or after the first stop timed out.
        std::thread::scope(|scope| {
            let _cleanup = scope
                .spawn(|| {
                    let _result: Result<()> = daemon::block_on(async {
                        clock::timeout(&DEADLINE, async {
                            let _stop =
                                daemon::stop_monitor(self.paths, self.subject, self.stop).await;
                            daemon::release_monitor(self.paths, self.subject).await
                        })
                        .await??;
                        Ok(())
                    });
                })
                .join();
        });
    }
}

#[tokio::test]
async fn independent_monitor_owns_the_runtime_and_releases_only_after_stop() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let subject = "gateway";
    let stop = MonitorStop {
        signal: StopSignal::Terminate,
        grace_ms: 500,
    };
    let log = paths.logs().join("runtime.log");
    let request = MonitorStart {
        subject: subject.to_owned(),
        command: Utf8PathBuf::try_from(powershell()?)?,
        arguments: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            "[Console]::WriteLine($env:PV_MARKER); Start-Sleep -Seconds 30".into(),
        ],
        private_environment: BTreeMap::from([("PV_MARKER".into(), "startup succeeded".into())]),
        log_path: log.clone(),
        fallback_stop: stop,
        lifeline_fd: None,
    };
    let monitor = monitor_example()?;
    let running = daemon::start_monitor(&paths, &monitor, request.clone()).await?;
    let mut cleanup = Cleanup {
        paths: &paths,
        subject,
        stop,
        released: false,
    };
    let check = async {
        assert_ne!(running.monitor_pid, std::process::id());
        assert_eq!(daemon::monitor_state(&paths, subject).await?, running);
        assert!(
            daemon::start_monitor(&paths, &monitor, request)
                .await
                .is_err()
        );
        assert!(daemon::release_monitor(&paths, subject).await.is_err());
        while fs::read_to_string(&log)?.trim() != "startup succeeded" {
            clock::poll(Duration::from_millis(20)).await;
        }
        assert_eq!(
            daemon::live_runtime(&paths, subject)?
                .context("runtime missing")?
                .runtime_pid,
            running.runtime_pid
        );
        Ok::<_, anyhow::Error>(())
    };
    let checked = clock::timeout(&DEADLINE, check).await;
    let stopped = clock::timeout(&DEADLINE, daemon::stop_monitor(&paths, subject, stop)).await??;
    assert_eq!(stopped.cleanup, MonitorCleanup::Complete);
    daemon::release_monitor(&paths, subject).await?;
    cleanup.released = true;
    MonitorReservation::require_none_held(&paths)?;
    assert_eq!(daemon::live_runtime(&paths, subject)?, None);
    assert_eq!(
        platform::inspect_process_start_identity(running.runtime_pid)?,
        None
    );
    checked??;
    Ok(())
}
