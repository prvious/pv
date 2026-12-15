use std::io::Write as _;

use anyhow::{Result, anyhow};
use camino_tempfile::Utf8TempDir;
use serde_json::json;
use state::testing::test_home;
use state::{PvPaths, fs};

use crate::{DnsRepair, GatewayListenerHolder, HostIntegration, stop_recorded_runtimes};
use platform::GatewayListenerSource;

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
