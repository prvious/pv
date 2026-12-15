//! The pv-release crate's integration tests, in one binary so they compile and link once.

#![cfg(test)]

mod app_installer;
mod app_publication;
mod app_release_records;
mod archive_validation;
mod manifest_defaults;
mod manifest_generation;
mod publication;
mod recipe_fixtures;
mod recipe_metadata;
mod record_writer;
mod release_records;
mod smoke;
mod workflow_defaults;

use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::process::Output;

#[expect(
    clippy::disallowed_types,
    reason = "release tooling CLI tests execute the pv-release binary"
)]
type StdCommand = std::process::Command;

fn run_pv_release(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Output> {
    StdCommand::new(env!("CARGO_BIN_EXE_pv-release"))
        .args(args)
        .output()
        .context("failed to execute pv-release")
}

fn assert_command_success(output: &Output, label: &str) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }

    bail!(
        "{label} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
