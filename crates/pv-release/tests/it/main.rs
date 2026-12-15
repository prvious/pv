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
use data_encoding::HEXLOWER;
use flate2::Compression;
use flate2::write::GzEncoder;
use insta::Settings;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::Permissions;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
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
    write_archive_with_directories(path, entries, &[])
}

fn write_archive_with_directories(
    path: &Utf8Path,
    entries: &[(&str, &[u8])],
    directories: &[&str],
) -> Result<()> {
    let file = fs_err::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);

    for directory in directories {
        let mut header = Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o755);
        header.set_entry_type(tar::EntryType::Directory);
        header.set_cksum();
        builder.append_data(&mut header, directory, &[] as &[u8])?;
    }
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

fn snapshot_settings(root: &Utf8Path) -> Settings {
    let mut settings = Settings::clone_current();
    settings.add_filter(root.as_str(), "<tempdir>");
    settings
}

fn read_optional_file(path: &Utf8Path) -> Result<Option<String>> {
    match fs_err::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn sha256(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
}

fn digest_and_size(bytes: &[u8]) -> (String, u64) {
    (sha256(bytes), bytes.len() as u64)
}

fn write_file(path: &Utf8Path, content: impl AsRef<[u8]>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs_err::create_dir_all(parent)?;
    }
    fs_err::write(path, content)?;
    Ok(())
}

fn write_executable(path: &Utf8Path, content: &str) -> Result<()> {
    write_file(path, content)?;
    fs_err::set_permissions(path, Permissions::from_mode(0o755))?;
    Ok(())
}

const REDIS_RECORD: &str = r#"{
  "resource": "redis",
  "track": "7.2",
  "upstream_version": "7.2.5",
  "pv_build_revision": "pv1",
  "artifact_version": "7.2.5-pv1",
  "platform": "darwin-arm64",
  "object_key": "resources/redis/7.2/7.2.5-pv1/darwin-arm64/redis-7.2.5-pv1-darwin-arm64.tar.gz",
  "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "size": 42,
  "published_at": "2026-06-06T12:00:00Z",
  "minimum_pv_version": "0.1.0",
  "license_files": ["LICENSE"],
  "notice_files": ["NOTICE"],
  "provenance": {
    "source_url": "https://download.redis.io/releases/redis-7.2.5.tar.gz",
    "source_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "recipe": "release/artifacts/recipes/redis/build.sh",
    "pv_commit": "0123456789abcdef0123456789abcdef01234567",
    "build_run_id": "local-test"
  }
}"#;

const PHP_8_4_RECORD: &str = r#"{
  "resource": "php",
  "track": "8.4",
  "upstream_version": "8.4.20",
  "pv_build_revision": "pv1",
  "artifact_version": "8.4.20-pv1",
  "platform": "darwin-arm64",
  "object_key": "resources/php/8.4/8.4.20-pv1/darwin-arm64/php-8.4.20-pv1-darwin-arm64.tar.gz",
  "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
  "size": 42,
  "published_at": "2026-06-07T12:00:00Z",
  "minimum_pv_version": "0.1.0",
  "license_files": ["LICENSE"],
  "notice_files": ["NOTICE"],
  "provenance": {
    "source_url": "https://www.php.net/distributions/php-8.4.20.tar.gz",
    "source_sha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
    "recipe": "release/artifacts/recipes/php/build.sh",
    "pv_commit": "0123456789abcdef0123456789abcdef01234567",
    "build_run_id": "local-test"
  }
}"#;
