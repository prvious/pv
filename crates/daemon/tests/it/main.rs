//! The daemon's integration tests, in one binary so they compile and link once.

#![cfg(test)]

// The shared host imports these from the crate root.
use daemon::{
    DaemonError, GatewayListenerHolder, HostIntegration, ProcessSpec, ReconciliationPhaseLog,
    block_on, gateway, stop_recorded_runtimes,
};
use pv_fake::file_events;
use resources::testing::{FixtureArtifact, manifest_resource, manifest_track};
use resources::{
    ManagedResourceCommands, NoDownloadProgress, PhpPairInstall, TrackSelector,
    UreqResourceHttpClient,
};
use serde_json::Value;

mod caddy_admin;
mod cleanup;
mod daemon_fixture;
mod daemon_foundation;
mod gateway_config;
mod gateway_reconciliation;
mod gateway_runtime_contracts;
mod host;
mod leftovers;
mod loopback_port_probe;
mod monitor;
mod project_env_reconciliation;
mod project_hooks;
mod real_artifact_gateway_e2e;
mod supervisor_foundation;

fn install_php_pair(commands: &ManagedResourceCommands) -> anyhow::Result<PhpPairInstall> {
    Ok(commands.install_php_pair(
        TrackSelector::Latest,
        &UreqResourceHttpClient::new(),
        &NoDownloadProgress,
    )?)
}

fn run_with_parent_php_ini_env(test_name: &str) -> anyhow::Result<()> {
    host::run_test_with_env(
        test_name,
        [
            ("PHPRC", "parent-phprc"),
            ("PHP_INI_SCAN_DIR", "parent-scan-dir"),
        ],
    )
}

/// A cached catalog for track resolution. No archive is downloaded.
fn catalog_resource(name: &str, default_track: &str, tracks: &[(&str, &str)]) -> Value {
    let tracks = tracks
        .iter()
        .map(|(track, version)| {
            let artifact = FixtureArtifact::new(name, version, "darwin-arm64");
            manifest_track(track, &[&artifact])
        })
        .collect();
    manifest_resource(name, default_track, tracks)
}

fn shell_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}
