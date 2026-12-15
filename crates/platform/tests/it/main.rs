//! The platform crate's integration tests, in one binary so they compile and link once.

#![cfg(test)]

use std::fmt::Debug;

use camino::Utf8Path;

mod boot_session;
mod gateway_listeners;
mod hooks;
mod launch_agent;
mod linux_ca;
mod linux_daemon_registration;
mod process_identity;
mod resolver_config;

fn file_state(root: &Utf8Path, state: impl Debug) -> String {
    let state = format!("{state:?}").replace(root.as_str(), "[tempdir]");
    if let Some((prefix, _)) = state.split_once(", message: ")
        && prefix.starts_with("Unreadable ")
    {
        return format!("{prefix}, message: \"<read error>\" }}");
    }
    state
}
