//! The daemon's integration tests, in one binary so they compile and link once.

#![cfg(test)]

// Shared sources in host and sql_foundation import these from the crate root.
use daemon::{
    DaemonError, DnsRepair, GatewayListenerHolder, HostIntegration, stop_recorded_runtimes,
};
use pv_fake::file_events;
use resources::testing::{FixtureArtifact, manifest_resource, manifest_track};
use serde_json::Value;

mod caddy_admin;
mod daemon_fixture;
mod daemon_foundation;
mod gateway_config;
mod gateway_reconciliation;
mod gateway_runtime_contracts;
mod host;
mod loopback_port_probe;
mod monitor;
mod project_env_reconciliation;
mod project_hooks;
mod real_artifact_gateway_e2e;
mod sql_foundation;
mod supervisor_foundation;

/// Run the test in its own process so setting the inherited PHP variables cannot affect its peers.
#[expect(
    clippy::disallowed_types,
    reason = "only a child process can inherit a controlled environment"
)]
fn run_with_parent_php_ini_env(test_name: &str) -> anyhow::Result<()> {
    let directory = camino_tempfile::tempdir()?;
    let output = std::process::Command::new(std::env::args_os().next().unwrap())
        .args(["--exact", test_name, "--ignored", "--nocapture"])
        .current_dir(directory.path())
        .env("PHPRC", "parent-phprc")
        .env("PHP_INI_SCAN_DIR", "parent-scan-dir")
        .output()?;

    // A name that matches no test also exits successfully.
    anyhow::ensure!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains(" 1 passed;"),
        "nested test {test_name} failed: {output:?}",
    );
    Ok(())
}

/// A cached catalog for track resolution. No archive is downloaded.
fn catalog_resource(name: &str, default_track: &str, tracks: &[(&str, &str)]) -> Value {
    let tracks = tracks
        .iter()
        .map(|(track, version)| {
            let artifact =
                FixtureArtifact::new(name, version, "darwin-arm64", &format!("bin/{name}"));
            manifest_track(track, &[&artifact])
        })
        .collect();
    manifest_resource(name, default_track, tracks)
}
