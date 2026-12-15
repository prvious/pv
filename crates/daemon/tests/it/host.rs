use std::io::Write as _;
use std::time::Duration;

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use platform::clock;
use platform::{GatewayListenerSource, GeneratedLocalCa, sign_project_certificate};
use pv_fake::{InstalledFake, Persona, write_fixture};
use resources::TargetPlatform;
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use state::testing::{project_input, test_home};
use state::{Database, ProjectRecord, PvPaths, fs};
use time::OffsetDateTime;

use crate::{
    DaemonError, DnsRepair, GatewayListenerHolder, HostIntegration, ProcessSpec,
    ReconciliationPhaseLog, gateway, stop_recorded_runtimes,
};

/// The daemon's host for a test: two test ports for the Gateway instead of ports 80 and 443, and
/// no DNS repair, which would reach the machine's own helper.
/// Every daemon a test starts shares one, so a Gateway one daemon started is probed where it
/// listens.
pub(crate) fn test_host() -> Result<HostIntegration> {
    let [http_port, https_port] = pv_fake::ports()?;

    Ok(HostIntegration {
        gateway_listeners: GatewayListenerSource::Bind {
            http_port,
            https_port,
        },
        dns_repair: DnsRepair::Off,
        #[cfg(target_os = "macos")]
        openssl_ca: None,
    })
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
            stop_recorded_runtimes(paths.clone()).await?;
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
        let cleanup_paths = paths.clone();
        let cleanup = || -> Result<()> {
            std::thread::Builder::new()
                .spawn(move || -> Result<()> {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(stop_recorded_runtimes(cleanup_paths))?;
                    Ok(())
                })?
                .join()
                .map_err(|_| anyhow!("cleanup thread panicked"))?
        };
        if let Err(error) = cleanup() {
            let record = json!({
                "level": "error",
                "target": "test_runtime",
                "event": "fixture_runtime_cleanup_failed",
                "message": format!("{error:#}"),
            });
            if let Ok(mut log) = fs::open_append_file(&paths.daemon_log()) {
                let _result = writeln!(log, "{record}");
            }
            let _result = writeln!(std::io::stderr().lock(), "{record}");
        }
    }
}

/// Run the test in its own process so setting inherited variables cannot affect its peers.
#[expect(
    clippy::disallowed_types,
    reason = "only a child process can inherit a controlled environment"
)]
pub(crate) fn run_test_with_env(
    test_name: &str,
    vars: impl IntoIterator<Item = (&'static str, &'static str)>,
) -> Result<()> {
    let directory = camino_tempfile::tempdir()?;
    let output = std::process::Command::new(std::env::args_os().next().unwrap())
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
    write_fixture(&release_path.join("share/postgres.bki"), "postgres catalog")?;
    let target_platform = TargetPlatform::current()?;
    for library in target_platform.openssl_library_names() {
        write_fixture(
            &release_path.join("lib").join(library),
            "postgres pv2 support file",
        )?;
    }
    for library in ["pg_trgm", "pgcrypto", "sslinfo"] {
        for relative_path in [
            format!(
                "lib/postgresql/{library}{}",
                target_platform.shared_library_suffix()
            ),
            format!("share/extension/{library}.control"),
        ] {
            write_fixture(
                &release_path.join(relative_path),
                "postgres pv2 support file",
            )?;
        }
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
        served_project_hostname(project)?,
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

pub(crate) fn served_project_hostname(project: &ProjectRecord) -> Result<&str> {
    project
        .primary_hostname
        .as_deref()
        .ok_or_else(|| anyhow!("expected Project `{}` to have a hostname", project.slug))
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

pub(crate) async fn wait_for_process_exit(pid: u32) -> Result<()> {
    for _attempt in 0..50 {
        if !process_is_alive(pid)? {
            return Ok(());
        }
        clock::poll(Duration::from_millis(20)).await;
    }
    Err(anyhow!("process {pid} was still running"))
}
