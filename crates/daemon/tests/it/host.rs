use std::io::Write as _;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use platform::clock::{self, real};
use platform::{GeneratedLocalCa, sign_project_certificate};
use pv_fake::{InstalledFake, Persona, write_fixture};
use resources::{
    ManagedResourceCommands, ManagedResourceInstall, ResourceAdapter, TargetPlatform,
    TrackSelector, UreqResourceHttpClient, testing::postgres_support_files,
};
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use state::testing::{project_input, test_home};
use state::{Database, ProjectRecord, PvPaths, fs};
use time::OffsetDateTime;

use crate::{
    DaemonError, GatewayListenerHolder, HostIntegration, ProcessSpec, ReconciliationPhaseLog,
    block_on, gateway, stop_recorded_runtimes,
};

/// The daemon's host for a test: two test ports for the Gateway instead of ports 80 and 443, and
/// no DNS repair, which would reach the machine's own helper.
/// Every daemon a test starts shares one, so a Gateway one daemon started is probed where it
/// listens.
pub(crate) fn test_host() -> Result<HostIntegration> {
    Ok(HostIntegration::isolated(pv_fake::ports()?))
}

/// The Gateway's listeners for a test that reconciles without a daemon.
pub(crate) fn test_gateway_listeners() -> Result<GatewayListenerHolder> {
    Ok(GatewayListenerHolder::new(test_host()?.gateway_listeners))
}

pub(crate) async fn reconcile_installed_gateway(
    paths: &PvPaths,
    listeners: &GatewayListenerHolder,
) -> Result<String, DaemonError> {
    let log = ReconciliationPhaseLog::new(paths, "gateway-test", "reconcile", "system");
    Ok(gateway::reconcile_gateway_runtimes(paths, listeners, &log)
        .await?
        .summary)
}

pub(crate) fn runtime_home() -> Result<(Utf8TempDir, PvPaths)> {
    let (directory, paths) = test_home()?;
    fs::ensure_layout(&paths)?;
    Ok((directory, paths))
}

pub(crate) fn real_artifact_home() -> Result<Option<(Utf8TempDir, PvPaths, ManagedResourceCommands)>>
{
    let Some(url) = pv_fake::real_artifact_manifest_url()? else {
        return Ok(None);
    };
    let (directory, paths) = runtime_home()?;
    let commands = ManagedResourceCommands::new(paths.clone(), url, TargetPlatform::current()?);
    Ok(Some((directory, paths, commands)))
}

pub(crate) fn install_latest(
    commands: &ManagedResourceCommands,
    name: &str,
) -> Result<ManagedResourceInstall> {
    Ok(commands.install(
        &ResourceAdapter::for_target(name, commands.target_platform)?,
        TrackSelector::Latest,
        &UreqResourceHttpClient::new(),
    )?)
}

pub(crate) fn runtime_log(path: &Utf8Path) -> String {
    let log = fs::read_to_string(path).unwrap_or_else(|error| error.to_string());
    format!("runtime log {path}:\n{log}")
}

/// Stop the test home's runtimes through their monitors. An early return or panic
/// falls back to a separate thread because Drop may run inside a Tokio runtime.
pub(crate) struct RuntimeGuard(Option<PvPaths>);

impl RuntimeGuard {
    pub(crate) fn home() -> Result<(Utf8TempDir, PvPaths, Self)> {
        let (directory, paths) = test_home()?;
        let guard = Self::new(&paths)?;
        Ok((directory, paths, guard))
    }

    pub(crate) fn new(paths: &PvPaths) -> Result<Self> {
        pv_fake::install_monitor(paths)?;
        Ok(Self(Some(paths.clone())))
    }

    pub(crate) async fn cleanup(&mut self) -> Result<()> {
        if let Some(paths) = &self.0 {
            stop_recorded_runtimes(paths).await?;
            self.0 = None;
        }
        Ok(())
    }
}

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        let Some(paths) = self.0.take() else {
            return;
        };
        let log_path = paths.daemon_log();
        let cleanup = || -> Result<()> {
            std::thread::Builder::new()
                .spawn(move || block_on(stop_recorded_runtimes(&paths)))?
                .join()
                .map_err(|_| anyhow!("cleanup thread panicked"))??;
            Ok(())
        };
        if let Err(error) = cleanup() {
            let record = json!({
                "level": "error",
                "target": "test_runtime",
                "event": "fixture_runtime_cleanup_failed",
                "message": format!("{error:#}"),
            });
            if let Ok(mut log) = fs::open_private_append_file(&log_path) {
                let _result = writeln!(log, "{record}");
            }
            let _result = writeln!(std::io::stderr().lock(), "{record}");
        }
    }
}

/// Run the test in its own process so setting inherited variables cannot affect its peers.
pub(crate) fn run_test_with_env(
    test_name: &str,
    vars: impl IntoIterator<Item = (&'static str, &'static str)>,
) -> Result<()> {
    let directory = camino_tempfile::tempdir()?;
    let output = Command::new(std::env::args_os().next().unwrap())
        .args(["--exact", test_name, "--ignored", "--nocapture"])
        .current_dir(directory.path())
        .envs(vars)
        .output()?;

    // A name that matches no test also exits successfully.
    anyhow::ensure!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains(" 1 passed;"),
        "nested test {test_name} failed: {output:?}",
    );
    Ok(())
}

pub(crate) fn reconciliation_phase_events(paths: &PvPaths, job_id: &str) -> Result<Vec<Value>> {
    Ok(daemon_log_events(paths)?
        .into_iter()
        .filter(|event| {
            event["event"] == "reconciliation_phase_completed" && event["job_id"] == job_id
        })
        .collect())
}

/// Counting nested work twice catches artifact operations inside the final apply.
/// Queueing precedes execution and finalization supplies the total.
pub(crate) fn assert_phase_time_within_execution(events: &[Value]) -> Result<()> {
    let mut phase_total = 0;
    let mut total_execution = None;
    for event in events {
        let elapsed = event["elapsed_ms"]
            .as_u64()
            .with_context(|| format!("phase {} is missing elapsed_ms", event["phase"]))?;
        match event["phase"].as_str() {
            Some("queue") => {}
            Some("finalization") => {
                assert!(total_execution.is_none(), "repeated finalization phase");
                total_execution = Some(
                    event["total_execution_ms"]
                        .as_u64()
                        .context("missing total_execution_ms")?,
                );
            }
            _ => phase_total += elapsed,
        }
    }
    let total_execution = total_execution.context("missing finalization phase")?;
    assert!(
        phase_total <= total_execution,
        "phases overlap: {phase_total}ms of phase time exceeds {total_execution}ms of execution"
    );
    Ok(())
}

pub(crate) fn daemon_log_events(paths: &PvPaths) -> Result<Vec<Value>> {
    Ok(fs::read_to_string(&paths.daemon_log())?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?)
}

pub(crate) fn link_named_project(
    paths: &PvPaths,
    root: &Utf8Path,
    name: &str,
    config: &str,
) -> Result<ProjectRecord> {
    link_project(paths, &root.join(name), &format!("{name}.test"), config)
}

pub(crate) fn link_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
    primary_hostname: &str,
    config_source: &str,
) -> Result<ProjectRecord> {
    write_fixture(&project_path.join("pv.yml"), config_source)?;
    Ok(Database::open(paths)?
        .link_project(project_input(project_path, primary_hostname, None))?
        .project)
}

pub(crate) fn write_project_config(project: &ProjectRecord, config_source: &str) -> Result<()> {
    write_fixture(&project.config_path, config_source)
}

pub(crate) fn read_dotenv(project: &ProjectRecord) -> Result<String> {
    Ok(fs::read_to_string(&project.path.join(".env"))?)
}

pub(crate) fn read_optional_dotenv(project: &ProjectRecord) -> Result<Option<String>> {
    Ok(fs::read_optional_to_string(&project.path.join(".env"))?)
}

/// The fakes and their scenario files, which an archive carries and PV extracts together.
pub(crate) fn install_postgres_fakes(
    release_path: &Utf8Path,
    postgres: Persona,
) -> Result<InstalledFake> {
    pv_fake::install(&release_path.join("bin/initdb"), Persona::Initdb)?;
    let fake = pv_fake::install(&release_path.join("bin/postgres"), postgres)?;
    write_postgres_support_files(release_path)?;
    Ok(fake)
}

pub(crate) fn write_postgres_support_files(release_path: &Utf8Path) -> Result<()> {
    for file in postgres_support_files(TargetPlatform::current()?) {
        write_fixture(&release_path.join(file), "postgres pv2 support file")?;
    }
    Ok(())
}

pub(crate) fn write_project_certificate(
    paths: &PvPaths,
    project: &ProjectRecord,
    local_ca: &GeneratedLocalCa,
    remaining_days: i64,
) -> Result<()> {
    let now = OffsetDateTime::now_utc();
    let generated = sign_project_certificate(
        project.served_hostname()?,
        &local_ca.certificate_pem,
        &local_ca.private_key_pem,
        now - time::Duration::days(1),
        now + time::Duration::days(remaining_days),
    )?;
    write_fixture(
        &paths.project_tls_certificate(&project.id),
        &format!("{}{}", generated.certificate_pem, local_ca.certificate_pem),
    )?;
    write_fixture(
        &paths.project_tls_private_key(&project.id),
        &generated.private_key_pem,
    )
}

/// Keeps a shell alive until it is stopped, but for 150 s at most, so a test that dies before
/// stopping it leaves nothing running for long. That outlasts the CI profile's 120 s limit on a
/// test, so a stalled test can't pass because its fixture exited on its own.
pub(crate) const IDLE_SHELL_LOOP: &str =
    "i=0; while [ $i -lt 150 ]; do sleep 1; i=$((i + 1)); done";

pub(crate) fn process_spec(
    paths: &PvPaths,
    name: &str,
    command: impl Into<Utf8PathBuf>,
    arguments: Vec<String>,
) -> ProcessSpec {
    ProcessSpec {
        name: name.to_string(),
        command: command.into(),
        arguments,
        private_environment: Default::default(),
        config_path: paths.config().join(format!("{name}.json")),
        config_fingerprint: None,
        log_path: paths.logs().join(format!("{name}.log")),
        metadata_path: paths.run().join(format!("{name}.json")),
        resource_name: name.to_string(),
        track: "test".to_string(),
    }
}

pub(crate) fn pid_of(pid: u32) -> Result<Pid> {
    Pid::from_raw(i32::try_from(pid)?).ok_or_else(|| anyhow!("invalid pid {pid}"))
}

pub(crate) fn runtime_metadata(path: &Utf8Path) -> Result<Value> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

pub(crate) fn runtime_pid(path: &Utf8Path) -> Result<u32> {
    Ok(serde_json::from_value(
        runtime_metadata(path)?["pid"].clone(),
    )?)
}

pub(crate) fn process_is_alive(pid: u32) -> Result<bool> {
    match test_kill_process(pid_of(pid)?) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(error) => Err(anyhow!("failed to inspect process {pid}: {error}")),
    }
}

pub(crate) async fn wait_until(
    timeout: Duration,
    mut ready: impl AsyncFnMut() -> Result<bool>,
) -> Result<()> {
    poll_until(timeout, Duration::from_millis(10), async || {
        Ok(ready().await?.then_some(()))
    })
    .await
}

pub(crate) async fn poll_until<T>(
    timeout: Duration,
    interval: Duration,
    mut inspect: impl AsyncFnMut() -> Result<Option<T>>,
) -> Result<T> {
    real::timeout(timeout, async {
        loop {
            if let Some(value) = inspect().await? {
                return Ok(value);
            }
            clock::poll(interval).await;
        }
    })
    .await
    .context("timed out waiting for the daemon")?
}

pub(crate) async fn wait_for_process_exit(pid: u32) -> Result<()> {
    for _attempt in 0..50 {
        if !process_is_alive(pid)? {
            return Ok(());
        }
        clock::poll(Duration::from_millis(20)).await;
    }
    Err(anyhow!("process {pid} was still running"))
}
