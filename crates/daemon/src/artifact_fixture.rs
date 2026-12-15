//! Real tarballs and manifest entries for the daemon's install and update tests.

use std::io::Write;

use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use flate2::Compression;
use flate2::write::GzEncoder;
use rustix::fs::{Mode, fchmod};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use state::{Database, PvPaths, fs};
use tar::Builder;

pub(crate) struct TestArtifact {
    pub(crate) archive: Vec<u8>,
    pub(crate) url: String,
    pub(crate) resource: Value,
    cache_name: String,
}

impl TestArtifact {
    pub(crate) fn stub(name: &str, track: &str, version: &str, executable: &str) -> Result<Self> {
        let root = tempdir()?;
        write_stub(&root.path().join(executable))?;
        Self::from_directory(name, track, version, root.path())
    }

    pub(crate) fn from_directory(
        name: &str,
        track: &str,
        version: &str,
        root: &Utf8Path,
    ) -> Result<Self> {
        let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        tar.append_dir_all(format!("{name}-{version}"), root)?;
        let archive = tar.into_inner()?.finish()?;
        let sha256 = format!("{:x}", Sha256::digest(&archive));
        let file_name = format!("{name}-{version}-any.tar.gz");
        let url = format!("https://artifacts.example.test/{file_name}");
        let upstream = version.strip_suffix("-pv1").unwrap_or(version);
        let artifact = manifest_artifact(version, upstream, &url, &sha256, archive.len() as u64);
        let resource = json!({
            "name": name,
            "default_track": track,
            "tracks": [{"name": track, "artifacts": [artifact]}],
        });
        Ok(Self {
            archive,
            url,
            resource,
            cache_name: format!("{sha256}-{file_name}"),
        })
    }

    pub(crate) fn cache(&self, paths: &PvPaths) -> Result<Utf8PathBuf> {
        let path = paths.downloads().join(&self.cache_name);
        fs::create_new_file(&path)?.write_all(&self.archive)?;
        Ok(path)
    }
}

/// For tests that install a command but never need a running service.
pub(crate) fn write_stub(path: &Utf8Path) -> Result<()> {
    let mut file = fs::create_new_file(path)?;
    file.write_all(b"#!/bin/sh\nexit 0\n")?;
    fchmod(&file, Mode::from_raw_mode(0o755))?;
    Ok(())
}

pub(crate) fn manifest_artifact(
    artifact_version: &str,
    upstream_version: &str,
    url: &str,
    sha256: &str,
    size: u64,
) -> Value {
    json!({
        "artifact_version": artifact_version,
        "upstream_version": upstream_version,
        "pv_build_revision": "1",
        "platform": "any",
        "url": url,
        "sha256": sha256,
        "size": size,
        "published_at": "2026-06-08T00:00:00Z",
    })
}

/// Put the runtime files and the installed-track record at the same release.
pub(crate) fn seed_release<T>(
    paths: &PvPaths,
    resource: &str,
    track: &str,
    version: &str,
    install: impl FnOnce(&Utf8Path) -> Result<T>,
) -> Result<T> {
    let release = paths
        .resources()
        .join(resource)
        .join(track)
        .join("releases")
        .join(version);
    let installed = install(&release)?;
    Database::open(paths)?
        .record_managed_resource_track_installed(resource, track, version, &release)?;
    Ok(installed)
}

pub(crate) fn seed_mailpit_ports(database: &mut Database, track: &str) -> Result<[u16; 2]> {
    Ok([
        pv_fake::seed_resource_port(database, "mailpit", track, "smtp")?,
        pv_fake::seed_resource_port(database, "mailpit", track, "dashboard")?,
    ])
}
