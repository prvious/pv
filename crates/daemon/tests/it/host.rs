use std::io::Write as _;

use anyhow::{Result, anyhow};
use camino::Utf8Path;
use camino_tempfile::Utf8TempDir;
use platform::{GatewayListenerSource, GeneratedLocalCa, sign_project_certificate};
use pv_fake::write_fixture;
use serde_json::json;
use state::testing::{project_input, test_home};
use state::{Database, ProjectRecord, PvPaths, fs};
use time::{Duration, OffsetDateTime};

use crate::{
    DaemonError, DnsRepair, GatewayListenerHolder, HostIntegration, ReconciliationPhaseLog,
    gateway, stop_recorded_runtimes,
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
        now - Duration::days(1),
        now + Duration::days(remaining_days),
    )?;
    write_fixture(
        &paths.project_tls_certificate(&project.id),
        &format!("{}{}", generated.certificate_pem, local_ca.certificate_pem),
    )?;
    write_fixture(
        &paths.project_tls_private_key(&project.id),
        &generated.private_key_pem,
    )?;

    Ok(())
}

pub(crate) fn served_project_hostname(project: &ProjectRecord) -> Result<&str> {
    project
        .primary_hostname
        .as_deref()
        .ok_or_else(|| anyhow!("expected Project `{}` to have a hostname", project.slug))
}
