//! The daemon's integration tests, in one binary so they compile and link once.

#![cfg(test)]

// Shared sources in host and sql_foundation import these from the crate root.
use daemon::{
    DaemonError, DnsRepair, GatewayListenerHolder, HostIntegration, stop_recorded_runtimes,
};
use pv_fake::file_events;

mod caddy_admin;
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
