use crate::host::{poll_until, wait_until};
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::time::Duration;

use anyhow::{Context, Result};
use camino::Utf8Path;
use daemon::{HostIntegration, RunningDaemon, RuntimeCatalog};
use futures_util::FutureExt;
use platform::clock::{self, real};
use pv_fake::{FakeSettings, InstalledFake, Persona, propagate_after_cleanup, write_fixture};
use resources::testing::{ScriptedClient, write_php_extensions};
use serde_json::{Value, json};
use state::{Database, JobRecord, JobStatus, PortRequest, PvPaths};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;

pub(super) const JOB_STATUS_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const JOB_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(50);
pub(super) const REQUEST_LINES_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn seed_worker_port(database: &mut Database, key: &str) -> Result<u16> {
    let port = pv_fake::port()?;
    Ok(database
        .assign_port(PortRequest::php_worker(key, port), |_| true)?
        .port)
}

pub(super) fn seed_php_pair(
    paths: &PvPaths,
    track: &str,
    extensions: &[&str],
) -> Result<InstalledFake> {
    seed_php_cli(paths, track, extensions)?;
    let release = paths.home().join(format!("{track}-frankenphp-release"));
    seed_frankenphp(paths, track, &release, extensions)
}

pub(super) fn seed_php_cli(paths: &PvPaths, track: &str, extensions: &[&str]) -> Result<()> {
    let release = paths.home().join(format!("{track}-php-release"));
    write_fixture(&release.join("bin/php"), "#!/bin/sh\n")?;
    record_extension_artifact(paths, "php", track, &release, extensions)
}

pub(super) fn seed_frankenphp(
    paths: &PvPaths,
    track: &str,
    release: &Utf8Path,
    extensions: &[&str],
) -> Result<InstalledFake> {
    let fake = pv_fake::install(&release.join("bin/frankenphp"), Persona::FrankenPhp)?;
    record_extension_artifact(paths, "frankenphp", track, release, extensions)?;
    Ok(fake)
}

fn record_extension_artifact(
    paths: &PvPaths,
    resource: &str,
    track: &str,
    release: &Utf8Path,
    extensions: &[&str],
) -> Result<()> {
    write_php_extensions(release, &format!("lib/{resource}/extensions"), extensions)?;
    Database::open(paths)?.record_managed_resource_track_installed(
        resource,
        track,
        "8.4.8-pv1",
        release,
    )?;
    Ok(())
}

pub(super) fn seed_foundation_caddy(paths: &PvPaths) -> Result<InstalledFake> {
    seed_foundation_caddy_with(paths, FakeSettings::default())
}

pub(super) fn seed_foundation_caddy_with(
    paths: &PvPaths,
    settings: FakeSettings,
) -> Result<InstalledFake> {
    let release_path = paths.home().join("fake-caddy-release");
    let caddy =
        pv_fake::install_with_settings(&release_path.join("bin/caddy"), Persona::Caddy, settings)?;
    pv_fake::seed_local_ca(paths)?;

    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &release_path,
    )?;

    Ok(caddy)
}

pub(super) async fn start_daemon(paths: &PvPaths) -> Result<RunningDaemon> {
    pv_fake::seed_dns_port(paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    Ok(RunningDaemon::start(paths.clone(), crate::host::test_host()?).await?)
}

pub(super) async fn start_without_adapters(
    paths: &PvPaths,
    host: HostIntegration,
) -> Result<RunningDaemon> {
    pv_fake::seed_dns_port(paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    Ok(RunningDaemon::start_with_catalog(
        paths.clone(),
        host,
        RuntimeCatalog::new(ScriptedClient::default())?,
    )
    .await?)
}

pub(super) async fn with_daemon<T>(
    paths: &PvPaths,
    checks: impl Future<Output = Result<T>>,
) -> Result<T> {
    let daemon = start_without_adapters(paths, crate::host::test_host()?).await?;
    shutdown_after(daemon, paths, checks).await
}

pub(super) async fn eventually<T>(mut inspect: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    poll_until(
        Duration::from_secs(20),
        Duration::from_millis(25),
        async || inspect(),
    )
    .await
}

/// Stop the daemon before its runtimes, including when a check panics.
pub(super) async fn shutdown_after<T>(
    daemon: RunningDaemon,
    paths: &PvPaths,
    checks: impl Future<Output = Result<T>>,
) -> Result<T> {
    let result = AssertUnwindSafe(checks).catch_unwind().await;
    let shutdown = daemon.shutdown().await.context("daemon shutdown failed");
    let stop = daemon::stop_recorded_runtimes(paths)
        .await
        .context("runtime cleanup failed");
    finish_checks(result, propagate_after_cleanup(shutdown, stop))
}

pub(super) fn finish_checks<T>(
    result: std::thread::Result<Result<T>>,
    cleanup: Result<()>,
) -> Result<T> {
    match result {
        Ok(result) => propagate_after_cleanup(result, cleanup),
        Err(panic) => {
            if let Err(error) = cleanup {
                eprintln!("fixture cleanup also failed: {error:#}");
            }
            resume_unwind(panic);
        }
    }
}

/// A scheduled scan means startup or the preceding scan has finished.
pub(super) async fn wait_for_health_scan(clock: &clock::FakeClock) -> Result<()> {
    wait_until(JOB_STATUS_WAIT_TIMEOUT, async || {
        Ok(clock.is_waiting(&daemon::RUNTIME_HEALTH_SCAN))
    })
    .await
    .context("waiting for the next runtime health scan")
}

pub(super) async fn advance_to_health_recovery(clock: &clock::FakeClock) -> Result<()> {
    // The first scan records the failure, the second runs the scheduled retry.
    clock
        .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
        .await?;
    clock
        .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
        .await?;
    Ok(())
}

pub(super) async fn wait_for_finished_job(paths: &PvPaths, id: &str) -> Result<JobRecord> {
    wait_for_jobs(paths, 1, |job| {
        job.id == id && job.status != JobStatus::Running
    })
    .await
    .with_context(|| format!("expected job {id:?} to finish"))
}

pub(super) async fn wait_for_scope(
    paths: &PvPaths,
    count: usize,
    scope: &str,
    status: JobStatus,
) -> Result<JobRecord> {
    wait_for_jobs(paths, count, |job| {
        job.scope == scope && job.status == status
    })
    .await
    .with_context(|| format!("expected {count} {status:?} jobs with scope {scope:?}"))
}

/// Returns the most recent match once at least `count` jobs match.
pub(super) async fn wait_for_jobs(
    paths: &PvPaths,
    count: usize,
    matches: impl Fn(&JobRecord) -> bool,
) -> Result<JobRecord> {
    let mut jobs = Vec::new();
    poll_until(
        JOB_STATUS_WAIT_TIMEOUT,
        JOB_STATUS_POLL_INTERVAL,
        async || {
            jobs = Database::open(paths)?.recent_jobs()?;
            let mut matching = jobs.iter().filter(|job| matches(job));
            Ok(matching
                .next()
                .filter(|_| 1 + matching.count() >= count)
                .cloned())
        },
    )
    .await
    .with_context(|| format!("waiting for {count} jobs; recent jobs: {jobs:#?}"))
}

pub(super) fn job_request(kind: &str, scope: &str) -> Value {
    json!({
        "protocol_version": daemon::PROTOCOL_VERSION,
        "command": "run_job",
        "kind":kind,
        "scope":scope,
    })
}

pub(super) async fn request_lines(paths: &PvPaths, request: Value) -> Result<Vec<Value>> {
    request_lines_from_bytes(paths, &serde_json::to_vec(&request)?).await
}

pub(super) async fn request_lines_from_bytes(
    paths: &PvPaths,
    request: &[u8],
) -> Result<Vec<Value>> {
    let mut responses = Vec::new();
    let mut stage = "connect and write";
    real::timeout(REQUEST_LINES_TIMEOUT, async {
        let mut lines = open_request(paths, request).await?;
        stage = "response read";
        while let Some(line) = lines.next_line().await? {
            responses.push(serde_json::from_str(&line)?);
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("daemon request timed out")
    .and_then(|result| result)
    .with_context(|| {
        format!(
            "daemon request {} failed during {stage} at {}; partial responses: {responses:?}",
            String::from_utf8_lossy(request),
            paths.daemon_socket()
        )
    })?;
    Ok(responses)
}

pub(super) async fn open_request(
    paths: &PvPaths,
    request: &[u8],
) -> Result<Lines<BufReader<UnixStream>>> {
    let mut stream = UnixStream::connect(paths.daemon_socket())
        .await
        .context("connect")?;
    stream.write_all(request).await.context("request write")?;
    stream.write_all(b"\n").await.context("newline write")?;
    Ok(BufReader::new(stream).lines())
}
