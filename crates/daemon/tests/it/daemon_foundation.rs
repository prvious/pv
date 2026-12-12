use anyhow::{Context, Result, anyhow, bail, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use daemon::DaemonError;
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{DNSClass, Name, RData, RecordType};
use hickory_proto::serialize::binary::BinEncodable;
use insta::{Settings, assert_debug_snapshot};
use platform::clock::{self, real};
#[cfg(target_os = "macos")]
use platform::{KeychainCertificate, KeychainTrustResult, PlatformError, SystemTrustInspector};
use pv_fake::{EventKind, FakeSettings, InstalledFake, Pause, Persona};
use rusqlite::{Connection, params};
#[cfg(unix)]
use rustix::process::getpgid;
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Value, json};
use state::{
    DNS_PREFERRED_PORT, Database, JobRecord, JobStatus, JobsLock, LinkProjectInput, PortOwner,
    PortRequest, PvPaths, RUNTIME_PORT_FALLBACK_END, RUNTIME_PORT_FALLBACK_START,
    RuntimeObservedStatus, RuntimeSubject, StateError, UpdateLock,
};
use std::future::Future;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::process::Stdio;
use std::str::FromStr;
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket, UnixListener, UnixStream};
#[cfg(target_os = "linux")]
use tokio::task::spawn_blocking;

const EXPECTED_DNS_TTL_SECONDS: u32 = 5;
const JOB_STATUS_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const RUNTIME_READINESS: clock::Limit =
    clock::Limit::new("test runtime readiness", Duration::from_secs(5));
const JOB_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const REQUEST_LINES_TIMEOUT: Duration = Duration::from_secs(30);
const TARGETED_SCENARIO_TIMEOUT: Duration = Duration::from_secs(60);
const TEST_ARTIFACT_MANIFEST_URL: &str = "https://artifacts.example.test/manifest.json";
const EMPTY_ARTIFACT_MANIFEST: &str = r#"
{
  "schema_version": 1,
  "minimum_pv_version": "0.1.0",
  "resources": []
}
"#;
const CADDY_ARTIFACT_MANIFEST: &str = r#"
{
  "schema_version": 1,
  "minimum_pv_version": "0.1.0",
  "resources": [
    {
      "name": "caddy",
      "default_track": "2",
      "tracks": [
        {
          "name": "2",
          "artifacts": [
            {
              "artifact_version": "2.11.4-pv1",
              "upstream_version": "2.11.4",
              "pv_build_revision": "1",
              "platform": "any",
              "url": "https://artifacts.example.test/caddy-2.11.4-pv1-any.tar.gz",
              "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
              "size": 1,
              "published_at": "2026-06-08T00:00:00Z"
            }
          ]
        }
      ]
    }
  ]
}
"#;

const FALLBACK_SUBPROCESS_HOME: &str = "PV_DAEMON_FALLBACK_SUBPROCESS_HOME";
const FALLBACK_SUBPROCESS_RELEASE: &str = "PV_DAEMON_FALLBACK_SUBPROCESS_RELEASE";
#[cfg(unix)]
#[tokio::test]
async fn socket_protocol_streams_job_progress_and_persists_final_status() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    seed_foundation_caddy(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    gateway_guard.attach_daemon(daemon);

    let lines_result = async {
        wait_for_succeeded_job_id(&paths, "job_000001").await?;
        request_lines(
            &paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "run_job",
                "kind": "reconcile",
                "scope": "system",
            }),
        )
        .await
    }
    .await;

    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let lines = propagate_after_cleanup(lines_result, cleanup_result)?;

    let database = Database::open(&paths)?;
    let jobs = database.recent_jobs()?;
    let job_id = jobs
        .iter()
        .find(|job| job.kind == "reconcile" && job.scope == "system")
        .map(|job| job.id.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing system reconciliation job"))?;
    let log = state::fs::read_to_string(&paths.daemon_log())?;
    let mut phase_events = log
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|event| {
            event["event"] == "reconciliation_phase_completed" && event["job_id"] == job_id
        })
        .collect::<Vec<_>>();
    for event in &mut phase_events {
        assert!(event["elapsed_ms"].as_u64().is_some());
        if event["phase"] == "finalization" {
            assert!(event["total_execution_ms"].as_u64().is_some());
        }
        if let Some(record) = event.as_object_mut() {
            for field in ["timestamp", "job_id", "elapsed_ms", "total_execution_ms"] {
                record.remove(field);
            }
        }
    }
    assert_debug_snapshot!("system_reconciliation_phases", phase_events);

    assert_with_normalized_timestamps(
        "socket_protocol_streams_job_progress_and_persists_final_status",
        (lines, jobs),
    )?;

    Ok(())
}

#[tokio::test]
async fn gateway_lookup_failure_streams_and_records_failed_gateway_phase() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "2.11.4-pv1",
        &paths.resources().join("caddy/2/releases/missing"),
    )?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    wait_for_job_scope_status(&paths, "system", JobStatus::Failed).await?;
    let response = request_lines(
        &paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "run_job",
            "kind": "reconcile",
            "scope": "resource:caddy:2",
        }),
    )
    .await;
    daemon.shutdown().await?;
    let lines = response?;

    let job = database
        .recent_jobs()?
        .into_iter()
        .find(|job| job.scope == "resource:caddy:2")
        .ok_or_else(|| anyhow!("missing Gateway reconciliation job"))?;
    assert_eq!(job.status, JobStatus::Failed);

    let selected_events = lines
        .iter()
        .filter(|event| {
            (event["type"] == "progress" && event["message"] == "gateway")
                || event["type"] == "job_failed"
        })
        .collect::<Vec<_>>();
    let selected_sequence = selected_events
        .iter()
        .map(|event| {
            if event["type"] == "progress" {
                "gateway"
            } else {
                "job_failed"
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(selected_sequence, ["gateway", "job_failed"]);
    for event in selected_events {
        assert_eq!(event["job_id"], job.id);
    }

    let log = state::fs::read_to_string(&paths.daemon_log())?;
    let phases = log
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|event| {
            event["event"] == "reconciliation_phase_completed"
                && event["job_id"] == job.id
                && event["phase"] == "gateway"
        })
        .map(|event| {
            assert!(event["elapsed_ms"].as_u64().is_some());
            (
                event["phase"].clone(),
                event["subject"].clone(),
                event["outcome"].clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_debug_snapshot!(phases, @r#"
    [
        (
            String("gateway"),
            String("gateway"),
            String("failed"),
        ),
    ]
    "#);

    Ok(())
}

#[tokio::test]
async fn invalid_job_requests_return_errors_without_recording_jobs() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let jobs_lock = JobsLock::acquire(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;

    let mut replies = Vec::new();
    let long_scope = format!("project:{}:", "x".repeat(256));
    for (kind, scope) in [
        ("unsupported", "system"),
        ("reconcile", "project:"),
        ("reconcile", long_scope.as_str()),
        ("update", "project:project_1"),
    ] {
        replies.push(
            request_lines(
                &paths,
                json!({
                    "protocol_version": daemon::PROTOCOL_VERSION,
                    "command": "run_job",
                    "kind": kind,
                    "scope": scope,
                }),
            )
            .await?,
        );
    }
    let client_paths = paths.clone();
    let (client_result, health) = tokio::task::spawn_blocking(move || {
        (
            daemon::submit_job_blocking(client_paths.clone(), "unsupported", "system"),
            daemon::health_blocking(client_paths),
        )
    })
    .await?;

    daemon.shutdown().await?;
    drop(jobs_lock);

    assert!(Database::open(&paths)?.recent_jobs()?.is_empty());
    health?;
    assert_debug_snapshot!(replies);
    assert!(matches!(
        client_result,
        Err(daemon::DaemonError::DaemonRejected { message })
            if message == "unsupported daemon job `unsupported`; if PV was updated, run `pv daemon:restart`"
    ));

    Ok(())
}

#[tokio::test]
async fn update_locks_delay_startup_reconciliation_but_keep_health_available() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let _admission = state::RuntimeLifecycleLock::acquire_shared(&paths)
        .context("acquiring the fixture runtime lifecycle lock")?;
    let _helper = state::HelperLifecycleLock::acquire(&paths)
        .context("acquiring the fixture helper lifecycle lock")?;
    seed_foundation_caddy(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;
    let update_lock = UpdateLock::acquire(&paths).context("acquiring the initial update lock")?;
    let jobs_lock = JobsLock::acquire(&paths).context("acquiring the initial jobs lock")?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host)
            .await
            .context("starting the fixture daemon")?;
    gateway_guard.attach_daemon(daemon);

    let result = async {
        let run_job_lines = request_lines(
            &paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "run_job",
                "kind": "reconcile",
                "scope": "system",
            }),
        )
        .await?;
        let health_lines = request_lines(
            &paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "health",
            }),
        )
        .await?;
        let update_check_lines = request_lines(
            &paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "managed_resource_update_check",
            }),
        )
        .await?;

        assert!(Database::open(&paths)?.recent_jobs()?.is_empty());

        drop(jobs_lock);
        drop(update_lock);
        wait_for_succeeded_job_scope(&paths, "system").await?;

        let database = Database::open(&paths)?;
        let run_job_lines =
            normalize_lock_path(run_job_lines, paths.jobs_lock().as_str(), "<jobs-lock>");
        let update_check_lines = normalize_lock_path(
            update_check_lines,
            paths.update_lock().as_str(),
            "<update-lock>",
        );

        Ok::<_, anyhow::Error>((
            run_job_lines,
            health_lines,
            update_check_lines,
            database.recent_jobs()?,
        ))
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let snapshot = propagate_after_cleanup(result, cleanup_result)?;

    assert_with_normalized_timestamps(
        "update_locks_delay_startup_reconciliation_but_keep_health_available",
        snapshot,
    )
}

#[tokio::test]
async fn exclusive_lifecycle_admission_blocks_daemon_before_layout_creation() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let _admission = state::RuntimeLifecycleLock::acquire_exclusive(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    assert!(
        matches!(daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await,
        Err(daemon::DaemonError::State(state::StateError::CoordinationLockHeld { path }))
            if path == paths.runtime_lifecycle_lock())
    );
    assert!(!state::fs::path_entry_exists(paths.root())?);
    Ok(())
}

#[tokio::test]
async fn daemon_shutdown_cancels_startup_reconciliation_waiting_for_jobs_lock() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let jobs_lock = JobsLock::acquire(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;

    real::timeout(Duration::from_secs(1), daemon.shutdown()).await??;
    drop(jobs_lock);
    clock::poll(Duration::from_millis(100)).await;

    let _jobs_lock = JobsLock::acquire(&paths)?;
    assert!(Database::open(&paths)?.recent_jobs()?.is_empty());

    Ok(())
}

#[tokio::test]
async fn daemon_shutdown_drains_active_startup_reconciliation() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let (caddy, release_validation) = seed_barrier_foundation_caddy(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    let result = async {
        pv_fake::seed_dns_port(&paths)?;
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon =
            daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host)
                .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_fake_hold(&caddy).await?;
        wait_for_job_scope_status(&paths, "system", JobStatus::Running).await?;

        let shutdown_was_pending = {
            let mut shutdown = Box::pin(gateway_guard.shutdown_daemon());
            let early_shutdown = real::timeout(Duration::from_millis(100), &mut shutdown).await;
            state::fs::write_sensitive_file(&release_validation, "release\n")?;
            match early_shutdown {
                Ok(result) => {
                    result?;
                    false
                }
                Err(_) => {
                    real::timeout(Duration::from_secs(5), shutdown)
                        .await
                        .context("waiting for startup reconciliation during daemon shutdown")??;
                    true
                }
            }
        };

        let job = wait_for_succeeded_job_scope(&paths, "system").await?;
        assert!(shutdown_was_pending);
        assert_eq!(job.status, JobStatus::Succeeded);
        assert_eq!(job.error, None);
        assert!(fake_ran_after_hold(&caddy)?);
        assert!(paths.gateway_runtime_metadata().exists());

        Ok::<(), anyhow::Error>(())
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    propagate_after_cleanup(result, cleanup_result)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "run by seeded_gateway_drop_does_not_block_current_thread_runtime"]
async fn seeded_gateway_drop_current_thread_inner() -> Result<()> {
    let host = crate::host::test_host()?;
    let home = std::env::vars_os()
        .find_map(|(key, value)| (key == FALLBACK_SUBPROCESS_HOME).then_some(value))
        .ok_or_else(|| anyhow!("nested fallback subprocess home was missing"))?;
    let home = Utf8PathBuf::from_path_buf(home.into())
        .map_err(|path| anyhow!("nested fallback subprocess home is not UTF-8: {path:?}"))?;
    let release = std::env::vars_os()
        .find_map(|(key, value)| (key == FALLBACK_SUBPROCESS_RELEASE).then_some(value))
        .ok_or_else(|| anyhow!("nested fallback subprocess release path was missing"))?;
    let release = Utf8PathBuf::from_path_buf(release.into()).map_err(|path| {
        anyhow!("nested fallback subprocess release path is not UTF-8: {path:?}")
    })?;
    wait_for_path(&release).await?;
    let paths = PvPaths::for_home(home);
    let caddy = seed_foundation_caddy_with(
        &paths,
        FakeSettings {
            descendant: true,
            ..FakeSettings::default()
        },
    )?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    gateway_guard.attach_daemon(daemon);
    wait_for_succeeded_job_scope(&paths, "system").await?;
    state::fs::write_sensitive_file(
        &paths.run().join("captured-gateway-leader.pid"),
        &recorded_runtime_pid(&paths.gateway_runtime_metadata())?
            .as_raw_pid()
            .to_string(),
    )?;
    // The outer test reads these records after this process is gone.
    let gateway_descendant = wait_for_runtime_descendant(&caddy).await?;
    state::fs::write_sensitive_file(
        &paths.run().join("gateway-descendant.pid"),
        &gateway_descendant.as_raw_pid().to_string(),
    )?;

    let project_path = paths.home().join("validator-project");
    let (project_id, _worker_port) =
        seed_foundation_php_project_after_caddy(&paths, &project_path, "php: \"8.4\"\n")?;
    let (worker, _release_validation) = install_worker_validation_barrier(&paths, false)?;
    let request_paths = paths.clone();
    let _request_task = tokio::spawn(async move {
        request_lines(
            &request_paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "run_job",
                "kind": "reconcile",
                "scope": format!("project:{project_id}"),
            }),
        )
        .await
    });
    let validation = wait_for_held_validation(&worker).await?;
    let validation_group = captured_validation_process_group(validation.leader)?;
    for (record, value) in [
        (
            "worker-validation-group.pid",
            validation_group.as_raw_pid().to_string(),
        ),
        (
            "worker-validation-descendant.pid",
            validation.descendant.as_raw_pid().to_string(),
        ),
        (
            "worker-validation-root-candidate.path",
            validation.root_candidate.to_string(),
        ),
        (
            "worker-validation-fragment-candidate.path",
            validation.fragment_candidate.to_string(),
        ),
    ] {
        state::fs::write_sensitive_file(&paths.run().join(record), &value)?;
    }
    state::fs::write_sensitive_file(&paths.run().join("nested-fallback-ready"), "ready\n")?;
    wait_for_path(&paths.run().join("nested-fallback-release")).await?;

    Err(anyhow!("seeded gateway fallback sentinel"))
}

fn assert_job_has_no_coverage(paths: &PvPaths, job_id: &str) -> Result<()> {
    let coverage_count = Connection::open(paths.db().as_std_path())?.query_row(
        "SELECT COUNT(*) FROM job_diagnostic_outcomes WHERE job_id = ?1 AND outcome = 'success'",
        [job_id],
        |row| row.get::<_, i64>(0),
    )?;
    assert_eq!(coverage_count, 0);

    Ok(())
}

fn recorded_runtime_pid(metadata_path: &Utf8Path) -> Result<Pid> {
    let record: serde_json::Value =
        serde_json::from_str(&state::fs::read_to_string(metadata_path)?)?;
    let raw_pid = record["pid"]
        .as_i64()
        .ok_or_else(|| anyhow!("runtime record {metadata_path} has no pid"))?;
    let raw_pid = i32::try_from(raw_pid)?;
    Pid::from_raw(raw_pid).ok_or_else(|| anyhow!("invalid recorded runtime pid {raw_pid}"))
}

#[cfg(unix)]
fn captured_validation_process_group(leader: Pid) -> Result<Pid> {
    Ok(getpgid(Some(leader))?)
}

#[cfg(not(unix))]
fn captured_validation_process_group(leader: Pid) -> Result<Pid> {
    Ok(leader)
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct FakeOpenSslCaHost {
    directory: Utf8PathBuf,
    certificate: KeychainCertificate,
    hashes: AtomicUsize,
    repairs: AtomicUsize,
}

#[cfg(target_os = "macos")]
impl SystemTrustInspector for FakeOpenSslCaHost {
    fn trusted_certificates(&self) -> Result<Vec<KeychainCertificate>, PlatformError> {
        Ok(vec![self.certificate.clone()])
    }
}

#[cfg(target_os = "macos")]
impl daemon::OpenSslCaHost for FakeOpenSslCaHost {
    fn directory(&self) -> &Utf8Path {
        &self.directory
    }

    fn subject_hash(&self, certificate: &Utf8Path) -> Result<String, PlatformError> {
        self.hashes.fetch_add(1, Ordering::Relaxed);
        platform::openssl_ca_subject_hash(certificate)
    }

    fn repair(&self, fingerprint: &str) -> Result<(), PlatformError> {
        assert_eq!(fingerprint, self.certificate.metadata.fingerprint);
        match self.repairs.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => Err(PlatformError::PrivilegedHelperUnavailable),
            _ => Err(PlatformError::PrivilegedHelperProtocolMismatch {
                expected: platform::HELPER_PROTOCOL_VERSION,
                actual: 4,
            }),
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn openssl_ca_health_caches_hash_and_reports_repair_transitions() -> Result<()> {
    let clock = clock::install_fake_for_test();
    let scratch = tempdir()?;
    let paths = PvPaths::for_home(scratch.path().join("home"));
    seed_foundation_caddy(&paths)?;
    let ca = platform::generate_local_ca()?;
    state::fs::write_sensitive_file(&paths.ca_certificate(), &ca.certificate_pem)?;
    state::fs::write_sensitive_file(&paths.ca_private_key(), &ca.private_key_pem)?;
    let openssl = Arc::new(FakeOpenSslCaHost {
        directory: scratch.path().join("certs"),
        certificate: KeychainCertificate {
            metadata: ca.metadata,
            trust: KeychainTrustResult::TrustRoot,
        },
        hashes: AtomicUsize::new(0),
        repairs: AtomicUsize::new(0),
    });
    let mut host = crate::host::test_host()?;
    host.openssl_ca = Some(openssl.clone());
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    gateway_guard.attach_daemon(daemon);

    let result = async {
        for tick in 0..5 {
            clock
                .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
                .await?;
            // The next scheduled wait proves this observation has finished.
            real::timeout(JOB_STATUS_WAIT_TIMEOUT, async {
                while !clock.is_waiting(&daemon::RUNTIME_HEALTH_SCAN) {
                    clock::poll(JOB_STATUS_POLL_INTERVAL).await;
                }
            })
            .await?;
            if tick == 2 {
                let hash = platform::openssl_ca_subject_hash(&paths.ca_certificate())?;
                state::fs::write_sensitive_file(
                    &openssl.directory.join(format!("{hash}.0")),
                    &ca.certificate_pem,
                )?;
            }
        }

        let log = state::fs::read_to_string(&paths.daemon_log())?;
        let events = log
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|event| {
                matches!(
                    event["event"].as_str(),
                    Some("openssl_ca_not_repaired" | "openssl_ca_repair_failure_cleared")
                )
            })
            .map(|event| (event["event"].clone(), event["error"].clone()))
            .collect::<Vec<_>>();
        Ok::<_, anyhow::Error>(events)
    }
    .await;
    let cleanup = gateway_guard.shutdown_and_cleanup().await;
    let events = propagate_after_cleanup(result, cleanup)?;

    assert_eq!(openssl.repairs.load(Ordering::Relaxed), 3);
    assert_eq!(
        events,
        [
            (
                json!("openssl_ca_not_repaired"),
                json!(PlatformError::PrivilegedHelperUnavailable.to_string())
            ),
            (
                json!("openssl_ca_not_repaired"),
                json!(
                    PlatformError::PrivilegedHelperProtocolMismatch {
                        expected: platform::HELPER_PROTOCOL_VERSION,
                        actual: 4,
                    }
                    .to_string()
                )
            ),
            (json!("openssl_ca_repair_failure_cleared"), Value::Null),
        ]
    );
    assert_eq!(openssl.hashes.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn runtime_health_scanning_waits_for_startup_completion() -> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    seed_foundation_caddy(&paths)?;
    let jobs_lock = JobsLock::acquire(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host.clone())
            .await?;
    gateway_guard.attach_daemon(daemon);
    let health_lines = request_lines(
        &paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "health",
        }),
    )
    .await?;
    assert_eq!(health_lines[0]["status"], json!("ok"));

    // Startup can't finish while the test holds the jobs lock, so no scan may be scheduled yet.
    let scan_scheduled_during_startup = clock.is_waiting(&daemon::RUNTIME_HEALTH_SCAN);
    let jobs_during_startup = Database::open(&paths)?.recent_jobs()?;
    drop(jobs_lock);

    let operation_result = async {
        wait_for_succeeded_job_scope(&paths, "system").await?;
        clock::poll(Duration::from_millis(100)).await;
        let supervisor = daemon::ProcessSupervisor::new(paths.clone());
        let gateway = supervisor
            .adopt_recorded(&paths.gateway_runtime_metadata())?
            .ok_or_else(|| anyhow!("Gateway was not running after startup"))?;
        let gateway_pid = gateway.pid();
        gateway.stop(Duration::from_secs(1)).await?;

        let jobs_before_first_scan = Database::open(&paths)?.recent_jobs()?;
        // The first scan records the failure; recovery runs on the 1 s retry scan.
        clock
            .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
            .await?;
        clock
            .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
            .await?;
        wait_for_succeeded_job_scope(&paths, "resource:caddy:2").await?;
        let recovered_gateway = supervisor
            .adopt_recorded(&paths.gateway_runtime_metadata())?
            .ok_or_else(|| anyhow!("health recovery did not restart the Gateway"))?;
        let (http_port, _https_port) = host.gateway_listeners.ports();
        daemon::wait_for_readiness(
            daemon::ReadinessCheck::Http {
                host: "127.0.0.1".to_owned(),
                port: http_port,
                path: "/__pv/health".to_owned(),
            },
            &RUNTIME_READINESS,
        )
        .await?;

        Ok::<_, anyhow::Error>((
            jobs_during_startup,
            jobs_before_first_scan,
            gateway_pid,
            recovered_gateway.pid(),
        ))
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let (jobs_during_startup, jobs_before_first_scan, gateway_pid, recovered_gateway_pid) =
        propagate_after_cleanup(operation_result, cleanup_result)?;

    assert!(!scan_scheduled_during_startup);
    assert!(jobs_during_startup.is_empty());
    assert_eq!(jobs_before_first_scan.len(), 1);
    assert_eq!(jobs_before_first_scan[0].scope, "system");
    assert_ne!(recovered_gateway_pid, gateway_pid);

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_shutdown_joins_health_triggered_worker_recovery() -> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project_path = tempdir.path().join("project");
    let (project_id, worker_port) =
        seed_foundation_php_project(&paths, &project_path, "php: \"8.4\"\n")?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    gateway_guard.attach_daemon(daemon);
    wait_for_succeeded_job_scope(&paths, "system").await?;
    wait_for_seeded_worker(&paths, "8.4", worker_port).await?;
    let (worker_fake, release_validation) = install_worker_validation_barrier(&paths, true)?;
    let supervisor = daemon::ProcessSupervisor::new(paths.clone());
    let worker = supervisor
        .adopt_recorded(&paths.worker_runtime_metadata("8.4"))?
        .ok_or_else(|| anyhow!("worker was not running before health recovery"))?;
    worker.stop(Duration::from_secs(1)).await?;
    state::fs::remove_file_if_exists(&paths.worker_runtime_metadata("8.4"))?;

    // The first scan records the failure; recovery runs on the 1 s retry scan.
    clock
        .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
        .await?;
    clock
        .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
        .await?;
    wait_for_fake_hold(&worker_fake).await?;
    let job =
        wait_for_job_scope_status(&paths, &format!("project:{project_id}"), JobStatus::Running)
            .await?;

    let daemon = gateway_guard
        .daemon
        .take()
        .ok_or_else(|| anyhow!("daemon was not attached before health recovery shutdown"))?;
    let mut shutdown_task = tokio::spawn(daemon.shutdown());
    let early_shutdown = real::timeout(Duration::from_millis(100), &mut shutdown_task).await;
    let shutdown_completed_before_recovery = early_shutdown.is_ok();
    state::fs::write_sensitive_file(&release_validation, "release\n")?;
    match early_shutdown {
        Ok(result) => result??,
        Err(_elapsed) => shutdown_task.await??,
    }
    let job = wait_for_job_id_status(&paths, &job.id, JobStatus::Failed).await?;
    assert!(
        job.error
            .as_deref()
            .is_some_and(|error| error.contains("FrankenPHP config validation failed"))
    );
    assert_job_has_no_coverage(&paths, &job.id)?;
    clock::poll(Duration::from_millis(100)).await;
    assert!(!fake_ran_after_hold(&worker_fake)?);
    assert!(!paths.worker_runtime_metadata("8.4").exists());
    gateway_guard.shutdown_and_cleanup().await?;
    assert!(!shutdown_completed_before_recovery);

    Ok(())
}

struct BlockedStartupDownloadClient {
    started: Arc<AtomicBool>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl resources::ResourceHttpClient for BlockedStartupDownloadClient {
    fn get_text(&self, _url: &str) -> resources::Result<String> {
        Ok(CADDY_ARTIFACT_MANIFEST.to_owned())
    }

    fn download(&self, url: &str, _writer: &mut dyn io::Write) -> resources::Result<()> {
        self.started.store(true, Ordering::SeqCst);
        self.release
            .lock()
            .map_err(|error| error.to_string())
            .and_then(|receiver| {
                receiver
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|error| error.to_string())
            })
            .map_err(|reason| resources::ResourcesError::HttpRequestFailed {
                url: url.to_owned(),
                reason,
            })?;
        Err(resources::ResourcesError::HttpStatusFailed {
            url: url.to_owned(),
            status_code: 404,
        })
    }
}

#[tokio::test]
async fn daemon_shutdown_keeps_jobs_lock_until_blocking_install_finishes() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let started = Arc::new(AtomicBool::new(false));
    let (release, blocked) = mpsc::channel();
    let client = BlockedStartupDownloadClient {
        started: Arc::clone(&started),
        release: Mutex::new(blocked),
    };
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters_with_manifest_client(
            paths.clone(),
            host,
            TEST_ARTIFACT_MANIFEST_URL,
            client,
        )
        .await?;
    real::timeout(Duration::from_secs(5), async {
        while !started.load(Ordering::SeqCst) {
            clock::poll(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let mut shutdown = Box::pin(daemon.shutdown());
    let early_shutdown = real::timeout(Duration::from_millis(100), &mut shutdown).await;
    let jobs_lock_held = matches!(
        JobsLock::acquire(&paths),
        Err(state::StateError::CoordinationLockHeld { .. })
    );
    release.send(())?;
    let shutdown_was_pending = match early_shutdown {
        Ok(result) => {
            result?;
            false
        }
        Err(_) => {
            real::timeout(Duration::from_secs(5), shutdown).await??;
            true
        }
    };
    let job = wait_for_job_scope_status(&paths, "system", JobStatus::Failed).await?;
    let _jobs_lock = JobsLock::acquire(&paths)?;
    assert_debug_snapshot!((shutdown_was_pending, jobs_lock_held, job.status, job.error), @r#"
    (
        true,
        true,
        Failed,
        Some(
            "Managed Resource default installs failed: caddy 2: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/caddy-2.11.4-pv1-any.tar.gz`",
        ),
    )
    "#);
    Ok(())
}

#[tokio::test]
async fn startup_reconciliation_starts_then_adopts_gateway_across_daemon_restart() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    seed_foundation_caddy(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    let result = async {
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon = daemon::RunningDaemon::start_without_managed_resource_adapters(
            paths.clone(),
            host.clone(),
        )
        .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_succeeded_job_id(&paths, "job_000001").await?;
        let initial_pid = recorded_runtime_pid(&paths.gateway_runtime_metadata())?
            .as_raw_pid()
            .to_string();

        gateway_guard.shutdown_daemon().await?;

        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon =
            daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host)
                .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_succeeded_job_id(&paths, "job_000002").await?;
        let adopted_pid = recorded_runtime_pid(&paths.gateway_runtime_metadata())?
            .as_raw_pid()
            .to_string();
        let jobs = Database::open(&paths)?.recent_jobs()?;

        Ok::<_, anyhow::Error>((initial_pid, adopted_pid, jobs))
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let (initial_pid, adopted_pid, jobs) = propagate_after_cleanup(result, cleanup_result)?;

    assert_eq!(adopted_pid, initial_pid);
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().all(|job| {
        job.kind == "reconcile" && job.scope == "system" && job.status == JobStatus::Succeeded
    }));

    Ok(())
}

/// The Gateway's monitor hands it the daemon's listeners at fds 3 and 4, and the Gateway serves
/// them through reloads by later daemons, which adopt it without listeners of their own. No other
/// runtime, and no `validate` run, inherits them.
#[tokio::test]
async fn only_the_gateway_inherits_the_listeners_and_serves_them_through_reloads() -> Result<()> {
    let host = crate::host::test_host()?;
    let (http_port, https_port) = host.gateway_listeners.ports();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let caddy = seed_foundation_caddy(&paths)?;
    seed_foundation_php_project_after_caddy(
        &paths,
        &tempdir.path().join("project"),
        "php: \"8.4\"\n",
    )?;
    let worker = pv_fake::install(&foundation_worker_executable(&paths), Persona::FrankenPhp)?;
    let second_project = tempdir.path().join("second");
    state::fs::write_sensitive_file(&second_project.join("pv.yml"), "php: \"8.4\"\n")?;
    pv_fake::seed_dns_port(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    let result = async {
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon = daemon::RunningDaemon::start_without_managed_resource_adapters(
            paths.clone(),
            host.clone(),
        )
        .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_succeeded_job_id(&paths, "job_000001").await?;
        let started_pid = recorded_runtime_pid(&paths.gateway_runtime_metadata())?;

        // Linking and unlinking a Project each make the next daemon reload the Gateway.
        gateway_guard.shutdown_daemon().await?;
        let second = Database::open(&paths)?
            .link_project(LinkProjectInput {
                path: second_project.clone(),
                original_path: second_project.clone(),
                primary_hostname: "second.test".to_owned(),
                config_path: second_project.join("pv.yml"),
                desired_php_track: None,
            })?
            .project;
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon = daemon::RunningDaemon::start_without_managed_resource_adapters(
            paths.clone(),
            host.clone(),
        )
        .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_succeeded_job_id(&paths, "job_000002").await?;
        gateway_guard.shutdown_daemon().await?;
        Database::open(&paths)?.unlink_project(&second.id)?;
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon =
            daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host)
                .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_succeeded_job_id(&paths, "job_000003").await?;
        daemon::wait_for_readiness(
            daemon::gateway::gateway_readiness_check(
                http_port,
                https_port,
                &paths.ca_certificate(),
            ),
            &RUNTIME_READINESS,
        )
        .await?;
        let reloaded_pid = recorded_runtime_pid(&paths.gateway_runtime_metadata())?;

        Ok::<_, anyhow::Error>((started_pid, reloaded_pid))
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let (started_pid, reloaded_pid) = propagate_after_cleanup(result, cleanup_result)?;
    let caddy = inherited_sockets(&caddy)?;
    let worker = inherited_sockets(&worker)?;
    let baseline = caddy.baseline()?;

    assert_eq!(reloaded_pid, started_pid);
    assert_eq!(beyond(&caddy.runs, baseline), [vec![3, 4]]);
    assert!(!worker.runs.is_empty());
    assert!(
        beyond(&worker.runs, baseline)
            .iter()
            .chain(&beyond(&worker.others, baseline))
            .all(Vec::is_empty)
    );

    Ok(())
}

/// A Gateway an older PV started on its own ports lacks the listener marker, so the daemon replaces
/// it instead of loading a config that binds fd/3 into it.
#[tokio::test]
async fn startup_replaces_a_gateway_started_without_inherited_listeners() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let caddy = seed_foundation_caddy(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    let [old_port] = pv_fake::ports()?;
    state::fs::write_sensitive_file(
        &paths.gateway_root_config(),
        &format!(
            "{{\n    admin \"unix/{}|0600\"\n}}\n\nhttp://pv-gateway.localhost:{old_port} {{\n    bind \
             127.0.0.1\n}}\n",
            paths.gateway_admin_socket()
        ),
    )?;
    let mut old_spec = daemon::gateway::gateway_process_spec(
        &paths,
        &daemon::gateway::CaddyCliCommand::caddy(caddy.executable()),
    );
    old_spec.private_environment.remove("PV_GATEWAY_LISTENERS");
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    let result = async {
        daemon::ProcessSupervisor::new(paths.clone())
            .start(old_spec)
            .await?;
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon =
            daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host)
                .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_succeeded_job_id(&paths, "job_000001").await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    propagate_after_cleanup(result, cleanup_result)?;
    let caddy = inherited_sockets(&caddy)?;

    assert_eq!(beyond(&caddy.runs, caddy.baseline()?), [vec![], vec![3, 4]]);

    Ok(())
}

/// A held Gateway port fails only the Gateway, with the failure's repair; the worker still starts.
#[tokio::test]
async fn a_held_gateway_port_fails_the_gateway_and_still_starts_the_worker() -> Result<()> {
    let host = crate::host::test_host()?;
    let (http_port, _https_port) = host.gateway_listeners.ports();
    let _held = StdTcpListener::bind((Ipv4Addr::LOCALHOST, http_port))?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let (_project_id, worker_port) =
        seed_foundation_php_project(&paths, &tempdir.path().join("project"), "php: \"8.4\"\n")?;
    pv_fake::seed_dns_port(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    let result = async {
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon =
            daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host)
                .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_job_scope_status(&paths, "system", JobStatus::Failed).await?;
        wait_for_seeded_worker(&paths, "8.4", worker_port).await?;
        Ok::<_, anyhow::Error>(Database::open(&paths)?.runtime_observed_states()?)
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let states = propagate_after_cleanup(result, cleanup_result)?;
    let gateway = states
        .iter()
        .find(|state| state.subject == RuntimeSubject::Gateway)
        .context("the Gateway has no observed state")?;

    assert_eq!(gateway.status, RuntimeObservedStatus::Failed);
    assert_eq!(
        gateway.message.as_deref(),
        Some(
            format!(
                "Port {http_port} is in use by another program; free it, then run `pv \
                 daemon:restart`."
            )
            .as_str()
        )
    );
    assert!(states.iter().any(|state| {
        state.subject
            == RuntimeSubject::PhpWorker {
                php_track: "8.4".to_owned(),
            }
            && state.status == RuntimeObservedStatus::Running
    }));

    Ok(())
}

/// The sockets each start of a fake inherited, split into `run`s and other commands.
struct InheritedSockets {
    runs: Vec<Vec<i32>>,
    others: Vec<Vec<i32>>,
}

impl InheritedSockets {
    /// The sockets this test process hands every child, such as a CI runner's own descriptors.
    /// `validate` runs, which the daemon starts itself, inherit only those.
    fn baseline(&self) -> Result<&[i32]> {
        let baseline = self
            .others
            .first()
            .context("the fake never validated a config")?;
        ensure!(
            self.others.iter().all(|sockets| sockets == baseline),
            "validate runs inherited different sockets: {:?}",
            self.others
        );

        Ok(baseline)
    }
}

/// Each start's sockets without the ones every child of this test process inherits.
fn beyond(starts: &[Vec<i32>], baseline: &[i32]) -> Vec<Vec<i32>> {
    starts
        .iter()
        .map(|sockets| {
            sockets
                .iter()
                .copied()
                .filter(|fd| !baseline.contains(fd))
                .collect()
        })
        .collect()
}

fn inherited_sockets(fake: &InstalledFake) -> Result<InheritedSockets> {
    let mut runs = Vec::new();
    let mut others = Vec::new();
    for event in fake.events()? {
        if let EventKind::Started {
            argv,
            inherited_sockets,
            ..
        } = event.kind
        {
            if argv.get(1).is_some_and(|command| command == "run") {
                runs.push(inherited_sockets);
            } else {
                others.push(inherited_sockets);
            }
        }
    }

    Ok(InheritedSockets { runs, others })
}

#[tokio::test]
async fn startup_reconciliation_logs_and_replaces_a_gateway_killed_while_the_daemon_was_down()
-> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    seed_foundation_caddy(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    let result = async {
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon = daemon::RunningDaemon::start_without_managed_resource_adapters(
            paths.clone(),
            host.clone(),
        )
        .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_succeeded_job_id(&paths, "job_000001").await?;
        let killed_pid = recorded_runtime_pid(&paths.gateway_runtime_metadata())?;
        gateway_guard.shutdown_daemon().await?;
        // The Gateway's monitor outlives the daemon and holds the exit for the next one.
        kill_process_group(killed_pid, Signal::KILL)?;

        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon =
            daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host)
                .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_succeeded_job_id(&paths, "job_000002").await?;
        let replacement_pid = recorded_runtime_pid(&paths.gateway_runtime_metadata())?;

        Ok::<_, anyhow::Error>((killed_pid, replacement_pid))
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let (killed_pid, replacement_pid) = propagate_after_cleanup(result, cleanup_result)?;

    assert_ne!(replacement_pid, killed_pid);
    let log = state::fs::read_to_string(&paths.daemon_log())?;
    let gateway_exits = log
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|event| event["event"] == "runtime_exited" && event["subject"] == "gateway")
        .map(|event| event["exit"].clone())
        .collect::<Vec<_>>();
    assert_eq!(gateway_exits.first(), Some(&json!("signal 9")));

    Ok(())
}

#[tokio::test]
async fn repeated_system_requests_during_startup_create_one_trailing_job() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let (caddy, release_validation) = seed_barrier_foundation_caddy(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    let result = async {
        pv_fake::seed_dns_port(&paths)?;
        crate::file_events::wait_for_file_events_before_now().await?;
        let daemon =
            daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host)
                .await?;
        gateway_guard.attach_daemon(daemon);
        wait_for_fake_hold(&caddy).await?;

        let request = serde_json::to_string(&json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "run_job",
            "kind": "reconcile",
            "scope": "system",
        }))?;
        let mut readers = Vec::new();
        let mut responses = Vec::new();
        let exchange_deadline = real::now() + REQUEST_LINES_TIMEOUT;
        for reader_index in 0..3 {
            let mut stream = request_step(
                exchange_deadline,
                UnixStream::connect(paths.daemon_socket()),
                &paths.daemon_socket(),
                &request,
                &format!("connect for reader {reader_index}"),
                REQUEST_LINES_TIMEOUT,
                &responses,
            )
            .await?;
            request_step(
                exchange_deadline,
                stream.write_all(request.as_bytes()),
                &paths.daemon_socket(),
                &request,
                &format!("request write for reader {reader_index}"),
                REQUEST_LINES_TIMEOUT,
                &responses,
            )
            .await?;
            request_step(
                exchange_deadline,
                stream.write_all(b"\n"),
                &paths.daemon_socket(),
                &request,
                &format!("newline write for reader {reader_index}"),
                REQUEST_LINES_TIMEOUT,
                &responses,
            )
            .await?;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            request_step(
                exchange_deadline,
                reader.read_line(&mut line),
                &paths.daemon_socket(),
                &request,
                &format!("initial response read for reader {reader_index}"),
                REQUEST_LINES_TIMEOUT,
                &responses,
            )
            .await?;
            responses.push(serde_json::from_str::<Value>(line.trim_end())?);
            readers.push(reader);
        }

        assert!(responses.iter().all(|response| {
            response["job_id"] == "job_000002"
                && response["status"]
                    .as_str()
                    .is_some_and(|status| status == "accepted" || status == "coalesced")
        }));
        state::fs::write_sensitive_file(&release_validation, "release\n")?;

        for (reader_index, mut reader) in readers.into_iter().enumerate() {
            loop {
                let mut line = String::new();
                let bytes = request_step(
                    exchange_deadline,
                    reader.read_line(&mut line),
                    &paths.daemon_socket(),
                    &request,
                    &format!("response drain for reader {reader_index}"),
                    REQUEST_LINES_TIMEOUT,
                    &responses,
                )
                .await?;
                if bytes == 0 {
                    break;
                }
            }
        }
        wait_for_succeeded_job_count(&paths, "system", 2).await?;

        let jobs = Database::open(&paths)?.recent_jobs()?;
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|job| job.status == JobStatus::Succeeded));

        Ok::<(), anyhow::Error>(())
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    propagate_after_cleanup(result, cleanup_result)
}

#[tokio::test]
async fn daemon_start_writes_migration_failed_startup_marker() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    Database::open(&paths)?;
    let connection = Connection::open(paths.db())?;
    connection.execute(
        "UPDATE pv_migrations SET name = ?1 WHERE version = ?2",
        params!["wrong_name", 1_i64],
    )?;

    crate::file_events::wait_for_file_events_before_now().await?;
    let result =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await;

    assert!(result.is_err());
    let marker = state::fs::read_to_string(&paths.daemon_startup_error())?;
    assert_debug_snapshot!(serde_json::from_str::<Value>(&marker)?);

    Ok(())
}

#[tokio::test]
async fn daemon_start_removes_stale_startup_marker_before_health() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    state::fs::ensure_layout(&paths)?;
    state::fs::write_sensitive_file(
        &paths.daemon_startup_error(),
        r#"{"kind":"startup_failed","message":"stale"}"#,
    )?;

    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    let health_lines = request_lines(
        &paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "health",
        }),
    )
    .await?;
    daemon.shutdown().await?;

    assert_eq!(health_lines[0]["status"], json!("ok"));
    assert!(!state::fs::path_entry_exists(
        &paths.daemon_startup_error()
    )?);

    Ok(())
}

#[tokio::test]
async fn daemon_start_marks_abandoned_running_jobs_failed() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut database = Database::open(&paths)?;
    database.start_job("reconcile", "system")?;
    database.start_job("update", "system")?;
    drop(database);
    let jobs_lock = JobsLock::acquire(&paths)?;

    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    daemon.shutdown().await?;
    drop(jobs_lock);

    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "daemon_start_marks_abandoned_running_jobs_failed",
        database.recent_jobs()?,
    )?;

    Ok(())
}

#[tokio::test]
async fn duplicate_daemon_start_does_not_fail_live_running_jobs() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut database = Database::open(&paths)?;
    database.start_job("reconcile", "system")?;
    drop(database);

    let _listener = UnixListener::bind(paths.daemon_socket())?;

    crate::file_events::wait_for_file_events_before_now().await?;
    let result =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await;

    assert!(matches!(
        result,
        Err(daemon::DaemonError::SocketInUse { path }) if path == paths.daemon_socket()
    ));

    let database = Database::open(&paths)?;
    let jobs = database.recent_jobs()?;

    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, JobStatus::Running);
    assert!(jobs[0].finished_at.is_none());
    assert!(jobs[0].error.is_none());

    Ok(())
}

#[tokio::test]
async fn managed_resource_update_check_returns_success_response() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let jobs_lock = JobsLock::acquire(&paths)?;
    let manifest_client = ScriptedManifestClient::new(EMPTY_ARTIFACT_MANIFEST);
    let manifest_requests = manifest_client.request_count();
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters_with_manifest_client(
            paths.clone(),
            host,
            TEST_ARTIFACT_MANIFEST_URL,
            manifest_client,
        )
        .await?;

    let lines = request_lines(
        &paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "managed_resource_update_check",
        }),
    )
    .await?;
    let raw_manifest_requests = manifest_request_count(&manifest_requests)?;
    let client_paths = paths.clone();
    let update_check = tokio::task::spawn_blocking(move || {
        daemon::managed_resource_update_check_blocking(client_paths)
    })
    .await??;

    daemon.shutdown().await?;
    drop(jobs_lock);

    assert_with_normalized_timestamps(
        "managed_resource_update_check_returns_success_response",
        (lines, raw_manifest_requests),
    )?;
    assert!(update_check.managed_resources.is_empty());
    assert_eq!(manifest_request_count(&manifest_requests)?, 2);

    Ok(())
}

#[tokio::test]
async fn update_job_refreshes_manifest_without_installed_tracks_and_persists_success() -> Result<()>
{
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let caddy_path = paths.resources().join("caddy/2/releases/2.11.4-pv1");
    let caddy_executable = caddy_path.join("bin/caddy");
    pv_fake::install(&caddy_executable, Persona::Caddy)?;
    state::fs::symlink_file(
        camino::Utf8Path::new("releases/2.11.4-pv1"),
        &paths.resources().join("caddy/2/current"),
    )?;
    seed_local_ca(&paths)?;
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed("caddy", "2", "2.11.4-pv1", &caddy_path)?;
    drop(database);

    let manifest_client = ScriptedManifestClient::new(CADDY_ARTIFACT_MANIFEST);
    let manifest_requests = manifest_client.request_count();
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters_with_manifest_client(
            paths.clone(),
            host,
            TEST_ARTIFACT_MANIFEST_URL,
            manifest_client,
        )
        .await?;
    let client_paths = paths.clone();

    let completed = tokio::task::spawn_blocking(move || {
        daemon::run_job_blocking(client_paths, "update", "system")
    })
    .await??;
    let supervisor = daemon::ProcessSupervisor::new(paths.clone());
    if let Some(gateway) = supervisor.adopt_recorded(&paths.gateway_runtime_metadata())? {
        gateway.stop(Duration::from_secs(1)).await?;
    }
    daemon.shutdown().await?;

    let database = Database::open(&paths)?;
    let job = wait_for_succeeded_job_id(&paths, &completed.id).await?;
    let caddy_record = database.managed_resource_track("caddy", "2")?;

    assert_eq!(completed.summary, "current");
    assert!(!completed.summary.contains("updated"));
    assert_eq!(job.kind, "update");
    assert_eq!(job.scope, "system");
    assert_eq!(job.status, JobStatus::Succeeded);
    assert_eq!(manifest_request_count(&manifest_requests)?, 1);
    assert_eq!(database.recent_jobs()?.len(), 2);
    assert_with_normalized_timestamps(
        "update_job_refreshes_manifest_without_installed_tracks_and_persists_success",
        (
            completed.summary,
            job.kind,
            job.scope,
            job.status,
            job.summary,
            manifest_request_count(&manifest_requests)?,
            caddy_record.desired_state,
            caddy_record.installed_version,
            caddy_record.current_artifact_path.is_some(),
            database.recent_jobs()?.len(),
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn jobs_lock_rejects_update_jobs_before_manifest_refresh() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let jobs_lock = JobsLock::acquire(&paths)?;
    let manifest_client = ScriptedManifestClient::new(EMPTY_ARTIFACT_MANIFEST);
    let manifest_requests = manifest_client.request_count();
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters_with_manifest_client(
            paths.clone(),
            host,
            TEST_ARTIFACT_MANIFEST_URL,
            manifest_client,
        )
        .await?;

    let lines = request_lines(
        &paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "run_job",
            "kind": "update",
            "scope": "system",
        }),
    )
    .await?;

    daemon.shutdown().await?;
    drop(jobs_lock);

    let lines = normalize_lock_path(lines, paths.jobs_lock().as_str(), "<jobs-lock>");
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "jobs_lock_rejects_update_jobs_before_manifest_refresh",
        (
            lines,
            database.recent_jobs()?,
            manifest_request_count(&manifest_requests)?,
        ),
    )?;

    Ok(())
}

fn normalize_lock_path(mut lines: Vec<Value>, lock_path: &str, placeholder: &str) -> Vec<Value> {
    for line in &mut lines {
        let Some(message) = line.get_mut("message") else {
            continue;
        };
        let Some(message_text) = message.as_str() else {
            continue;
        };

        *message = json!(message_text.replace(lock_path, placeholder));
    }

    lines
}

fn seed_foundation_caddy(paths: &PvPaths) -> Result<InstalledFake> {
    seed_foundation_caddy_with(paths, FakeSettings::default())
}

fn seed_foundation_caddy_with(paths: &PvPaths, settings: FakeSettings) -> Result<InstalledFake> {
    let release_path = paths.home().join("fake-caddy-release");
    let caddy =
        pv_fake::install_with_settings(&release_path.join("bin/caddy"), Persona::Caddy, settings)?;
    seed_local_ca(paths)?;

    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &release_path,
    )?;

    Ok(caddy)
}

fn seed_local_ca(paths: &PvPaths) -> Result<()> {
    let local_ca = platform::generate_local_ca()?;
    state::fs::write_sensitive_file(&paths.ca_certificate(), &local_ca.certificate_pem)?;
    state::fs::write_sensitive_file(&paths.ca_private_key(), &local_ca.private_key_pem)?;

    Ok(())
}

fn seed_foundation_php_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
    config: &str,
) -> Result<(String, u16)> {
    seed_foundation_caddy(paths)?;
    seed_foundation_php_project_after_caddy(paths, project_path, config)
}

fn seed_foundation_php_project_after_caddy(
    paths: &PvPaths,
    project_path: &Utf8Path,
    config: &str,
) -> Result<(String, u16)> {
    let manifest_cache = resources::ArtifactManifestCache::new(paths.downloads());
    let php_track = "8.4";
    let php_release = paths.home().join("8.4-php-release");
    state::fs::write_sensitive_file(&php_release.join("bin/php"), "#!/bin/sh\n")?;
    state::fs::write_sensitive_file(&php_release.join("share/pv/php-extensions.json"), "[]")?;

    let frankenphp_release = paths.home().join("8.4-frankenphp-release");
    pv_fake::install(&foundation_worker_executable(paths), Persona::FrankenPhp)?;
    state::fs::write_sensitive_file(
        &frankenphp_release.join("share/pv/php-extensions.json"),
        "[]",
    )?;
    state::fs::write_sensitive_file(manifest_cache.path(), CADDY_ARTIFACT_MANIFEST)?;

    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "php",
        php_track,
        "8.4.8-pv1",
        &php_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        php_track,
        "8.4.8-pv1",
        &frankenphp_release,
    )?;
    let worker_service_port = pv_fake::port()?;
    database.assign_port(
        PortRequest::php_worker(
            php_track,
            worker_service_port,
            worker_service_port,
            worker_service_port,
        ),
        |_port| true,
    )?;
    let config_path = project_path.join("pv.yml");
    state::fs::write_sensitive_file(&config_path, config)?;
    let project = database
        .link_project(LinkProjectInput {
            path: project_path.to_owned(),
            original_path: project_path.to_owned(),
            primary_hostname: "project.test".to_owned(),
            config_path,
            desired_php_track: None,
        })?
        .project;

    Ok((project.id, worker_service_port))
}

/// Seeds the Gateway with its `validate` paused. Returns the fake and the file that releases it.
fn seed_barrier_foundation_caddy(paths: &PvPaths) -> Result<(InstalledFake, Utf8PathBuf)> {
    let release_validation = paths.run().join("release-startup-validation");
    let caddy = seed_foundation_caddy_with(
        paths,
        FakeSettings {
            validate_pause: Some(Pause {
                until: release_validation.clone(),
            }),
            ..FakeSettings::default()
        },
    )?;

    Ok((caddy, release_validation))
}

fn foundation_worker_executable(paths: &PvPaths) -> Utf8PathBuf {
    paths.home().join("8.4-frankenphp-release/bin/frankenphp")
}

/// Pauses the worker's `validate` with a descendant in its process group, then fails it with exit
/// 7 or lets it pass. Returns the fake and the file that releases it.
fn install_worker_validation_barrier(
    paths: &PvPaths,
    fail_validation: bool,
) -> Result<(InstalledFake, Utf8PathBuf)> {
    let release_validation = paths.run().join("release-worker-validation");
    let worker = pv_fake::install_with_settings(
        &foundation_worker_executable(paths),
        Persona::FrankenPhp,
        FakeSettings {
            validate_pause: Some(Pause {
                until: release_validation.clone(),
            }),
            validate_exit_code: fail_validation.then_some(7),
            descendant: true,
            ..FakeSettings::default()
        },
    )?;

    Ok((worker, release_validation))
}

/// The `validate` a barrier paused, as its fake recorded it.
struct HeldValidation {
    leader: Pid,
    descendant: Pid,
    root_candidate: Utf8PathBuf,
    fragment_candidate: Utf8PathBuf,
}

async fn wait_for_held_validation(fake: &InstalledFake) -> Result<HeldValidation> {
    real::timeout(TARGETED_SCENARIO_TIMEOUT, async {
        loop {
            if let Some(validation) = held_validation(fake)? {
                return Ok::<_, anyhow::Error>(validation);
            }
            clock::poll(JOB_STATUS_POLL_INTERVAL).await;
        }
    })
    .await
    .map_err(|_elapsed| anyhow!("fake {} never paused validate", fake.executable()))?
}

fn held_validation(fake: &InstalledFake) -> Result<Option<HeldValidation>> {
    let events = fake.events()?;
    let Some(leader) = events
        .iter()
        .find(|event| matches!(event.kind, EventKind::Held { .. }))
        .map(|event| event.pid)
    else {
        return Ok(None);
    };
    let argv = events.iter().find_map(|event| match &event.kind {
        EventKind::Started { argv, .. } if event.pid == leader => Some(argv),
        _ => None,
    });
    let root_candidate = argv
        .and_then(|argv| {
            argv.iter()
                .position(|argument| argument == "--config")
                .and_then(|index| argv.get(index + 1))
        })
        .map(Utf8PathBuf::from)
        .ok_or_else(|| anyhow!("held validate {leader} recorded no --config"))?;
    let descendant = events
        .iter()
        .find_map(|event| match event.kind {
            EventKind::DescendantSpawned { descendant_pid } if event.pid == leader => {
                Some(descendant_pid)
            }
            _ => None,
        })
        .ok_or_else(|| anyhow!("held validate {leader} recorded no descendant"))?;
    let fragment_candidate = state::fs::read_to_string(&root_candidate)?
        .lines()
        .find_map(|line| {
            line.strip_prefix("import \"")?
                .strip_suffix("/*.Caddyfile\"")
                .map(Utf8PathBuf::from)
        })
        .ok_or_else(|| anyhow!("{root_candidate} imports no project fragments"))?;

    Ok(Some(HeldValidation {
        leader: event_pid(leader)?,
        descendant: event_pid(descendant)?,
        root_candidate,
        fragment_candidate,
    }))
}

fn event_pid(raw_pid: i32) -> Result<Pid> {
    Pid::from_raw(raw_pid).ok_or_else(|| anyhow!("invalid recorded pid {raw_pid}"))
}

async fn wait_for_fake_hold(fake: &InstalledFake) -> Result<()> {
    real::timeout(TARGETED_SCENARIO_TIMEOUT, async {
        loop {
            if fake_held(fake)? {
                return Ok::<(), anyhow::Error>(());
            }
            clock::poll(JOB_STATUS_POLL_INTERVAL).await;
        }
    })
    .await
    .map_err(|_elapsed| anyhow!("fake {} never paused", fake.executable()))?
}

fn fake_held(fake: &InstalledFake) -> Result<bool> {
    Ok(fake
        .events()?
        .iter()
        .any(|event| matches!(event.kind, EventKind::Held { .. })))
}

/// Whether the fake started `run` after it paused, i.e. PV went on to start the runtime.
fn fake_ran_after_hold(fake: &InstalledFake) -> Result<bool> {
    let events = fake.events()?;
    let after_hold = events
        .iter()
        .skip_while(|event| !matches!(event.kind, EventKind::Held { .. }));

    Ok(after_hold.into_iter().any(|event| {
        matches!(
            &event.kind,
            EventKind::Started { argv, .. } if argv.get(1).is_some_and(|command| command == "run")
        )
    }))
}

/// The descendant of the fake's `run`, once it has started one.
async fn wait_for_runtime_descendant(fake: &InstalledFake) -> Result<Pid> {
    real::timeout(TARGETED_SCENARIO_TIMEOUT, async {
        loop {
            let events = fake.events()?;
            let runtime = events.iter().find_map(|event| match &event.kind {
                EventKind::Started { argv, .. }
                    if argv.get(1).is_some_and(|command| command == "run") =>
                {
                    Some(event.pid)
                }
                _ => None,
            });
            let descendant = events.iter().find_map(|event| match event.kind {
                EventKind::DescendantSpawned { descendant_pid } if Some(event.pid) == runtime => {
                    Some(descendant_pid)
                }
                _ => None,
            });
            if let Some(descendant) = descendant {
                return event_pid(descendant);
            }
            clock::poll(JOB_STATUS_POLL_INTERVAL).await;
        }
    })
    .await
    .map_err(|_elapsed| {
        anyhow!(
            "fake {} never started a runtime descendant",
            fake.executable()
        )
    })?
}

/// Waits until the seeded worker is adoptable and serving `port`, and returns its PID, which must
/// not change while it becomes ready.
async fn wait_for_seeded_worker(paths: &PvPaths, php_track: &str, port: u16) -> Result<u32> {
    let supervisor = daemon::ProcessSupervisor::new(paths.clone());
    let recorded_pid = supervisor
        .adopt_recorded(&paths.worker_runtime_metadata(php_track))?
        .ok_or_else(|| anyhow!("seeded FrankenPHP runtime was not adoptable"))?
        .pid();
    daemon::wait_for_readiness(
        daemon::ReadinessCheck::Tcp {
            host: Ipv4Addr::LOCALHOST.to_string(),
            port,
        },
        &RUNTIME_READINESS,
    )
    .await?;
    let published_pid = supervisor
        .adopt_recorded(&paths.worker_runtime_metadata(php_track))?
        .ok_or_else(|| anyhow!("seeded FrankenPHP runtime was not adoptable after readiness"))?
        .pid();
    if published_pid != recorded_pid {
        return Err(anyhow!(
            "seeded FrankenPHP runtime changed during publication from PID {recorded_pid} to {published_pid}"
        ));
    }

    Ok(published_pid)
}

/// Installs the test monitor PV starts runtimes through, then shuts down the seeded daemon and
/// stops every runtime the test's PV home still runs, as `pv daemon:disable` does. A test that
/// fails before cleanup leaves its runtimes to the test process's lifeline, which stops them once
/// the process exits.
struct SeededGatewayGuard {
    paths: PvPaths,
    daemon: Option<daemon::RunningDaemon>,
}

impl SeededGatewayGuard {
    fn new(paths: PvPaths) -> Result<Self> {
        pv_fake::install_monitor(&paths)?;

        Ok(Self {
            paths,
            daemon: None,
        })
    }

    fn attach_daemon(&mut self, daemon: daemon::RunningDaemon) {
        self.daemon = Some(daemon);
    }

    async fn shutdown_daemon(&mut self) -> Result<()> {
        let Some(daemon) = self.daemon.take() else {
            return Ok(());
        };

        daemon.shutdown().await.map_err(|error| anyhow!(error))
    }

    async fn shutdown_and_cleanup(&mut self) -> Result<()> {
        shutdown_seeded_gateway(self.daemon.take(), &self.paths).await
    }
}

async fn shutdown_seeded_gateway(
    daemon: Option<daemon::RunningDaemon>,
    paths: &PvPaths,
) -> Result<()> {
    let shutdown_result = match daemon {
        Some(daemon) => daemon.shutdown().await.map_err(|error| anyhow!(error)),
        None => Ok(()),
    };
    let cleanup_result = match daemon::stop_recorded_runtimes(paths.clone()).await {
        Err(error) => {
            if let DaemonError::State(StateError::CoordinationLockHeld { path }) = &error {
                let diagnostics = cleanup_lock_diagnostics(paths, path).await;
                Err(anyhow!(error).context(diagnostics))
            } else {
                Err(error.into())
            }
        }
        Ok(()) => Ok(()),
    };

    combine_cleanup_results(shutdown_result, cleanup_result)
}

async fn cleanup_lock_diagnostics(paths: &PvPaths, lock_path: &Utf8Path) -> String {
    let jobs = Database::open(paths).and_then(|database| database.recent_jobs());
    let events = state::fs::read_to_string(&paths.daemon_log()).map_or_else(
        |error| format!("daemon log unavailable ({error})"),
        |log| {
            log.lines()
                .filter(|line| {
                    serde_json::from_str::<Value>(line).is_ok_and(|event| {
                        matches!(
                            event["event"].as_str(),
                            Some(
                                "daemon_started"
                                    | "daemon_stopped"
                                    | "job_started"
                                    | "job_completed"
                                    | "job_failed"
                            )
                        )
                    })
                })
                .collect::<Vec<_>>()
                .join("\n")
        },
    );
    let open_files = inspect_open_lock_files(lock_path)
        .await
        .unwrap_or_else(|error| format!("lsof unavailable ({error:#})"));

    format!(
        "coordination lock diagnostics for {lock_path}\n\
         Recent fixture jobs\n{jobs:#?}\nDaemon lifecycle events\n{events}\n\
         Open descriptors do not prove lock ownership.\n{open_files}"
    )
}

#[expect(
    clippy::disallowed_types,
    reason = "fixture diagnostics run lsof with an explicit deadline and kill it on timeout"
)]
async fn inspect_open_lock_files(lock_path: &Utf8Path) -> Result<String> {
    let child = tokio::process::Command::new("lsof")
        .args(["-nP", "--", lock_path.as_str()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let timeout = Duration::from_secs(2);
    let output = real::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("timed out after {timeout:?}"))??;
    Ok(format!(
        "lsof {}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    ))
}

fn combine_cleanup_results(
    shutdown_result: Result<()>,
    runtime_cleanup_result: Result<()>,
) -> Result<()> {
    match (shutdown_result, runtime_cleanup_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(shutdown_error), Ok(())) => Err(shutdown_error.context("daemon shutdown failed")),
        (Ok(()), Err(cleanup_error)) => Err(cleanup_error.context("runtime cleanup failed")),
        (Err(shutdown_error), Err(cleanup_error)) => Err(anyhow!(
            "daemon shutdown failed: {shutdown_error:#}; runtime cleanup failed: {cleanup_error:#}"
        )),
    }
}

fn propagate_after_cleanup<T>(
    operation_result: Result<T>,
    cleanup_result: Result<()>,
) -> Result<T> {
    match (operation_result, cleanup_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(operation_error), Ok(())) => Err(operation_error),
        (Ok(_), Err(cleanup_error)) => Err(cleanup_error),
        (Err(operation_error), Err(cleanup_error)) => Err(anyhow!(
            "operation failed: {operation_error:#}; fixture cleanup failed: {cleanup_error:#}"
        )),
    }
}

#[tokio::test]
async fn system_reconciliation_reconciles_linked_project_env() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project_path = tempdir.path().join("project");
    let (_project_id, worker_port) = seed_foundation_php_project(
        &paths,
        &project_path,
        "php: \"8.4\"\nenv:\n  APP_URL: \"${url}\"\n  APP_NAME: setup\n",
    )?;
    let php_track = "8.4";
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    gateway_guard.attach_daemon(daemon);
    let client_paths = paths.clone();
    let completed_result = async {
        let completed = tokio::task::spawn_blocking(move || {
            daemon::run_job_blocking(client_paths, "reconcile", "system")
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result.map_err(anyhow::Error::from))?;
        wait_for_seeded_worker(&paths, php_track, worker_port).await?;
        Ok(completed)
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let completed = propagate_after_cleanup(completed_result, cleanup_result)?;

    let database = Database::open(&paths)?;
    let job = wait_for_succeeded_job_id(&paths, &completed.id).await?;
    let project = database
        .projects()?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("expected linked project"))?;

    assert_eq!(
        completed.summary,
        "Project env rendered; Gateway runtime reconciled"
    );
    assert_eq!(
        job.summary.as_deref(),
        Some("Project env rendered; Gateway runtime reconciled")
    );
    assert_eq!(
        state::fs::read_to_string(&project_path.join(".env"))?,
        "# >>> PV MANAGED\nAPP_NAME=setup\nAPP_URL=https://project.test\n# <<< PV MANAGED\n"
    );
    assert!(database.project_env_observed_state(&project.id)?.is_some());

    Ok(())
}

#[tokio::test]
async fn targeted_gateway_phases_are_disjoint() -> Result<()> {
    let (status, phases) = run_targeted_gateway_phase_scenario().await?;

    assert_eq!(status, JobStatus::Succeeded);
    assert_eq!(
        phases
            .iter()
            .filter(|event| {
                event["subject"] == "target_project" || event["subject"] == "stale_workers"
            })
            .map(|event| {
                (
                    event["phase"].as_str().unwrap_or_default(),
                    event["subject"].as_str().unwrap_or_default(),
                    event["outcome"].as_str().unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>(),
        [
            ("workers", "target_project", "succeeded"),
            ("gateway", "target_project", "succeeded"),
            ("workers", "stale_workers", "succeeded"),
        ]
    );
    let target_workers = phases
        .iter()
        .find(|event| event["phase"] == "workers" && event["subject"] == "target_project")
        .ok_or_else(|| anyhow!("missing target Project Workers phase"))?;
    assert_eq!(target_workers["worker_count"], 0);
    assert_eq!(target_workers["project_count"], 0);
    let stale_workers = phases
        .iter()
        .find(|event| event["phase"] == "workers" && event["subject"] == "stale_workers")
        .ok_or_else(|| anyhow!("missing stale Workers phase"))?;
    assert_eq!(stale_workers["worker_count"], 1);
    assert_eq!(stale_workers["project_count"], 1);
    assert!(
        phases
            .iter()
            .all(|event| event["elapsed_ms"].as_u64().is_some())
    );

    let phase_total = phases
        .iter()
        .filter(|event| event["phase"] != "queue" && event["phase"] != "finalization")
        .map(|event| event["elapsed_ms"].as_u64().unwrap_or_default())
        .sum::<u64>();
    let total_execution = phases
        .iter()
        .find(|event| event["phase"] == "finalization")
        .and_then(|event| event["total_execution_ms"].as_u64())
        .ok_or_else(|| anyhow!("missing finalization total_execution_ms"))?;
    assert!(phase_total <= total_execution);

    Ok(())
}

async fn run_targeted_gateway_phase_scenario() -> Result<(JobStatus, Vec<Value>)> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    seed_foundation_caddy(&paths)?;
    state::fs::write_sensitive_file(
        resources::ArtifactManifestCache::new(paths.downloads()).path(),
        CADDY_ARTIFACT_MANIFEST,
    )?;

    let php_track = "8.4";
    let php_release = paths.home().join("8.4-php-release");
    state::fs::write_sensitive_file(&php_release.join("bin/php"), "#!/bin/sh\n")?;
    state::fs::write_sensitive_file(&php_release.join("share/pv/php-extensions.json"), "[]")?;
    let frankenphp_release = paths.home().join("8.4-frankenphp-release");
    let frankenphp_executable = foundation_worker_executable(&paths);
    pv_fake::install(&frankenphp_executable, Persona::FrankenPhp)?;
    state::fs::write_sensitive_file(
        &frankenphp_release.join("share/pv/php-extensions.json"),
        "[]",
    )?;

    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "php",
        php_track,
        "8.4.8-pv1",
        &php_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        php_track,
        "8.4.8-pv1",
        &frankenphp_release,
    )?;
    let worker_service_port = pv_fake::port()?;
    database.assign_port(
        PortRequest::php_worker(
            php_track,
            worker_service_port,
            worker_service_port,
            worker_service_port,
        ),
        |_port| true,
    )?;

    let target_path = tempdir.path().join("target-project");
    let target_config_path = target_path.join("pv.yml");
    state::fs::write_sensitive_file(&target_config_path, "php: \"8.4\"\n")?;
    let target = database
        .link_project(LinkProjectInput {
            path: target_path.clone(),
            original_path: target_path,
            primary_hostname: "target.test".to_owned(),
            config_path: target_config_path.clone(),
            desired_php_track: None,
        })?
        .project;
    let retained_path = tempdir.path().join("retained-project");
    let retained_config_path = retained_path.join("pv.yml");
    state::fs::write_sensitive_file(&retained_config_path, "php: \"8.4\"\n")?;
    database.link_project(LinkProjectInput {
        path: retained_path.clone(),
        original_path: retained_path,
        primary_hostname: "retained.test".to_owned(),
        config_path: retained_config_path,
        desired_php_track: None,
    })?;
    drop(database);

    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    gateway_guard.attach_daemon(daemon);
    let operation_result = real::timeout(TARGETED_SCENARIO_TIMEOUT, async {
        let initial_lines = request_lines(
            &paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "run_job",
                "kind": "reconcile",
                "scope": "system",
            }),
        )
        .await?;
        let initial_job_id = required_response_job_id(&initial_lines)?;
        wait_for_succeeded_job_id(&paths, initial_job_id).await?;

        state::fs::write_sensitive_file(&target_config_path, "serve: false\n")?;

        let lines = request_lines(
            &paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "run_job",
                "kind": "reconcile",
                "scope": format!("project:{}", target.id),
            }),
        )
        .await?;
        required_response_job_id(&lines).map(str::to_owned)
    })
    .await
    .map_err(|_elapsed| {
        anyhow!("targeted gateway scenario timed out after {TARGETED_SCENARIO_TIMEOUT:?}")
    })
    .and_then(|result| result);
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    let job_id = propagate_after_cleanup(operation_result, cleanup_result)?;

    let database = Database::open(&paths)?;
    let job = database
        .recent_jobs()?
        .into_iter()
        .find(|job| job.id == job_id)
        .ok_or_else(|| anyhow!("missing targeted reconciliation job {job_id}"));
    let log = state::fs::read_to_string(&paths.daemon_log());
    let job = job?;
    let phases = log?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|event| {
            event["event"] == "reconciliation_phase_completed" && event["job_id"] == job_id
        })
        .collect();

    Ok((job.status, phases))
}

fn required_response_job_id(lines: &[Value]) -> Result<&str> {
    lines
        .iter()
        .find_map(|line| line["job_id"].as_str())
        .ok_or_else(|| anyhow!("daemon response did not include a job id"))
}

#[tokio::test]
async fn daemon_health_automatically_recovers_killed_worker_with_invalid_project_config()
-> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project_path = tempdir.path().join("project");
    let config_path = project_path.join("pv.yml");
    let (project_id, worker_port) =
        seed_foundation_php_project(&paths, &project_path, "php: \"8.4\"\n")?;
    pv_fake::seed_dns_port(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;

    crate::file_events::wait_for_file_events_before_now().await?;
    let initial_daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host.clone())
            .await?;
    wait_for_succeeded_job_scope(&paths, "system").await?;
    initial_daemon.shutdown().await?;
    let supervisor = daemon::ProcessSupervisor::new(paths.clone());
    let initial_worker = supervisor
        .adopt_recorded(&paths.worker_runtime_metadata("8.4"))?
        .ok_or_else(|| anyhow!("worker was not running before health recovery"))?;
    let initial_worker_pid = initial_worker.pid();
    state::fs::write_sensitive_file(&config_path, "php: [\n")?;

    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host.clone())
            .await?;
    gateway_guard.attach_daemon(daemon);
    let operation_result = async {
        wait_for_job_scope_status(&paths, "system", JobStatus::Failed).await?;
        initial_worker.stop(Duration::from_secs(1)).await?;

        // The first scan records the failure; recovery runs on the 1 s retry scan.
        clock
            .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
            .await?;
        clock
            .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
            .await?;
        let job =
            wait_for_job_scope_status(&paths, &format!("project:{project_id}"), JobStatus::Failed)
                .await
                .context("waiting for the failed health recovery job after advancing time")?;

        let recovered_worker_pid = wait_for_seeded_worker(&paths, "8.4", worker_port).await?;

        let database = Database::open(&paths)?;
        let (http_port, _https_port) = host.gateway_listeners.ports();
        daemon::wait_for_readiness(
            daemon::ReadinessCheck::Http {
                host: "127.0.0.1".to_owned(),
                port: http_port,
                path: "/__pv/health".to_owned(),
            },
            &RUNTIME_READINESS,
        )
        .await?;
        let runtime_states = database.runtime_observed_states()?;

        assert_ne!(recovered_worker_pid, initial_worker_pid);
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(state::fs::read_to_string(&config_path)?, "php: [\n");
        assert!(runtime_states.iter().any(|state| {
            state.subject
                == RuntimeSubject::PhpWorker {
                    php_track: "8.4".to_owned(),
                }
                && state.status == RuntimeObservedStatus::Running
        }));

        Ok(())
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;

    propagate_after_cleanup(operation_result, cleanup_result)
}

#[tokio::test]
async fn blocking_client_rejects_protocol_mismatch_response() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    state::fs::ensure_layout(&paths)?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    let server = tokio::spawn(async move {
        let (mut stream, _address) = listener.accept().await?;
        let mut request = String::new();
        let mut reader = BufReader::new(&mut stream);
        reader.read_line(&mut request).await?;
        drop(reader);
        stream
            .write_all(
                format!(
                    "{}\n",
                    json!({
                        "type": "response",
                        "protocol_version": daemon::PROTOCOL_VERSION + 1,
                        "status": "accepted",
                        "message": "job accepted",
                        "job_id": "job_1",
                    })
                )
                .as_bytes(),
            )
            .await?;

        Ok::<(), anyhow::Error>(())
    });
    let client_paths = paths.clone();

    let result = tokio::task::spawn_blocking(move || {
        daemon::submit_job_blocking(client_paths, "reconcile", "system")
    })
    .await?;

    server.await??;
    assert!(matches!(
        result,
        Err(daemon::DaemonError::ProtocolMismatch {
            expected: daemon::PROTOCOL_VERSION,
            actual,
        }) if actual == daemon::PROTOCOL_VERSION + 1
    ));

    Ok(())
}

#[tokio::test]
async fn blocking_client_times_out_when_daemon_withholds_response() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    state::fs::ensure_layout(&paths)?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    let server = tokio::spawn(async move {
        let (mut stream, _address) = listener.accept().await?;
        let mut request = String::new();
        let mut reader = BufReader::new(&mut stream);
        reader.read_line(&mut request).await?;
        std::future::pending::<()>().await;

        Ok::<(), anyhow::Error>(())
    });
    clock::install_fake_for_test()
        .advance_when_waiting_in_background(&daemon::DAEMON_RESPONSE_TIMEOUT);
    let client_paths = paths.clone();
    let client = tokio::task::spawn_blocking(move || {
        daemon::submit_job_blocking(client_paths, "reconcile", "system")
    });

    let result = real::timeout(Duration::from_secs(5), client).await??;

    server.abort();
    assert!(matches!(
        result,
        Err(daemon::DaemonError::ProtocolTimedOut { phase }) if phase == "response"
    ));

    Ok(())
}

#[tokio::test]
async fn protocol_mismatch_returns_restart_guidance_without_creating_a_job() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let _jobs_lock = JobsLock::acquire(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;

    let mut lines = request_lines(
        &paths,
        json!({
            "protocol_version": 3,
            "command": "health",
        }),
    )
    .await?;
    lines.extend(
        request_lines(
            &paths,
            json!({
                "protocol_version": 3,
                "command": "run_job",
                "kind": "reconcile",
                "scope": "system",
            }),
        )
        .await?,
    );

    daemon.shutdown().await?;

    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "protocol_mismatch_returns_restart_guidance_without_creating_a_job",
        (lines, database.recent_jobs()?),
    )?;

    Ok(())
}

#[tokio::test]
async fn undecodable_requests_return_errors_and_daemon_stays_healthy() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let _jobs_lock = JobsLock::acquire(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;

    let invalid_json = request_lines_from_bytes(&paths, b"not-json").await?;
    let invalid_encoding = request_lines_from_bytes(&paths, b"\xff").await?;
    let unknown_command = request_lines(
        &paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "unknown",
        }),
    )
    .await?;
    let duplicate_version_request = format!(
        r#"{{"command":"health","protocol_version":{version},"protocol_version":{version}}}"#,
        version = daemon::PROTOCOL_VERSION,
    );
    let duplicate_version =
        request_lines_from_bytes(&paths, duplicate_version_request.as_bytes()).await?;
    let client_paths = paths.clone();
    let health = tokio::task::spawn_blocking(move || daemon::health_blocking(client_paths)).await?;

    daemon.shutdown().await?;

    assert!(Database::open(&paths)?.recent_jobs()?.is_empty());
    health?;
    for reply in [
        &invalid_json,
        &invalid_encoding,
        &unknown_command,
        &duplicate_version,
    ] {
        assert_eq!(reply.len(), 1, "expected one error reply, got {reply:?}");
    }
    assert_debug_snapshot!((
        invalid_json,
        invalid_encoding,
        unknown_command,
        duplicate_version
    ));

    Ok(())
}

#[tokio::test]
async fn idle_client_without_newline_does_not_block_health_requests() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;
    let mut idle_stream = UnixStream::connect(paths.daemon_socket()).await?;

    idle_stream.write_all(b"{").await?;

    let lines = real::timeout(
        Duration::from_secs(2),
        request_lines(
            &paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "health",
            }),
        ),
    )
    .await??;

    daemon.shutdown().await?;

    assert_debug_snapshot!(lines);

    Ok(())
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn daemon_process_identity_is_scoped_to_the_current_boot() -> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    state::fs::ensure_layout(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    let pid = std::process::id();
    let start_identity = platform::inspect_process_start_identity(pid)?
        .ok_or_else(|| anyhow!("test process has no start identity"))?;
    let current_boot = platform::current_boot_session_id()?;
    let previous_boot =
        platform::BootSessionId::try_from("00000000-0000-0000-0000-000000000001".to_owned())?;
    assert_ne!(current_boot, previous_boot);

    for (boot_session_id, previous_boot) in [(current_boot, false), (previous_boot, true)] {
        let value = json!({
            "pid": pid,
            "start_identity": start_identity,
            "boot_session_id": boot_session_id,
        });
        let record = serde_json::to_string(&value)?;
        state::fs::write_sensitive_file(&paths.daemon_process_record(), &record)?;
        let process: daemon::DaemonProcess = serde_json::from_value(value)?;

        let capture_paths = paths.clone();
        let captured =
            spawn_blocking(move || daemon::daemon_process_for_stop(&capture_paths)).await?;
        let capture_absent = match captured {
            Ok(None) => true,
            Err(daemon::DaemonError::RuntimeProcessIdentityChanged { pid: recorded_pid })
                if recorded_pid == pid =>
            {
                false
            }
            Err(error) => return Err(error.into()),
            Ok(Some(_)) => bail!("captured the foreign test process as the daemon"),
        };
        let wait = spawn_blocking(move || process.wait_for_exit());
        if !previous_boot {
            clock
                .advance_when_waiting(&daemon::DAEMON_EXIT_GRACE)
                .await?;
        }
        let wait_complete = match wait.await? {
            Ok(()) => true,
            Err(daemon::DaemonError::RuntimeCleanupUnproven {
                pid: recorded_pid, ..
            }) if recorded_pid == pid => false,
            Err(error) => return Err(error.into()),
        };
        crate::file_events::wait_for_file_events_before_now().await?;
        let admitted = match daemon::RunningDaemon::start_without_managed_resource_adapters(
            paths.clone(),
            host.clone(),
        )
        .await
        {
            Ok(daemon) => {
                daemon.shutdown().await?;
                true
            }
            Err(daemon::DaemonError::RuntimeCleanupUnproven {
                pid: recorded_pid, ..
            }) if recorded_pid == pid => false,
            Err(error) => return Err(error.into()),
        };

        assert_eq!(
            state::fs::read_to_string(&paths.daemon_process_record())?,
            record
        );
        assert_eq!(
            platform::inspect_process_start_identity(pid)?,
            Some(start_identity)
        );
        assert!(!platform::process_is_zombie(pid)?);
        assert_eq!(
            admitted, previous_boot,
            "startup with previous boot={previous_boot}"
        );
        assert_eq!(
            wait_complete, previous_boot,
            "wait with previous boot={previous_boot}"
        );
        assert_eq!(
            capture_absent, previous_boot,
            "capture with previous boot={previous_boot}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn start_removes_stale_socket_before_binding() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));

    state::fs::ensure_layout(&paths)?;
    let stale_listener = tokio::net::UnixListener::bind(paths.daemon_socket())?;
    drop(stale_listener);

    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;
    let lines = request_lines(
        &paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "health",
        }),
    )
    .await?;

    daemon.shutdown().await?;

    assert_debug_snapshot!(lines);

    Ok(())
}

#[tokio::test]
async fn disconnected_job_stream_still_persists_final_status() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    seed_foundation_caddy(&paths)?;
    let mut gateway_guard = SeededGatewayGuard::new(paths.clone())?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    gateway_guard.attach_daemon(daemon);

    let request_result = async {
        send_raw_request(
            &paths,
            &format!(
                "{}\n",
                json!({
                    "protocol_version": daemon::PROTOCOL_VERSION,
                    "command": "run_job",
                    "kind": "reconcile",
                    "scope": "system",
                })
            ),
        )
        .await?;
        let health_lines = request_lines(
            &paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "health",
            }),
        )
        .await?;
        assert_eq!(health_lines.len(), 1);
        assert_eq!(health_lines[0]["type"], json!("response"));
        assert_eq!(
            health_lines[0]["protocol_version"],
            json!(daemon::PROTOCOL_VERSION)
        );
        assert_eq!(health_lines[0]["status"], json!("ok"));
        assert_eq!(health_lines[0]["message"], json!("daemon healthy"));

        wait_for_succeeded_job_count(&paths, "system", 2).await?;

        Ok::<(), anyhow::Error>(())
    }
    .await;
    let cleanup_result = gateway_guard.shutdown_and_cleanup().await;
    propagate_after_cleanup(request_result, cleanup_result)?;

    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "disconnected_job_stream_still_persists_final_status",
        database.recent_jobs()?,
    )?;

    Ok(())
}

#[tokio::test]
async fn project_config_watcher_enqueues_project_reconciliation() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project_path = tempdir.path().join("project");
    let config_path = project_path.join("pv.yml");
    state::fs::write_sensitive_file(&config_path, "php: '8.3'\n")?;
    let mut database = Database::open(&paths)?;
    state::testing::transaction(&mut database, |transaction| {
        transaction.execute(
            "INSERT INTO projects (id, project_slug, path, primary_hostname, config_path, created_at, updated_at)
            VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "project_1",
                project_path.as_str(),
                "project.test",
                config_path.as_str(),
                "2026-05-24T00:00:00Z",
                "2026-05-24T00:00:00Z",
            ],
        )?;

        Ok(())
    })?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;

    write_file_after_modified_time_tick(
        &config_path,
        "env:\n  APP_URL: \"${url}\"\n  APP_NAME: watched\n",
    )
    .await?;

    let job = wait_for_succeeded_job_scope(&paths, "project:project_1").await?;

    daemon.shutdown().await?;

    assert_eq!(job.kind, "reconcile");
    assert_eq!(job.scope, "project:project_1");
    assert_eq!(job.status, JobStatus::Succeeded);
    assert_eq!(job.summary.as_deref(), Some("Project env rendered"));
    assert_eq!(
        state::fs::read_to_string(&project_path.join(".env"))?,
        "# >>> PV MANAGED\nAPP_NAME=watched\nAPP_URL=https://project.test\n# <<< PV MANAGED\n"
    );

    Ok(())
}

#[tokio::test]
async fn project_config_watcher_follows_a_project_linked_after_startup() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project_path = tempdir.path().join("project");
    let config_path = project_path.join("pv.yml");
    state::fs::write_sensitive_file(&config_path, "php: '8.3'\n")?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;

    // `pv link` commits the Project, then asks the daemon to reconcile it.
    let mut database = Database::open(&paths)?;
    state::testing::transaction(&mut database, |transaction| {
        transaction.execute(
            "INSERT INTO projects (id, project_slug, path, primary_hostname, config_path, created_at, updated_at)
            VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "project_1",
                project_path.as_str(),
                "project.test",
                config_path.as_str(),
                "2026-05-24T00:00:00Z",
                "2026-05-24T00:00:00Z",
            ],
        )?;

        Ok(())
    })?;
    drop(database);
    let client_paths = paths.clone();
    let linked = tokio::task::spawn_blocking(move || {
        daemon::submit_job_blocking(client_paths, "reconcile", "project:project_1")
    })
    .await??;
    wait_for_succeeded_job_id(&paths, &linked.id).await?;
    state::fs::write_sensitive_file(
        &config_path,
        "env:\n  APP_URL: \"${url}\"\n  APP_NAME: watched\n",
    )?;
    let watched = wait_for_succeeded_job_count(&paths, "project:project_1", 2).await;

    daemon.shutdown().await?;
    watched?;
    assert_eq!(
        state::fs::read_to_string(&project_path.join(".env"))?,
        "# >>> PV MANAGED\nAPP_NAME=watched\nAPP_URL=https://project.test\n# <<< PV MANAGED\n"
    );

    Ok(())
}

#[tokio::test]
async fn worktree_discovery_follows_git_worktree_events() -> Result<()> {
    let host = crate::host::test_host()?;
    let tempdir = tempdir()?;
    let root = state::fs::canonicalize(tempdir.path())?;
    let paths = PvPaths::for_home(root.join("home"));
    let main_checkout = root.join("acme");
    state::fs::ensure_user_dir(&main_checkout.join(".git"))?;
    state::fs::write_sensitive_file(&main_checkout.join("pv.yml"), "serve: false\n")?;
    Database::open(&paths)?.link_project(LinkProjectInput {
        path: main_checkout.clone(),
        original_path: main_checkout.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: main_checkout.join("pv.yml"),
        desired_php_track: None,
    })?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    // Startup reconciliation can't install the Gateway without an artifact manifest, so it fails
    // after discovery ran.
    let startup = wait_for_job_scope_status(&paths, "system", JobStatus::Failed).await;

    // `git worktree add` checks the worktree out and registers it under `.git/worktrees/`.
    let worktree = root.join("worktrees/feature");
    let entry = main_checkout.join(".git/worktrees/feature");
    state::fs::write_sensitive_file(&worktree.join("pv.yml"), "serve: false\n")?;
    state::fs::write_sensitive_file(&worktree.join(".git"), &format!("gitdir: {entry}\n"))?;
    state::fs::write_sensitive_file(&entry.join("gitdir"), &format!("{worktree}/.git\n"))?;
    // The 30-second health scan would find it too, so this waits for less.
    let discovered = real::timeout(Duration::from_secs(10), async {
        loop {
            match Database::open(&paths).and_then(|database| database.discovered_projects()) {
                Ok(discovered) if discovered.is_empty() => {}
                result => return result,
            }
            clock::poll(JOB_STATUS_POLL_INTERVAL).await;
        }
    })
    .await;

    daemon.shutdown().await?;
    startup?;
    let discovered =
        discovered.map_err(|_elapsed| anyhow!("the worktree was not discovered"))??;
    assert_eq!(
        discovered
            .iter()
            .map(|project| project.path.as_str())
            .collect::<Vec<_>>(),
        vec![worktree.as_str()]
    );

    Ok(())
}

#[tokio::test]
async fn dns_resolver_answers_udp_and_tcp_queries_and_survives_malformed_udp() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;
    let port = dns_port(&paths)?;
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    socket
        .send_to(b"not-a-dns-query", dns_address(port))
        .await?;

    let a_response = udp_dns_query(port, &dns_query("acme.test.", RecordType::A)?).await?;
    assert_common_dns_response(&a_response, "acme.test.", RecordType::A)?;
    assert_loopback_answer(
        &a_response,
        "acme.test.",
        RecordType::A,
        RData::A(A::new(127, 0, 0, 1)),
    )?;

    let aaaa_response = udp_dns_query(port, &dns_query("acme.test.", RecordType::AAAA)?).await?;
    assert_common_dns_response(&aaaa_response, "acme.test.", RecordType::AAAA)?;
    assert_nodata_soa(&aaaa_response)?;

    let mx_response = udp_dns_query(port, &dns_query("acme.test.", RecordType::MX)?).await?;
    assert_common_dns_response(&mx_response, "acme.test.", RecordType::MX)?;
    assert_nodata_soa(&mx_response)?;

    let external_response = udp_dns_query(port, &dns_query("example.com.", RecordType::A)?).await?;
    assert_common_dns_response(&external_response, "example.com.", RecordType::A)?;
    assert!(external_response.answers.is_empty());
    assert!(external_response.authorities.is_empty());

    let tcp_response = tcp_dns_query(port, &dns_query("acme.test.", RecordType::A)?).await?;
    assert_common_dns_response(&tcp_response, "acme.test.", RecordType::A)?;
    assert_loopback_answer(
        &tcp_response,
        "acme.test.",
        RecordType::A,
        RData::A(A::new(127, 0, 0, 1)),
    )?;

    let tcp_aaaa_response =
        tcp_dns_query(port, &dns_query("acme.test.", RecordType::AAAA)?).await?;
    assert_common_dns_response(&tcp_aaaa_response, "acme.test.", RecordType::AAAA)?;
    assert_nodata_soa(&tcp_aaaa_response)?;
    let soa_response = tcp_dns_query(port, &dns_query("test.", RecordType::SOA)?).await?;
    assert_common_dns_response(&soa_response, "test.", RecordType::SOA)?;
    assert_eq!(soa_response.answers, tcp_aaaa_response.authorities);
    assert!(soa_response.authorities.is_empty());

    daemon.shutdown().await?;

    Ok(())
}

#[tokio::test]
async fn dns_resolver_falls_back_when_preferred_port_is_unavailable() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let preferred_dns_port_blockers = bind_preferred_dns_port_pair().await?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;
    let port = dns_port(&paths)?;

    if preferred_dns_port_blockers.is_none() && port == DNS_PREFERRED_PORT {
        daemon.shutdown().await?;
        return Ok(());
    }

    assert_ne!(port, DNS_PREFERRED_PORT);
    assert!((RUNTIME_PORT_FALLBACK_START..=RUNTIME_PORT_FALLBACK_END).contains(&port));

    daemon.shutdown().await?;

    Ok(())
}

#[tokio::test]
async fn dns_resolver_start_does_not_reassign_persisted_port_on_bind_conflict() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let (bound_dns_port, _tcp_listener, _udp_socket) = bind_loopback_tcp_udp_pair()?;
    let mut database = Database::open(&paths)?;
    database.assign_port(
        PortRequest::dns(bound_dns_port, bound_dns_port, bound_dns_port),
        |candidate| candidate == bound_dns_port,
    )?;
    drop(database);

    crate::file_events::wait_for_file_events_before_now().await?;
    let result = daemon::RunningDaemon::start(paths.clone(), crate::host::test_host()?).await;
    if let Ok(daemon) = result {
        daemon.shutdown().await?;
        return Err(anyhow!(
            "daemon started after persisted DNS port bind conflict"
        ));
    }
    let error = result
        .err()
        .ok_or_else(|| anyhow!("missing daemon error"))?;
    let persisted_port = dns_port(&paths)?;

    assert!(matches!(
        error,
        daemon::DaemonError::DnsBind {
            port,
            ..
        } if port == bound_dns_port
    ));
    assert_eq!(persisted_port, bound_dns_port);
    assert!(!state::fs::path_entry_exists(&paths.daemon_socket())?);

    Ok(())
}

fn assert_with_normalized_timestamps(
    name: &'static str,
    snapshot: impl std::fmt::Debug,
) -> Result<()> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");

    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
        Ok::<(), anyhow::Error>(())
    })
}

#[derive(Debug)]
struct ScriptedManifestClient {
    body: &'static str,
    request_count: Arc<Mutex<usize>>,
}

impl ScriptedManifestClient {
    fn new(body: &'static str) -> Self {
        Self {
            body,
            request_count: Arc::new(Mutex::new(0)),
        }
    }

    fn request_count(&self) -> Arc<Mutex<usize>> {
        Arc::clone(&self.request_count)
    }
}

impl resources::ResourceHttpClient for ScriptedManifestClient {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        let mut request_count = self.request_count.lock().map_err(|_poison| {
            resources::ResourcesError::HttpRequestFailed {
                url: url.to_string(),
                reason: "manifest request count lock poisoned".to_string(),
            }
        })?;
        *request_count += 1;

        Ok(self.body.to_string())
    }

    fn download(&self, url: &str, _writer: &mut dyn std::io::Write) -> resources::Result<()> {
        Err(resources::ResourcesError::HttpRequestFailed {
            url: url.to_string(),
            reason: "downloads are not used by update checks".to_string(),
        })
    }
}

fn manifest_request_count(request_count: &Arc<Mutex<usize>>) -> Result<usize> {
    request_count
        .lock()
        .map(|count| *count)
        .map_err(|_poison| anyhow!("manifest request count lock poisoned"))
}

async fn send_raw_request(paths: &PvPaths, request: &str) -> Result<()> {
    let mut stream = UnixStream::connect(paths.daemon_socket()).await?;
    stream.write_all(request.as_bytes()).await?;
    stream.shutdown().await?;

    Ok(())
}

async fn request_lines(paths: &PvPaths, request: Value) -> Result<Vec<Value>> {
    let request = serde_json::to_string(&request)?;
    request_lines_from_bytes(paths, request.as_bytes()).await
}

async fn request_lines_from_bytes(paths: &PvPaths, request: &[u8]) -> Result<Vec<Value>> {
    let limit = REQUEST_LINES_TIMEOUT;
    let deadline = real::now() + limit;
    let request_payload = String::from_utf8_lossy(request);
    let mut lines = Vec::new();
    let mut stream = request_step(
        deadline,
        UnixStream::connect(paths.daemon_socket()),
        &paths.daemon_socket(),
        &request_payload,
        "connect",
        limit,
        &lines,
    )
    .await?;
    request_step(
        deadline,
        stream.write_all(request),
        &paths.daemon_socket(),
        &request_payload,
        "request write",
        limit,
        &lines,
    )
    .await?;
    request_step(
        deadline,
        stream.write_all(b"\n"),
        &paths.daemon_socket(),
        &request_payload,
        "newline write",
        limit,
        &lines,
    )
    .await?;

    let mut reader = BufReader::new(stream);

    loop {
        let mut line = String::new();
        let bytes = request_step(
            deadline,
            reader.read_line(&mut line),
            &paths.daemon_socket(),
            &request_payload,
            "response read",
            limit,
            &lines,
        )
        .await?;

        if bytes == 0 {
            break;
        }

        lines.push(serde_json::from_str(line.trim_end())?);
    }

    Ok(lines)
}

async fn request_step<T, E>(
    deadline: Instant,
    operation: impl Future<Output = std::result::Result<T, E>>,
    endpoint: &Utf8Path,
    request_payload: &str,
    stage: &str,
    limit: Duration,
    partial_responses: &[Value],
) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    match real::timeout(deadline.saturating_duration_since(real::now()), operation).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.into()).with_context(|| {
            format!(
                "daemon request {request_payload} failed during {stage} at {endpoint}; partial responses: {}",
                Value::Array(partial_responses.to_vec())
            )
        }),
        Err(_elapsed) => Err(anyhow!(
            "daemon request {request_payload} exceeded its {limit:?} deadline during {stage}; partial responses: {}",
            Value::Array(partial_responses.to_vec())
        )),
    }
}

async fn wait_for_succeeded_job_id(paths: &PvPaths, id: &str) -> Result<JobRecord> {
    wait_for_job_id_status(paths, id, JobStatus::Succeeded).await
}

async fn wait_for_job_id_status(paths: &PvPaths, id: &str, status: JobStatus) -> Result<JobRecord> {
    let deadline = real::now() + JOB_STATUS_WAIT_TIMEOUT;

    loop {
        let database = Database::open(paths)?;
        if let Some(job) = database
            .recent_jobs()?
            .into_iter()
            .find(|job| job.id == id && job.status == status)
        {
            return Ok(job);
        }

        if real::now() >= deadline {
            break;
        }

        clock::poll(JOB_STATUS_POLL_INTERVAL).await;
    }

    Err(anyhow!("{status:?} job with id {id:?} was not recorded"))
}

async fn wait_for_path(path: &Utf8Path) -> Result<()> {
    real::timeout(TARGETED_SCENARIO_TIMEOUT, async {
        loop {
            if path.exists() {
                return;
            }
            clock::poll(JOB_STATUS_POLL_INTERVAL).await;
        }
    })
    .await
    .map_err(|_elapsed| anyhow!("file {path} was not created"))
}

async fn wait_for_succeeded_job_scope(paths: &PvPaths, scope: &str) -> Result<JobRecord> {
    wait_for_job_scope_status(paths, scope, JobStatus::Succeeded).await
}

async fn wait_for_job_scope_status(
    paths: &PvPaths,
    scope: &str,
    status: JobStatus,
) -> Result<JobRecord> {
    let deadline = real::now() + JOB_STATUS_WAIT_TIMEOUT;

    loop {
        let jobs = Database::open(paths)?.recent_jobs()?;
        if let Some(job) = jobs
            .iter()
            .find(|job| job.scope == scope && job.status == status)
        {
            return Ok(job.clone());
        }

        if real::now() >= deadline {
            let last_job = jobs.iter().find(|job| job.scope == scope);
            bail!(
                "{status:?} job with scope {scope:?} was not recorded after {JOB_STATUS_WAIT_TIMEOUT:?}\nLast job seen: {last_job:#?}"
            );
        }

        clock::poll(JOB_STATUS_POLL_INTERVAL).await;
    }
}

async fn wait_for_succeeded_job_count(
    paths: &PvPaths,
    scope: &str,
    expected_count: usize,
) -> Result<()> {
    let deadline = real::now() + JOB_STATUS_WAIT_TIMEOUT;

    loop {
        let succeeded_count = Database::open(paths)?
            .recent_jobs()?
            .into_iter()
            .filter(|job| job.scope == scope && job.status == JobStatus::Succeeded)
            .count();
        if succeeded_count >= expected_count {
            return Ok(());
        }

        if real::now() >= deadline {
            break;
        }

        clock::poll(JOB_STATUS_POLL_INTERVAL).await;
    }

    Err(anyhow!(
        "expected {expected_count} succeeded jobs with scope {scope:?}"
    ))
}

async fn write_file_after_modified_time_tick(path: &camino::Utf8Path, content: &str) -> Result<()> {
    let before = state::fs::modified_at(path)?;

    for _attempt in 0..20 {
        clock::poll(Duration::from_millis(100)).await;
        state::fs::write_sensitive_file(path, content)?;

        if state::fs::modified_at(path)? != before {
            return Ok(());
        }
    }

    Err(anyhow!("modified time did not advance for {path}"))
}

fn dns_query(name: &str, record_type: RecordType) -> Result<Vec<u8>> {
    let query = Query::query(Name::from_str(name)?, record_type);
    let mut message = Message::new(42, MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    message.add_query(query);

    Ok(message.to_bytes()?)
}

fn dns_port(paths: &PvPaths) -> Result<u16> {
    let database = Database::open(paths)?;
    let port = database
        .assigned_ports()?
        .into_iter()
        .find_map(|assignment| match assignment.owner {
            PortOwner::Dns => Some(assignment.port),
            _ => None,
        });

    port.ok_or_else(|| anyhow!("DNS port was not assigned"))
}

async fn udp_dns_query(port: u16, query: &[u8]) -> Result<Message> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    socket.send_to(query, dns_address(port)).await?;
    let mut response = vec![0; 512];
    let (length, _address) =
        real::timeout(Duration::from_secs(2), socket.recv_from(&mut response)).await??;
    response.truncate(length);

    Ok(Message::from_vec(&response)?)
}

async fn tcp_dns_query(port: u16, query: &[u8]) -> Result<Message> {
    let query_length = u16::try_from(query.len())?;
    let mut stream = TcpStream::connect(dns_address(port)).await?;
    stream.write_all(&query_length.to_be_bytes()).await?;
    stream.write_all(query).await?;

    let mut length_prefix = [0; 2];
    real::timeout(
        Duration::from_secs(2),
        stream.read_exact(&mut length_prefix),
    )
    .await??;
    let response_length = usize::from(u16::from_be_bytes(length_prefix));
    let mut response = vec![0; response_length];
    real::timeout(Duration::from_secs(2), stream.read_exact(&mut response)).await??;

    Ok(Message::from_vec(&response)?)
}

fn dns_address(port: u16) -> SocketAddr {
    SocketAddr::from((platform::DNS_LISTEN_ADDRESS, port))
}

async fn bind_preferred_dns_port_pair() -> Result<Option<(StdTcpListener, StdUdpSocket)>> {
    for _attempt in 0..100 {
        match bind_loopback_tcp_udp_at(DNS_PREFERRED_PORT) {
            Ok(blockers) => return Ok(Some(blockers)),
            Err(error) if error.kind() == ErrorKind::AddrInUse => {
                clock::poll(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }

    if !daemon::dns_port_available(DNS_PREFERRED_PORT) {
        return Ok(None);
    }

    Err(anyhow!(
        "could not bind preferred DNS port {DNS_PREFERRED_PORT} after waiting for parallel tests"
    ))
}

fn bind_loopback_tcp_udp_at(port: u16) -> io::Result<(StdTcpListener, StdUdpSocket)> {
    let tcp_listener = StdTcpListener::bind(dns_address(port))?;
    let udp_socket = StdUdpSocket::bind(dns_address(port))?;

    Ok((tcp_listener, udp_socket))
}

fn bind_loopback_tcp_udp_pair() -> Result<(u16, StdTcpListener, StdUdpSocket)> {
    let port = pv_fake::port()?;

    Ok((
        port,
        StdTcpListener::bind(dns_address(port))?,
        StdUdpSocket::bind(dns_address(port))?,
    ))
}

fn assert_common_dns_response(
    response: &Message,
    name: &str,
    record_type: RecordType,
) -> Result<()> {
    assert_eq!(response.metadata.message_type, MessageType::Response);
    assert_eq!(response.metadata.op_code, OpCode::Query);
    assert!(response.metadata.recursion_desired);
    assert!(response.metadata.authoritative);
    assert!(!response.metadata.recursion_available);
    assert_eq!(response.metadata.response_code, ResponseCode::NoError);
    assert_eq!(response.queries.len(), 1);

    let Some(query) = response.queries.first() else {
        return Err(anyhow!("response did not preserve the query section"));
    };
    assert_eq!(query.name(), &Name::from_str(name)?);
    assert_eq!(query.query_type(), record_type);
    assert_eq!(query.query_class(), DNSClass::IN);

    Ok(())
}

fn assert_nodata_soa(response: &Message) -> Result<()> {
    assert!(response.answers.is_empty());
    assert_eq!(response.authorities.len(), 1);
    let authority = &response.authorities[0];
    assert_eq!(authority.name, Name::from_str("test.")?);
    assert_eq!(authority.dns_class, DNSClass::IN);
    assert_eq!(authority.ttl, EXPECTED_DNS_TTL_SECONDS);
    let RData::SOA(soa) = &authority.data else {
        bail!("NODATA response did not contain a zone SOA");
    };
    assert_eq!(soa.minimum, EXPECTED_DNS_TTL_SECONDS);
    Ok(())
}

fn assert_loopback_answer(
    response: &Message,
    name: &str,
    record_type: RecordType,
    expected_data: RData,
) -> Result<()> {
    assert_eq!(response.answers.len(), 1);

    let Some(answer) = response.answers.first() else {
        return Err(anyhow!("response did not include an answer"));
    };
    assert_eq!(&answer.name, &Name::from_str(name)?);
    assert_eq!(answer.record_type(), record_type);
    assert_eq!(answer.dns_class, DNSClass::IN);
    assert_eq!(answer.ttl, EXPECTED_DNS_TTL_SECONDS);
    assert_eq!(&answer.data, &expected_data);

    Ok(())
}
