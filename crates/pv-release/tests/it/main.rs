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
use camino::Utf8Path;
use flate2::Compression;
use flate2::write::GzEncoder;
use std::ffi::OsStr;
use std::process::Output;
use tar::{Builder, Header};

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

fn write_archive(path: &Utf8Path, entries: &[(&str, &[u8])]) -> Result<()> {
    let file = fs_err::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);

    for (path, content) in entries {
        let mut header = Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, *content)?;
    }

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}
