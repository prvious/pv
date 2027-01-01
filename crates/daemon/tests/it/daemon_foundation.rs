use crate::daemon_fixture::{
    JOB_STATUS_POLL_INTERVAL, JOB_STATUS_WAIT_TIMEOUT, REQUEST_LINES_TIMEOUT,
    advance_to_health_recovery, finish_checks, job_request, open_request, request_lines,
    request_lines_from_bytes, seed_foundation_caddy, seed_foundation_caddy_with, seed_php_pair,
    seed_worker_port, start_daemon, start_without_adapters, wait_for_finished_job,
    wait_for_health_scan, wait_for_jobs, wait_for_scope, with_daemon,
};
use crate::host::{
    assert_phase_time_within_execution, daemon_log_events, link_named_project, link_project,
    poll_until, reconciliation_phase_events, timestamp_settings, wait_until,
    write_postgres_support_files,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use daemon::{DaemonError, HostIntegration, RunningDaemon, RuntimeCatalog};
use futures_util::{FutureExt, StreamExt};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{DNSClass, Name, RData, RecordType};
use hickory_proto::serialize::binary::BinEncodable;
use insta::assert_debug_snapshot;
use platform::clock::{self, real};
#[cfg(target_os = "macos")]
use platform::{KeychainCertificate, KeychainTrustResult, PlatformError};
use protocol::DaemonResponse;
use pv_fake::{
    EventKind, FakeSettings, InstalledFake, Persona, propagate_after_cleanup, write_fixture,
};
use resources::ResourceHttpClient;
use resources::testing::{
    FixtureArtifact, MANIFEST_URL, ObservedClient, Request, ScriptedClient,
    manifest_with_resources, single_track,
};
use rusqlite::{Connection, params};
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Value, json};
use state::testing::{initialized_home, project_input, test_database, test_home};
use state::{
    DNS_PREFERRED_PORT, Database, JobRecord, JobStatus, JobsLock, PortRequest, ProjectRecord,
    PvPaths, RUNTIME_PORTS, RuntimeObservedStatus, RuntimeSubject, StateError, UpdateLock,
};
use std::assert_matches;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::process::Stdio;
use std::str::FromStr;
#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket, UnixListener, UnixStream};
use tokio::sync::mpsc::unbounded_channel;
use tokio::task::spawn_blocking;

const EXPECTED_DNS_TTL_SECONDS: u32 = 5;
const RUNTIME_READINESS: clock::Limit =
    clock::Limit::new("test runtime readiness", Duration::from_secs(5));
const TARGETED_SCENARIO_TIMEOUT: Duration = Duration::from_secs(60);

fn caddy_manifest() -> String {
    let mut caddy = FixtureArtifact::new("caddy", "2.11.4-pv1", "any");
    caddy.entry["sha256"] = "a".repeat(64).into();
    caddy.entry["size"] = 1.into();
    caddy.entry["published_at"] = "2026-06-08T00:00:00Z".into();
    manifest_with_resources(&[single_track("caddy", "2", &[&caddy])])
}

#[tokio::test]
async fn socket_protocol_streams_job_progress_and_persists_final_status() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    seed_foundation_caddy(&paths)?;
    let lines = with_gateway(&paths, async |gateway| {
        gateway.start(host).await?;
        wait_for_succeeded_job_id(&paths, "job_000001").await?;
        request_lines(&paths, job_request("reconcile", "system")).await
    })
    .await?;

    let jobs = Database::open(&paths)?.recent_jobs()?;
    let job_id = lines[0]["job_id"].as_str().context("missing job ID")?;
    let mut phase_events = reconciliation_phase_events(&paths, job_id)?;
    assert_phase_time_within_execution(&phase_events)?;
    for event in &mut phase_events {
        let record = event.as_object_mut().context("expected a phase object")?;
        for field in ["timestamp", "job_id", "elapsed_ms", "total_execution_ms"] {
            record.remove(field);
        }
    }
    assert_debug_snapshot!("system_reconciliation_phases", phase_events);

    let _settings = timestamp_settings().bind_to_scope();
    assert_debug_snapshot!((lines, jobs));
    Ok(())
}

#[tokio::test]
async fn gateway_lookup_failure_streams_and_records_failed_gateway_phase() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths, mut database) = test_database()?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "2.11.4-pv1",
        &paths.resources().join("caddy/2/releases/missing"),
    )?;
    let daemon = start_without_adapters(&paths, host).await?;
    wait_for_scope(&paths, 1, "system", JobStatus::Failed).await?;
    let response = request_lines(&paths, job_request("reconcile", "resource:caddy:2")).await;
    daemon.shutdown().await?;
    let lines = response?;

    let job = database
        .recent_jobs()?
        .into_iter()
        .find(|job| job.scope == "resource:caddy:2")
        .context("missing Gateway reconciliation job")?;
    assert_eq!(job.status, JobStatus::Failed);

    let sequence = lines.iter().filter_map(|event| {
        let step = match event["type"].as_str()? {
            "progress" if event["message"] == "gateway" => "gateway",
            "job_failed" => "job_failed",
            _ => return None,
        };
        assert_eq!(event["job_id"], job.id);
        Some(step)
    });
    assert_eq!(sequence.collect::<Vec<_>>(), ["gateway", "job_failed"]);

    let phases = reconciliation_phase_events(&paths, &job.id)?;
    assert_phase_time_within_execution(&phases)?;
    let mut gateway = phases.iter().filter(|event| event["phase"] == "gateway");
    let failed = gateway.next().context("missing Gateway phase")?;
    assert_eq!(failed["subject"], "gateway");
    assert_eq!(failed["outcome"], "failed");
    assert!(gateway.next().is_none());
    Ok(())
}

#[tokio::test]
async fn rejected_requests_leave_the_daemon_healthy_and_the_queue_empty() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let _jobs_lock = JobsLock::acquire(&paths)?;
    let daemon = start_daemon(&paths).await?;

    let version = daemon::PROTOCOL_VERSION;
    let duplicate = format!(
        r#"{{"command":"health","protocol_version":{version},"protocol_version":{version}}}"#
    );
    let mut replies = vec![
        request_lines_from_bytes(&paths, b"not-json").await?,
        request_lines_from_bytes(&paths, b"\xff").await?,
        request_lines_from_bytes(&paths, duplicate.as_bytes()).await?,
    ];
    daemon::health(&paths).await?;

    let mut old_job = job_request("reconcile", "system");
    old_job["protocol_version"] = json!(version - 1);
    for request in [
        json!({"protocol_version": version, "command": "unknown"}),
        json!({"protocol_version": version - 1, "command": "health"}),
        json!({"protocol_version": version - 1, "command": "runtime_crashed"}),
        old_job,
        job_request("unsupported", "system"),
        job_request("reconcile", "project:"),
        job_request("reconcile", "project:missing"),
        job_request("reconcile", &format!("project:{}:", "x".repeat(256))),
        job_request("update", "project:project_1"),
    ] {
        replies.push(request_lines(&paths, request).await?);
    }
    let client_result = daemon::submit_job(&paths, "unsupported", "system").await;
    let health = daemon::health(&paths).await;

    daemon.shutdown().await?;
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
    let (_tempdir, paths) = test_home()?;
    let _admission = state::RuntimeLifecycleLock::acquire_shared(&paths)
        .context("acquiring the fixture runtime lifecycle lock")?;
    let _helper = state::HelperLifecycleLock::acquire(&paths)
        .context("acquiring the fixture helper lifecycle lock")?;
    seed_foundation_caddy(&paths)?;
    let snapshot = with_gateway(&paths, async |gateway| {
        let update_lock =
            UpdateLock::acquire(&paths).context("acquiring the initial update lock")?;
        let jobs_lock = JobsLock::acquire(&paths).context("acquiring the initial jobs lock")?;
        gateway
            .start(host)
            .await
            .context("starting the fixture daemon")?;
        let run_job_lines = request_lines(&paths, job_request("reconcile", "system")).await?;
        let health_lines = health_request(&paths).await?;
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
        wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;

        let database = Database::open(&paths)?;
        let run_job_lines =
            normalize_lock_path(run_job_lines, paths.jobs_lock().as_str(), "<jobs-lock>");
        let update_check_lines = normalize_lock_path(
            update_check_lines,
            paths.update_lock().as_str(),
            "<update-lock>",
        );

        Ok((
            run_job_lines,
            health_lines,
            update_check_lines,
            database.recent_jobs()?,
        ))
    })
    .await?;

    let _settings = timestamp_settings().bind_to_scope();
    assert_debug_snapshot!(snapshot);
    Ok(())
}

#[tokio::test]
async fn exclusive_lifecycle_admission_blocks_daemon_before_layout_creation() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let _admission = state::RuntimeLifecycleLock::acquire_exclusive(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    assert!(
        matches!(RunningDaemon::start(paths.clone(), crate::host::test_host()?).await,
        Err(daemon::DaemonError::State(state::StateError::CoordinationLockHeld { path }))
            if path == paths.runtime_lifecycle_lock())
    );
    assert!(!state::fs::path_entry_exists(paths.root())?);
    Ok(())
}

#[tokio::test]
async fn daemon_shutdown_cancels_startup_reconciliation_waiting_for_jobs_lock() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    let jobs_lock = JobsLock::acquire(&paths)?;
    let daemon = start_without_adapters(&paths, host).await?;

    real::timeout(Duration::from_secs(1), daemon.shutdown()).await??;
    drop(jobs_lock);
    clock::poll(Duration::from_millis(100)).await;

    let _jobs_lock = JobsLock::acquire(&paths)?;
    assert!(Database::open(&paths)?.recent_jobs()?.is_empty());

    Ok(())
}

async fn shutdown_waits_for_release<E>(
    shutdown: impl Future<Output = Result<(), E>>,
    release: impl FnOnce() -> Result<()>,
) -> Result<()>
where
    anyhow::Error: From<E>,
{
    let mut shutdown = pin!(shutdown);
    let early = real::timeout(Duration::from_millis(100), &mut shutdown).await;
    release()?;
    if let Ok(result) = early {
        result?;
        bail!("daemon shutdown finished while the job was blocked");
    }
    real::timeout(Duration::from_secs(5), shutdown).await??;
    Ok(())
}

#[tokio::test]
async fn daemon_shutdown_drains_foreground_database_initialization() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    seed_foundation_caddy(&paths)?;
    with_gateway(&paths, async |gateway| {
        gateway.daemon = Some(start_daemon(&paths).await?);
        wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;

        let release = paths.resources().join("postgres/18/releases/18.0-pv1");
        let resume = paths.home().join("resume-initdb");
        let initdb = pv_fake::install_with_settings(
            &release.join("bin/initdb"),
            Persona::Initdb,
            FakeSettings {
                start_hold_until: Some(resume.clone()),
                ..FakeSettings::default()
            },
        )?;
        pv_fake::install(&release.join("bin/postgres"), Persona::Postgres)?;
        write_postgres_support_files(&release)?;
        let mut database = Database::open(&paths)?;
        database.record_managed_resource_track_installed("postgres", "18", "18.0-pv1", &release)?;
        pv_fake::seed_resource_port(&mut database, "postgres", "18", "postgres")?;
        let project = link_named_project(
            &paths, tempdir.path(), "database",
            "root: .\npostgres:\n  version: '18'\n  allocations:\n    app-db:\n      env:\n        DATABASE_URL: '${url}'\n",
        )?;
        daemon::submit_job(&paths, "reconcile", &format!("project:{}", project.id)).await?;
        initdb.wait_for_hold(&resume).await?;

        shutdown_waits_for_release(gateway.shutdown_daemon(), || {
            let lock = JobsLock::acquire(&paths);
            write_fixture(&resume, "release\n")?;
            assert!(matches!(lock, Err(StateError::CoordinationLockHeld { .. })));
            Ok(())
        }).await?;
        let _lock = JobsLock::acquire(&paths)?;
        assert!(matches!(
            initdb.events()?.last().map(|event| &event.kind),
            Some(EventKind::Exit { code: 0 })
        ));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn daemon_shutdown_drains_active_startup_reconciliation() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    let (caddy, release_validation) = seed_barrier_foundation_caddy(&paths)?;
    with_gateway(&paths, async |gateway| {
        gateway.start(host).await?;
        caddy.wait_for_hold(&release_validation).await?;
        wait_for_scope(&paths, 1, "system", JobStatus::Running).await?;

        shutdown_waits_for_release(gateway.shutdown_daemon(), || {
            write_fixture(&release_validation, "release\n")
        })
        .await?;
        let job = wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;
        assert_eq!(job.error, None);
        assert!(fake_ran_after_hold(&caddy)?);
        assert!(paths.gateway_runtime_metadata().exists());

        Ok(())
    })
    .await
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
    crate::host::pid_of(crate::host::runtime_pid(metadata_path)?)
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
impl daemon::OpenSslCaHost for FakeOpenSslCaHost {
    fn trusted_certificates(&self) -> platform::Result<Vec<KeychainCertificate>> {
        Ok(vec![self.certificate.clone()])
    }

    fn directory(&self) -> &Utf8Path {
        &self.directory
    }

    fn subject_hash(&self, certificate: &Utf8Path) -> platform::Result<String> {
        self.hashes.fetch_add(1, Ordering::Relaxed);
        platform::openssl_ca_subject_hash(certificate)
    }

    fn repair(&self, fingerprint: &str) -> platform::Result<()> {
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
    let ca = pv_fake::seed_local_ca(&paths)?;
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
    let events = with_gateway(&paths, async |gateway| {
        gateway.start(host).await?;
        for tick in 0..5 {
            clock
                .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
                .await?;
            wait_for_health_scan(clock).await?;
            if tick == 2 {
                let hash = platform::openssl_ca_subject_hash(&paths.ca_certificate())?;
                write_fixture(
                    &openssl.directory.join(format!("{hash}.0")),
                    &ca.certificate_pem,
                )?;
            }
        }

        let events = daemon_log_events(&paths)?
            .into_iter()
            .filter(|event| {
                matches!(
                    event["event"].as_str(),
                    Some("openssl_ca_not_repaired" | "openssl_ca_repair_failure_cleared")
                )
            })
            .map(|event| (event["event"].clone(), event["error"].clone()))
            .collect::<Vec<_>>();
        Ok(events)
    })
    .await?;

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
    let (_tempdir, paths) = test_home()?;
    seed_foundation_caddy(&paths)?;
    let jobs_lock = JobsLock::acquire(&paths)?;
    with_gateway(&paths, async |gateway| {
        gateway.start(host.clone()).await?;
        let health_lines = health_request(&paths).await?;
        assert_eq!(health_lines[0]["status"], json!("ok"));

        // Startup can't finish while the test holds the jobs lock, so no scan may be scheduled yet.
        assert!(!clock.is_waiting(&daemon::RUNTIME_HEALTH_SCAN));
        assert!(Database::open(&paths)?.recent_jobs()?.is_empty());
        drop(jobs_lock);
        wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;
        wait_for_health_scan(clock).await?;
        let gateway =
            daemon::supervisor::adopt_recorded(&paths, &paths.gateway_runtime_metadata())?
                .context("Gateway was not running after startup")?;
        let gateway_pid = gateway.pid();
        gateway.stop(Duration::from_secs(1)).await?;

        let jobs = Database::open(&paths)?.recent_jobs()?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].scope, "system");
        advance_to_health_recovery(clock).await?;
        wait_for_scope(&paths, 1, "resource:caddy:2", JobStatus::Succeeded).await?;
        let recovered_gateway =
            daemon::supervisor::adopt_recorded(&paths, &paths.gateway_runtime_metadata())?
                .context("health recovery did not restart the Gateway")?;
        wait_for_gateway_health(&host).await?;

        assert_ne!(recovered_gateway.pid(), gateway_pid);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_crashed_worker_is_replaced_without_waiting_for_the_periodic_health_scan() -> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let (tempdir, paths) = test_home()?;
    let project =
        seed_foundation_php_project(&paths, &tempdir.path().join("project"), "php: \"8.4\"\n")?;
    with_gateway(&paths, async |gateway| {
        gateway.start(host).await?;
        wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;
        let crashed_pid = wait_for_seeded_worker(&paths, "8.4", project.worker_port).await?;
        wait_for_health_scan(clock).await?;
        let crashed_at = clock::now();
        kill_process_group(crate::host::pid_of(crashed_pid)?, Signal::KILL)?;

        // The crash alone makes the daemon scan. After that it waits only for its first retry.
        let first_retry = Duration::from_secs(1);
        wait_until(JOB_STATUS_WAIT_TIMEOUT, async || {
            Ok(clock.remaining(&daemon::RUNTIME_HEALTH_SCAN) == Some(first_retry))
        })
        .await
        .context("the daemon didn't notice the crash before its periodic health scan")?;
        clock
            .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
            .await?;
        let scope = format!("project:{}", project.id);
        wait_for_scope(&paths, 1, &scope, JobStatus::Succeeded).await?;
        let replacement_pid = wait_for_seeded_worker(&paths, "8.4", project.worker_port).await?;

        assert_ne!(replacement_pid, crashed_pid);
        assert_eq!(clock::elapsed(crashed_at), first_retry);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_shutdown_joins_health_triggered_worker_recovery() -> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let (tempdir, paths) = test_home()?;
    let project_path = tempdir.path().join("project");
    let project = seed_foundation_php_project(&paths, &project_path, "php: \"8.4\"\n")?;
    with_gateway(&paths, async |gateway| {
        gateway.start(host).await?;
        wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;
        wait_for_seeded_worker(&paths, "8.4", project.worker_port).await?;
        let release_validation = paths.run().join("release-worker-validation");
        let worker_fake = pv_fake::install_with_settings(
            project.worker.executable(),
            Persona::FrankenPhp,
            FakeSettings {
                validate_hold_until: Some(release_validation.clone()),
                validate_exit_code: Some(7),
                descendant: true,
                ..FakeSettings::default()
            },
        )?;
        let worker =
            daemon::supervisor::adopt_recorded(&paths, &paths.worker_runtime_metadata("8.4"))?
                .context("worker was not running before health recovery")?;
        worker.stop(Duration::from_secs(1)).await?;
        state::fs::remove_file_if_exists(&paths.worker_runtime_metadata("8.4"))?;

        advance_to_health_recovery(clock).await?;
        worker_fake.wait_for_hold(&release_validation).await?;
        let job = wait_for_scope(
            &paths,
            1,
            &format!("project:{}", project.id),
            JobStatus::Running,
        )
        .await?;

        shutdown_waits_for_release(gateway.shutdown_daemon(), || {
            write_fixture(&release_validation, "release\n")
        })
        .await?;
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
        Ok(())
    })
    .await
}

/// A download can take minutes or get no answer, so startup first serves what is installed.
#[tokio::test]
async fn startup_serves_installed_projects_before_it_downloads() -> Result<()> {
    let host = crate::host::test_host()?;
    let (tempdir, paths) = test_home()?;
    let root = state::fs::canonicalize(tempdir.path())?;
    seed_foundation_caddy(&paths)?;
    seed_php_pair(&paths, "8.3", &[])?;
    let config = |track: &str| format!("php: '{track}'\nenv:\n  PHP: '{track}'\n");
    let ready = link_named_project(&paths, &root, "ready", &config("8.3"))?;
    let changed = link_named_project(&paths, &root, "changed", &config("8.3"))?;

    // What a user would find: the Projects the Gateway routes, and how far each one was applied.
    let observe = |paths: &PvPaths| -> Result<Vec<String>> {
        let database = Database::open(paths)?;
        let gateway_runs = paths.gateway_runtime_metadata().exists();
        let describe = |project: ProjectRecord| {
            let route = paths
                .gateway_projects_config_dir()
                .join(format!("{}.Caddyfile", project.id));
            Ok(format!(
                "{}: served {}, held {}, setup {:?}, env {:?}, {:?}",
                project.path.file_name().unwrap(),
                gateway_runs && route.exists(),
                project.is_held(),
                state::fs::read_optional_to_string(&project.path.join("setup-ran"))?,
                state::fs::read_optional_to_string(&project.path.join(".env"))?
                    .as_deref()
                    .and_then(|env| env.lines().find(|line| line.starts_with("PHP="))),
                database
                    .project_env_observed_state(&project.id)?
                    .map(|observed| observed.status),
            ))
        };
        database.projects()?.into_iter().map(describe).collect()
    };

    let observed = with_gateway(&paths, async |gateway| {
        gateway.start(host.clone()).await?;
        let complete = wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;
        let applies = reconciliation_phase_events(&paths, &complete.id)?
            .into_iter()
            .filter(|event| event["phase"] == "project_apply")
            .count();
        assert_eq!(applies, 1, "nothing was missing, so one pass is enough");

        write_fixture(&changed.config_path, &config("8.4"))?;
        link_named_project(&paths, &root, "new", &config("8.4"))?;
        let worktree = root.join("worktree");
        pv_fake::register_worktree(&ready.path, "worktree", &worktree)?;
        let setup = "echo once >> setup-ran";
        write_fixture(
            &worktree.join("pv.yml"),
            &format!("{}hooks:\n  setup:\n    - {setup}\n", config("8.3")),
        )?;
        Database::open(&paths)?
            .approve_hook_commands(&state::hook_approval_folder(&worktree), &[setup.to_owned()])?;

        let mut observed = Vec::new();
        for count in 1..=2 {
            gateway.shutdown_daemon().await?;
            // As `pv daemon:restart` does.
            daemon::stop_recorded_gateway(&paths).await?;
            let (requested, mut requests) = unbounded_channel();
            let (observed_paths, client) = (paths.clone(), ScriptedClient::default());
            let client = ObservedClient {
                client,
                before: move |_: Request<'_>| {
                    let _closed = requested.send(observe(&observed_paths));
                },
            };
            gateway.daemon = Some(start_with_manifest(&paths, host.clone(), client).await?);
            let failed = wait_for_scope(&paths, count, "system", JobStatus::Failed).await?;
            wait_for_jobs(&paths, 1, |job| {
                job.kind == "hooks" && job.status == JobStatus::Succeeded
            })
            .await?;
            observed.push((
                requests.recv().await.context("nothing was downloaded")??,
                failed.error,
                observe(&paths)?,
            ));
            // The wildcard of `ready.test` would answer for this Project until it is installed.
            link_project(&paths, &root.join("api"), "api.ready.test", &config("8.4"))?;
        }
        Ok(observed)
    })
    .await?;
    let mut settings = insta::Settings::clone_current();
    settings.add_filter(paths.home().as_str(), "<home>");
    let _settings = settings.bind_to_scope();
    assert_debug_snapshot!(
        "startup_serves_installed_projects_before_it_downloads",
        observed
    );
    Ok(())
}

#[tokio::test]
async fn daemon_shutdown_keeps_jobs_lock_until_blocking_install_finishes() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    let (started, mut downloads) = unbounded_channel();
    let client = ObservedClient {
        client: ScriptedClient::serving(caddy_manifest(), []).with_download_status(404),
        before: move |request: Request<'_>| {
            if let Request::Download(_) = request {
                let (release, blocked) = mpsc::channel();
                started.send(release).unwrap();
                blocked
                    .recv_timeout(Duration::from_secs(10))
                    .expect("startup download was not released");
            }
        },
    };
    let daemon = start_with_manifest(&paths, host, client).await?;
    let release = real::timeout(Duration::from_secs(5), downloads.recv())
        .await?
        .expect("no startup download");
    shutdown_waits_for_release(daemon.shutdown(), || {
        let lock = JobsLock::acquire(&paths);
        release.send(())?;
        assert!(matches!(lock, Err(StateError::CoordinationLockHeld { .. })));
        Ok(())
    })
    .await?;
    let job = wait_for_scope(&paths, 1, "system", JobStatus::Failed).await?;
    let _jobs_lock = JobsLock::acquire(&paths)?;
    assert_debug_snapshot!((job.status, job.error), @r#"
    (
        Failed,
        Some(
            "Managed Resource default installs failed: caddy 2: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/caddy-2.11.4-pv1-any.tar.gz`",
        ),
    )
    "#);
    Ok(())
}

#[tokio::test]
async fn startup_adopts_a_live_gateway_and_replaces_a_killed_one() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    seed_foundation_caddy(&paths)?;
    with_gateway(&paths, async |gateway| {
        let initial = gateway.start_gateway(host.clone(), "job_000001").await?;
        gateway.shutdown_daemon().await?;
        let adopted = gateway.start_gateway(host.clone(), "job_000002").await?;
        ensure!(
            adopted == initial,
            "expected to adopt {initial:?}, got {adopted:?}"
        );
        let jobs = Database::open(&paths)?.recent_jobs()?;
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|job| {
            job.kind == "reconcile" && job.scope == "system" && job.status == JobStatus::Succeeded
        }));

        // The Gateway's monitor outlives the daemon and holds the exit for the next one.
        gateway.shutdown_daemon().await?;
        kill_process_group(adopted, Signal::KILL)?;
        let replacement = gateway.start_gateway(host, "job_000003").await?;
        assert_ne!(replacement, adopted);
        Ok(())
    })
    .await?;
    let exit = daemon_log_events(&paths)?
        .into_iter()
        .find(|event| event["event"] == "runtime_exited" && event["subject"] == "gateway")
        .context("missing gateway exit")?;
    assert_eq!(exit["exit"], "signal 9");
    Ok(())
}

/// The Gateway's monitor hands it the daemon's listeners at fds 3 and 4, and the Gateway serves
/// them through reloads by later daemons, which adopt it without listeners of their own. No other
/// runtime, and no `validate` run, inherits them.
#[tokio::test]
async fn only_the_gateway_inherits_the_listeners_and_serves_them_through_reloads() -> Result<()> {
    let host = crate::host::test_host()?;
    let (http_port, https_port) = host.gateway_listeners.ports();
    let (tempdir, paths) = test_home()?;
    let ServedProject { caddy, worker, .. } =
        seed_foundation_php_project(&paths, &tempdir.path().join("project"), "php: \"8.4\"\n")?;
    let second_project = tempdir.path().join("second");
    write_fixture(&second_project.join("pv.yml"), "php: \"8.4\"\n")?;
    with_gateway(&paths, async |gateway| {
        let started_pid = gateway.start_gateway(host.clone(), "job_000001").await?;

        // Linking and unlinking a Project each make the next daemon reload the Gateway.
        gateway.shutdown_daemon().await?;
        let second = Database::open(&paths)?
            .link_project(project_input(&second_project, "second.test", None))?
            .project;
        let linked_pid = gateway.start_gateway(host.clone(), "job_000002").await?;
        ensure!(linked_pid == started_pid, "linking restarted the Gateway");
        gateway.shutdown_daemon().await?;
        Database::open(&paths)?.unlink_project(&second.id)?;
        gateway.start_gateway(host, "job_000003").await?;
        daemon::gateway::gateway_readiness_check(http_port, https_port, &paths.ca_certificate())
            .wait(&RUNTIME_READINESS)
            .await?;
        let reloaded_pid = recorded_runtime_pid(&paths.gateway_runtime_metadata())?;

        assert_eq!(reloaded_pid, started_pid);
        Ok(())
    })
    .await?;
    let caddy = inherited_sockets(&caddy)?;
    let worker = inherited_sockets(&worker)?;
    let baseline = caddy.baseline()?;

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
    let (_tempdir, paths) = test_home()?;
    let caddy = seed_foundation_caddy(&paths)?;
    let [old_port] = pv_fake::ports()?;
    write_fixture(
        &paths.gateway_root_config(),
        &format!(
            "{{\n    admin \"unix/{}|0600\"\n}}\n\nhttp://pv-gateway.localhost:{old_port} {{\n    bind \
             127.0.0.1\n}}\n",
            paths.gateway_admin_socket()
        ),
    )?;
    let mut old_spec = daemon::gateway::gateway_process_spec(&paths, caddy.executable())?;
    old_spec.private_environment.remove("PV_GATEWAY_LISTENERS");
    with_gateway(&paths, async |gateway| {
        daemon::supervisor::start(&paths, &old_spec).await?;
        gateway.start(host).await?;
        wait_for_succeeded_job_id(&paths, "job_000001").await?;
        Ok(())
    })
    .await?;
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
    let (tempdir, paths) = test_home()?;
    let project =
        seed_foundation_php_project(&paths, &tempdir.path().join("project"), "php: \"8.4\"\n")?;
    let states = with_gateway(&paths, async |gateway| {
        gateway.start(host).await?;
        wait_for_scope(&paths, 1, "system", JobStatus::Failed).await?;
        wait_for_seeded_worker(&paths, "8.4", project.worker_port).await?;
        Ok(Database::open(&paths)?.runtime_observed_states()?)
    })
    .await?;
    let gateway = RuntimeSubject::Gateway
        .observation_in(&states)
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
    assert_eq!(
        RuntimeSubject::php_worker("8.4").status_in(&states),
        Some(RuntimeObservedStatus::Running)
    );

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
async fn repeated_system_requests_during_startup_create_one_trailing_job() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    let (caddy, release_validation) = seed_barrier_foundation_caddy(&paths)?;
    with_gateway(&paths, async |gateway| {
        gateway.start(host).await?;
        caddy.wait_for_hold(&release_validation).await?;

        let request = serde_json::to_string(&job_request("reconcile", "system"))?;
        let mut responses = Vec::new();
        real::timeout(REQUEST_LINES_TIMEOUT, async {
            let mut readers = Vec::new();
            for reader_index in 0..3 {
                let mut lines = open_request(&paths, request.as_bytes())
                    .await
                    .with_context(|| format!("sending request for reader {reader_index}"))?;
                let line = lines
                    .next_line()
                    .await?
                    .context("missing initial response")?;
                responses.push(serde_json::from_str::<Value>(&line)?);
                readers.push(lines);
            }

            assert!(responses.iter().all(|response| {
                response["job_id"] == "job_000002"
                    && matches!(response["status"].as_str(), Some("accepted" | "coalesced"))
            }));
            write_fixture(&release_validation, "release\n")?;
            for mut lines in readers {
                while lines.next_line().await?.is_some() {}
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .with_context(|| {
            format!("timed out waiting for {request}; initial responses: {responses:?}")
        })??;
        wait_for_scope(&paths, 2, "system", JobStatus::Succeeded).await?;

        let jobs = Database::open(&paths)?.recent_jobs()?;
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|job| job.status == JobStatus::Succeeded));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn daemon_start_writes_migration_failed_startup_marker() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    Database::open(&paths)?;
    let connection = Connection::open(paths.db())?;
    connection.execute(
        "UPDATE pv_migrations SET name = ?1 WHERE version = ?2",
        params!["wrong_name", 1_i64],
    )?;

    crate::file_events::wait_for_file_events_before_now().await?;
    let result =
        RunningDaemon::start_with_catalog(paths.clone(), host, RuntimeCatalog::without_adapters()?)
            .await;

    assert!(result.is_err());
    let marker = state::fs::read_to_string(&paths.daemon_startup_error())?;
    assert_debug_snapshot!(serde_json::from_str::<Value>(&marker)?);

    Ok(())
}

#[tokio::test]
async fn startup_only_fails_abandoned_jobs_after_claiming_the_socket() -> Result<()> {
    let (_tempdir, paths, mut database) = test_database()?;
    let reconcile = database.start_job("reconcile", "system")?;
    let update = database.start_job("update", "system")?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let attempted = RunningDaemon::start_with_catalog(
        paths.clone(),
        crate::host::test_host()?,
        RuntimeCatalog::without_adapters()?,
    )
    .await;
    assert!(
        matches!(attempted, Err(DaemonError::SocketInUse { path }) if path == paths.daemon_socket())
    );
    assert_eq!(database.recent_jobs()?, [update, reconcile]);
    assert!(state::fs::path_entry_exists(&paths.daemon_startup_error())?);

    // The second attempt inherits a stale socket, a failure marker and both interrupted jobs.
    drop(listener);
    let _jobs_lock = JobsLock::acquire(&paths)?;
    let daemon = start_without_adapters(&paths, crate::host::test_host()?).await?;
    daemon::health(&paths).await?;
    assert!(!state::fs::path_entry_exists(
        &paths.daemon_startup_error()
    )?);
    daemon.shutdown().await?;
    let _settings = timestamp_settings().bind_to_scope();
    assert_debug_snapshot!(
        "daemon_start_marks_abandoned_running_jobs_failed",
        database.recent_jobs()?
    );
    Ok(())
}

#[tokio::test]
async fn jobs_lock_blocks_updates_but_allows_manifest_checks() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    let jobs_lock = JobsLock::acquire(&paths)?;
    let manifest_client = ScriptedClient::serving(manifest_with_resources(&[]), []);
    let daemon = start_with_manifest(&paths, host, manifest_client.clone()).await?;

    let lines = request_lines(&paths, job_request("update", "system")).await?;
    {
        let _settings = timestamp_settings().bind_to_scope();
        assert_debug_snapshot!(
            "jobs_lock_rejects_update_jobs_before_manifest_refresh",
            (
                normalize_lock_path(lines, paths.jobs_lock().as_str(), "<jobs-lock>"),
                Database::open(&paths)?.recent_jobs()?,
                manifest_client.text_request_count(),
            )
        );
    }

    let lines = request_lines(
        &paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "managed_resource_update_check",
        }),
    )
    .await?;
    let raw_manifest_requests = manifest_client.text_request_count();
    let update_check = daemon::managed_resource_update_check(&paths).await?;

    daemon.shutdown().await?;
    drop(jobs_lock);

    let _settings = timestamp_settings().bind_to_scope();
    assert_debug_snapshot!(
        "managed_resource_update_check_returns_success_response",
        (lines, raw_manifest_requests)
    );
    assert!(update_check.managed_resources.is_empty());
    assert_eq!(manifest_client.text_request_count(), 2);

    Ok(())
}

#[tokio::test]
async fn update_job_refreshes_the_manifest_and_persists_a_current_install() -> Result<()> {
    let host = crate::host::test_host()?;
    let (_tempdir, paths) = test_home()?;
    let caddy_path = paths.resources().join("caddy/2/releases/2.11.4-pv1");
    let caddy_executable = caddy_path.join("bin/caddy");
    pv_fake::install(&caddy_executable, Persona::Caddy)?;
    state::fs::symlink_file(
        camino::Utf8Path::new("releases/2.11.4-pv1"),
        &paths.resources().join("caddy/2/current"),
    )?;
    pv_fake::seed_local_ca(&paths)?;
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed("caddy", "2", "2.11.4-pv1", &caddy_path)?;
    drop(database);

    let manifest_client = ScriptedClient::default().with_text(&caddy_manifest());
    let daemon = start_with_manifest(&paths, host, manifest_client.clone()).await?;
    let completed = daemon::run_job(&paths, "update", "system", &mut ()).await?;
    if let Some(gateway) =
        daemon::supervisor::adopt_recorded(&paths, &paths.gateway_runtime_metadata())?
    {
        gateway.stop(Duration::from_secs(1)).await?;
    }
    daemon.shutdown().await?;

    let database = Database::open(&paths)?;
    let job = wait_for_succeeded_job_id(&paths, &completed.id).await?;
    let caddy_record = database.managed_resource_track("caddy", "2")?;

    let _settings = timestamp_settings().bind_to_scope();
    assert_debug_snapshot!((
        completed.summary,
        job.kind,
        job.scope,
        job.status,
        job.summary,
        manifest_client.text_request_count(),
        caddy_record.desired_state,
        caddy_record.installed_version,
        caddy_record.current_artifact_path == Some(caddy_path),
        database.recent_jobs()?.len(),
    ));
    Ok(())
}

fn normalize_lock_path(mut lines: Vec<Value>, lock_path: &str, placeholder: &str) -> Vec<Value> {
    for line in &mut lines {
        if let Some(message) = line.get_mut("message")
            && let Some(text) = message.as_str()
        {
            *message = json!(text.replace(lock_path, placeholder));
        }
    }

    lines
}

struct ServedProject {
    id: String,
    worker_port: u16,
    caddy: InstalledFake,
    worker: InstalledFake,
}

fn seed_foundation_php_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
    config: &str,
) -> Result<ServedProject> {
    let caddy = seed_foundation_caddy(paths)?;
    let worker = seed_php_pair(paths, "8.4", &[])?;
    let cache = resources::ArtifactManifestCache::new(paths.downloads());
    write_fixture(cache.path(), &caddy_manifest())?;
    let mut database = Database::open(paths)?;
    let worker_port = seed_worker_port(&mut database, "8.4")?;
    write_fixture(&project_path.join("pv.yml"), config)?;
    let project = database
        .link_project(project_input(project_path, "project.test", None))?
        .project;
    Ok(ServedProject {
        id: project.id,
        worker_port,
        caddy,
        worker,
    })
}

/// Seeds the Gateway with its `validate` paused. Returns the fake and the file that releases it.
fn seed_barrier_foundation_caddy(paths: &PvPaths) -> Result<(InstalledFake, Utf8PathBuf)> {
    let release_validation = paths.run().join("release-startup-validation");
    let caddy = seed_foundation_caddy_with(
        paths,
        FakeSettings {
            validate_hold_until: Some(release_validation.clone()),
            ..FakeSettings::default()
        },
    )?;

    Ok((caddy, release_validation))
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

async fn wait_for_gateway_health(host: &HostIntegration) -> Result<()> {
    let (http_port, _https_port) = host.gateway_listeners.ports();
    daemon::ReadinessCheck::Http {
        host: "127.0.0.1".to_owned(),
        port: http_port,
        path: "/__pv/health".to_owned(),
    }
    .wait(&RUNTIME_READINESS)
    .await?;
    Ok(())
}

/// Waits until the seeded worker is adoptable and serving `port`, and returns its PID, which must
/// not change while it becomes ready.
async fn wait_for_seeded_worker(paths: &PvPaths, php_track: &str, port: u16) -> Result<u32> {
    let recorded_pid =
        daemon::supervisor::adopt_recorded(paths, &paths.worker_runtime_metadata(php_track))?
            .context("seeded FrankenPHP runtime was not adoptable")?
            .pid();
    daemon::ReadinessCheck::Tcp {
        host: Ipv4Addr::LOCALHOST.to_string(),
        port,
    }
    .wait(&RUNTIME_READINESS)
    .await?;
    let published_pid =
        daemon::supervisor::adopt_recorded(paths, &paths.worker_runtime_metadata(php_track))?
            .context("seeded FrankenPHP runtime was not adoptable after readiness")?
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
struct SeededGateway<'a> {
    paths: &'a PvPaths,
    daemon: Option<RunningDaemon>,
}

async fn with_gateway<T>(
    paths: &PvPaths,
    test: impl AsyncFnOnce(&mut SeededGateway<'_>) -> Result<T>,
) -> Result<T> {
    pv_fake::install_monitor(paths)?;
    let mut gateway = SeededGateway {
        paths,
        daemon: None,
    };
    // Runtimes outlive their daemon. Stop them even if an assertion unwinds the test.
    let result = AssertUnwindSafe(test(&mut gateway)).catch_unwind().await;
    let shutdown = gateway.shutdown_daemon().await;
    let stop = daemon::stop_recorded_runtimes(paths).await;
    let stop = if let Err(DaemonError::State(StateError::CoordinationLockHeld { path })) = &stop {
        let diagnostics = cleanup_lock_diagnostics(paths, path).await;
        stop.context(diagnostics)
    } else {
        stop.context("runtime cleanup failed")
    };
    let cleanup = propagate_after_cleanup(shutdown, stop);
    finish_checks(result, cleanup)
}

impl SeededGateway<'_> {
    async fn start(&mut self, host: HostIntegration) -> Result<()> {
        assert!(self.daemon.is_none());
        self.daemon = Some(start_without_adapters(self.paths, host).await?);
        Ok(())
    }

    async fn start_gateway(&mut self, host: HostIntegration, id: &str) -> Result<Pid> {
        self.start(host).await?;
        wait_for_succeeded_job_id(self.paths, id).await?;
        recorded_runtime_pid(&self.paths.gateway_runtime_metadata())
    }

    async fn shutdown_daemon(&mut self) -> Result<()> {
        if let Some(daemon) = self.daemon.take() {
            daemon.shutdown().await.context("daemon shutdown failed")?;
        }
        Ok(())
    }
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
    clippy::disallowed_methods,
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

#[tokio::test]
async fn targeted_gateway_phases_are_disjoint() -> Result<()> {
    let host = crate::host::test_host()?;
    let (tempdir, paths) = test_home()?;
    let target_path = tempdir.path().join("target-project");
    let config = "php: \"8.4\"\n";
    let target = seed_foundation_php_project(&paths, &target_path, config)?;
    link_named_project(&paths, tempdir.path(), "retained", config)?;

    let job = with_gateway(&paths, async |gateway| {
        gateway.start(host).await?;
        real::timeout(TARGETED_SCENARIO_TIMEOUT, async {
            daemon::run_job(&paths, "reconcile", "system", &mut ()).await?;
            // The startup job is the other one. Still running, it could apply the edit below first.
            wait_for_scope(&paths, 2, "system", JobStatus::Succeeded).await?;
            write_fixture(&target_path.join("pv.yml"), "serve: false\n")?;
            let scope = format!("project:{}", target.id);
            let job = daemon::run_job(&paths, "reconcile", &scope, &mut ()).await?;
            wait_for_succeeded_job_id(&paths, &job.id).await
        })
        .await
        .context("targeted gateway scenario timed out")?
    })
    .await?;
    let phases = reconciliation_phase_events(&paths, &job.id)?;
    assert_phase_time_within_execution(&phases)?;
    let mut targeted = phases.iter().filter(|event| {
        event["subject"] == "target_project" || event["subject"] == "stale_workers"
    });
    for (phase, subject, workers, projects) in [
        ("workers", "target_project", Some(0), 0),
        ("gateway", "target_project", None, 1),
        // The retained Project still needs the worker, whose config doesn't change.
        ("workers", "stale_workers", Some(0), 1),
    ] {
        let event = targeted
            .next()
            .with_context(|| format!("missing {phase}/{subject}"))?;
        assert_eq!(event["phase"], phase);
        assert_eq!(event["subject"], subject);
        assert_eq!(event["outcome"], "succeeded");
        assert_eq!(event["worker_count"].as_u64(), workers);
        assert_eq!(event["project_count"], projects);
    }
    assert!(targeted.next().is_none());
    Ok(())
}

#[tokio::test]
async fn daemon_health_automatically_recovers_killed_worker_with_invalid_project_config()
-> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let (tempdir, paths) = test_home()?;
    let project_path = tempdir.path().join("project");
    let config_path = project_path.join("pv.yml");
    let project = seed_foundation_php_project(&paths, &project_path, "php: \"8.4\"\n")?;
    with_gateway(&paths, async |gateway| {
        gateway.start(host.clone()).await?;
        wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;
        gateway.shutdown_daemon().await?;
        let initial_worker =
            daemon::supervisor::adopt_recorded(&paths, &paths.worker_runtime_metadata("8.4"))?
                .context("worker was not running before health recovery")?;
        let initial_worker_pid = initial_worker.pid();
        write_fixture(&config_path, "php: [\n")?;

        gateway.start(host.clone()).await?;
        wait_for_scope(&paths, 1, "system", JobStatus::Failed).await?;
        initial_worker.stop(Duration::from_secs(1)).await?;

        advance_to_health_recovery(clock).await?;
        let job = wait_for_scope(
            &paths,
            1,
            &format!("project:{}", project.id),
            JobStatus::Failed,
        )
        .await
        .context("waiting for the failed health recovery job after advancing time")?;

        let recovered_worker_pid =
            wait_for_seeded_worker(&paths, "8.4", project.worker_port).await?;

        let database = Database::open(&paths)?;
        wait_for_gateway_health(&host).await?;
        let runtime_states = database.runtime_observed_states()?;

        assert_ne!(recovered_worker_pid, initial_worker_pid);
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(state::fs::read_to_string(&config_path)?, "php: [\n");
        assert_eq!(
            RuntimeSubject::php_worker("8.4").status_in(&runtime_states),
            Some(RuntimeObservedStatus::Running)
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn client_rejects_a_protocol_mismatch_and_times_out_on_silence() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    let clock = clock::install_fake_for_test();
    let mut mismatch = DaemonResponse::accepted("job accepted", "job_1");
    mismatch.protocol_version += 1;

    for reply in [Some(mismatch), None] {
        let server = async {
            let (stream, _) = listener.accept().await?;
            let mut stream = protocol::transport(stream);
            let request = stream
                .next()
                .await
                .context("client did not send a request")??;
            assert_eq!(
                serde_json::from_str::<Value>(&request)?,
                job_request("reconcile", "system")
            );
            if let Some(response) = &reply {
                protocol::write_line(&mut stream, response).await?;
            } else {
                clock
                    .advance_when_waiting(&daemon::DAEMON_RESPONSE_TIMEOUT)
                    .await?;
            }
            // Keep the socket open until the client has observed the timeout.
            anyhow::Ok(stream)
        };
        let (server, result) = real::timeout(Duration::from_secs(5), async {
            tokio::join!(server, daemon::submit_job(&paths, "reconcile", "system"))
        })
        .await?;
        server?;
        match reply {
            Some(_) => assert!(matches!(result, Err(DaemonError::ProtocolMismatch {
                expected: daemon::PROTOCOL_VERSION, actual,
            }) if actual == daemon::PROTOCOL_VERSION + 1)),
            None => assert!(matches!(
                result,
                Err(DaemonError::ProtocolTimedOut { phase: "response" })
            )),
        }
    }
    Ok(())
}

#[tokio::test]
async fn health_survives_a_stale_socket_and_an_idle_client() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    drop(UnixListener::bind(paths.daemon_socket())?);
    let daemon = start_daemon(&paths).await?;
    let lines = health_request(&paths).await;

    let mut idle_stream = UnixStream::connect(paths.daemon_socket()).await?;
    idle_stream.write_all(b"{").await?;
    let health = real::timeout(Duration::from_secs(2), health_request(&paths)).await;
    daemon.shutdown().await?;
    let lines = lines?;
    assert_debug_snapshot!(lines);
    assert_eq!(health??, lines);
    Ok(())
}

#[tokio::test]
async fn daemon_process_identity_is_scoped_to_the_current_boot() -> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let (_tempdir, paths) = initialized_home()?;
    pv_fake::seed_dns_port(&paths)?;
    let pid = std::process::id();
    let start_identity = platform::inspect_process_start_identity(pid)?
        .context("test process has no start identity")?;
    let current_boot = platform::current_boot_session_id()?;
    let previous_boot =
        platform::BootSessionId::try_from("00000000-0000-0000-0000-000000000001".to_owned())?;
    assert_ne!(current_boot, previous_boot);

    let record = |boot_session_id| {
        json!({
            "pid": pid,
            "start_identity": start_identity,
            "boot_session_id": boot_session_id,
        })
    };
    // PV 0.3.1 recorded no boot session on macOS, where PV can't inspect root's process 1.
    let without_boot_session =
        json!({"pid": 1, "start_identity": {"seconds": 1, "microseconds": 0}});
    for (value, previous_boot) in [
        (record(current_boot), false),
        (record(previous_boot), true),
        (without_boot_session, true),
    ] {
        let record = serde_json::to_string(&value)?;
        write_fixture(&paths.daemon_process_record(), &record)?;
        let process: daemon::DaemonProcess = serde_json::from_value(value)?;

        let capture_paths = paths.clone();
        let captured =
            spawn_blocking(move || daemon::daemon_process_for_stop(&capture_paths)).await?;
        let wait = spawn_blocking(move || process.wait_for_exit());
        if !previous_boot {
            clock
                .advance_when_waiting(&daemon::DAEMON_EXIT_GRACE)
                .await?;
        }
        let waited = wait.await?;
        crate::file_events::wait_for_file_events_before_now().await?;
        let started = RunningDaemon::start_with_catalog(
            paths.clone(),
            host.clone(),
            RuntimeCatalog::without_adapters()?,
        )
        .await;

        if previous_boot {
            started?.shutdown().await?;
            assert!(captured?.is_none());
            waited?;
        } else {
            assert_matches!(
                captured,
                Err(DaemonError::RuntimeProcessIdentityChanged { pid: recorded }) if recorded == pid
            );
            assert_matches!(
                waited,
                Err(DaemonError::RuntimeCleanupUnproven { pid: recorded, .. }) if recorded == pid
            );
            assert_matches!(
                started,
                Err(DaemonError::RuntimeCleanupUnproven { pid: recorded, .. }) if recorded == pid
            );
        }
        assert_eq!(
            state::fs::read_to_string(&paths.daemon_process_record())?,
            record
        );
    }
    Ok(())
}

#[tokio::test]
async fn project_config_watcher_follows_projects_linked_before_and_after_startup() -> Result<()> {
    let (tempdir, paths, mut database) = test_database()?;
    // Publish both fixtures before the daemon's FSEvents barrier. Only the second
    // link happens after startup, so its initial write cannot look like an edit.
    let [first, next] = ["first", "next"]
        .map(|name| project_input(&tempdir.path().join(name), &format!("{name}.test"), None));
    for project in [&first, &next] {
        write_fixture(&project.config_path, "php: '8.3'\n")?;
    }
    let check = async |project: ProjectRecord| -> Result<()> {
        write_fixture(
            &project.config_path,
            "env:\n  APP_URL: \"${url}\"\n  APP_NAME: watched\n",
        )?;
        let scope = format!("project:{}", project.id);
        let job = wait_for_jobs(&paths, 1, |job| {
            job.scope == scope
                && job.status == JobStatus::Succeeded
                && job.summary.as_deref() == Some("Project env rendered")
        })
        .await?;
        assert_eq!(job.kind, "reconcile");
        let name = project.path.file_name().unwrap();
        assert_eq!(
            state::fs::read_to_string(&project.path.join(".env"))?,
            format!(
                "# >>> PV MANAGED\nAPP_NAME=watched\nAPP_URL=https://{name}.test\n# <<< PV MANAGED\n"
            )
        );
        Ok(())
    };

    let first = database.link_project(first)?.project;
    with_daemon(&paths, async {
        check(first).await?;

        // `pv link` commits the Project, then asks the daemon to reconcile it.
        let next = database.link_project(next)?.project;
        let job = daemon::submit_job(&paths, "reconcile", &format!("project:{}", next.id)).await?;
        wait_for_succeeded_job_id(&paths, &job).await?;
        check(next).await
    })
    .await
}

#[tokio::test]
async fn worktree_discovery_follows_git_worktree_events() -> Result<()> {
    let tempdir = tempdir()?;
    let root = state::fs::canonicalize(tempdir.path())?;
    let paths = PvPaths::for_home(root.join("home"));
    let main_checkout = root.join("acme");
    state::fs::ensure_user_dir(&main_checkout.join(".git"))?;
    let source = link_project(&paths, &main_checkout, "acme.test", "serve: false\n")?;
    // Only a file event should be able to trigger discovery in this test.
    clock::install_fake_for_test();
    with_daemon(&paths, async {
        // Startup reconciliation can't install the Gateway without an artifact manifest, so it fails
        // after discovery ran.
        wait_for_scope(&paths, 1, "system", JobStatus::Failed).await?;

        // `git worktree add` checks the worktree out and registers it under `.git/worktrees/`.
        let worktree = root.join("worktrees/feature");
        let entry = main_checkout.join(".git/worktrees/feature");
        write_fixture(&worktree.join("pv.yml"), "serve: false\n")?;
        write_fixture(&worktree.join(".git"), &format!("gitdir: {entry}\n"))?;
        write_fixture(&entry.join("gitdir"), &format!("{worktree}/.git\n"))?;

        let discovered = poll_until(
            JOB_STATUS_WAIT_TIMEOUT,
            JOB_STATUS_POLL_INTERVAL,
            async || {
                let projects = Database::open(&paths)?.discovered_projects(&source.id)?;
                Ok((!projects.is_empty()).then_some(projects))
            },
        )
        .await
        .context("the worktree was not discovered")?;
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].path, worktree);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn dns_resolver_answers_udp_and_tcp_queries_and_survives_malformed_udp() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let daemon = start_daemon(&paths).await?;
    let port = dns_port(&paths)?;
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    socket
        .send_to(b"not-a-dns-query", dns_address(port))
        .await?;

    let address = dns_response(port, "acme.test.", RecordType::A).await?;
    assert!(address.authorities.is_empty());
    assert_eq!(address.answers.len(), 1);
    let answer = &address.answers[0];
    assert_eq!(answer.name, Name::from_str("acme.test.")?);
    assert_eq!(answer.dns_class, DNSClass::IN);
    assert_eq!(answer.ttl, EXPECTED_DNS_TTL_SECONDS);
    assert_eq!(answer.data, RData::A(A::new(127, 0, 0, 1)));

    let apex = dns_response(port, "test.", RecordType::SOA).await?;
    assert!(apex.authorities.is_empty());
    assert_debug_snapshot!("dns_zone_soa", apex.answers);
    let uppercase = dns_response(port, "TEST.", RecordType::SOA).await?;
    assert!(uppercase.authorities.is_empty());
    assert_eq!(uppercase.answers, apex.answers);
    assert_eq!(uppercase.answers[0].ttl, EXPECTED_DNS_TTL_SECONDS);
    for kind in [
        RecordType::AAAA,
        RecordType::MX,
        RecordType::TXT,
        RecordType::SOA,
    ] {
        let response = dns_response(port, "acme.test.", kind).await?;
        assert!(response.answers.is_empty());
        assert_eq!(response.authorities, apex.answers, "{kind}");
        // Hickory record equality excludes the TTL.
        assert_eq!(response.authorities[0].ttl, EXPECTED_DNS_TTL_SECONDS);
    }

    let outside = dns_response(port, "example.com.", RecordType::A).await?;
    assert!(outside.answers.is_empty());
    assert!(outside.authorities.is_empty());
    let empty = Message::new(42, MessageType::Query, OpCode::Query).to_bytes()?;
    for response in [
        udp_dns_query(port, &empty).await?,
        tcp_dns_query(port, &empty).await?,
    ] {
        assert!(response.queries.is_empty());
        assert!(response.answers.is_empty());
        assert!(response.authorities.is_empty());
    }

    daemon.shutdown().await?;

    Ok(())
}

#[tokio::test]
async fn dns_resolver_falls_back_when_preferred_port_is_unavailable() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let preferred_dns_port_blockers = bind_preferred_dns_port_pair().await?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?;
    let port = dns_port(&paths)?;

    if preferred_dns_port_blockers.is_none() && port == DNS_PREFERRED_PORT {
        daemon.shutdown().await?;
        return Ok(());
    }

    assert_ne!(port, DNS_PREFERRED_PORT);
    assert!(RUNTIME_PORTS.contains(&port));

    daemon.shutdown().await?;

    Ok(())
}

#[tokio::test]
async fn dns_resolver_start_does_not_reassign_persisted_port_on_bind_conflict() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let (bound_dns_port, _tcp_listener, _udp_socket) = bind_loopback_tcp_udp_pair()?;
    let mut database = Database::open(&paths)?;
    database.assign_port(PortRequest::dns(bound_dns_port), |candidate| {
        candidate == bound_dns_port
    })?;
    drop(database);

    crate::file_events::wait_for_file_events_before_now().await?;
    let error = match RunningDaemon::start(paths.clone(), crate::host::test_host()?).await {
        Err(error) => error,
        Ok(daemon) => {
            daemon.shutdown().await?;
            bail!("daemon started after persisted DNS port bind conflict");
        }
    };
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

async fn start_with_manifest(
    paths: &PvPaths,
    host: HostIntegration,
    client: impl ResourceHttpClient + Send + Sync + 'static,
) -> Result<RunningDaemon> {
    pv_fake::seed_dns_port(paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let catalog = RuntimeCatalog::new(MANIFEST_URL, client)?;
    Ok(RunningDaemon::start_with_catalog(paths.clone(), host, catalog).await?)
}

async fn health_request(paths: &PvPaths) -> Result<Vec<Value>> {
    request_lines(
        paths,
        json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "health",
        }),
    )
    .await
}

async fn wait_for_succeeded_job_id(paths: &PvPaths, id: &str) -> Result<JobRecord> {
    wait_for_job_id_status(paths, id, JobStatus::Succeeded).await
}

async fn wait_for_job_id_status(paths: &PvPaths, id: &str, status: JobStatus) -> Result<JobRecord> {
    let job = wait_for_finished_job(paths, id).await?;
    ensure!(job.status == status, "expected {status:?}, got {job:?}");
    Ok(job)
}

async fn dns_response(port: u16, name: &str, record_type: RecordType) -> Result<Message> {
    let mut request = Message::new(42, MessageType::Query, OpCode::Query);
    request.metadata.recursion_desired = true;
    request.add_query(Query::query(Name::from_str(name)?, record_type));
    let bytes = request.to_bytes()?;
    let response = udp_dns_query(port, &bytes).await?;
    let tcp = tcp_dns_query(port, &bytes).await?;
    assert_eq!(
        response.to_bytes()?,
        tcp.to_bytes()?,
        "{name} {record_type}"
    );
    assert_eq!(response.metadata.id, request.metadata.id);
    assert_eq!(response.metadata.message_type, MessageType::Response);
    assert_eq!(response.metadata.op_code, OpCode::Query);
    assert!(response.metadata.recursion_desired);
    assert!(response.metadata.authoritative);
    assert!(!response.metadata.recursion_available);
    assert_eq!(response.metadata.response_code, ResponseCode::NoError);
    assert_eq!(response.queries, request.queries);
    Ok(response)
}

fn dns_port(paths: &PvPaths) -> Result<u16> {
    Database::open(paths)?
        .dns_port()?
        .context("DNS port was not assigned")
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

    let (tcp, udp) = bind_loopback_tcp_udp_at(port)?;
    Ok((port, tcp, udp))
}
