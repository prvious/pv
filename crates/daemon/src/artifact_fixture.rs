//! Real tarballs and manifest entries for the daemon's install and update tests.

use std::io::Write;

use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use flate2::Compression;
use flate2::write::GzEncoder;
use resources::testing::{
    FixtureArtifact, fixture_executable, published_at_for, seed_publication_time, single_track,
};
use rustix::fs::{Mode, fchmod};
use serde_json::Value;
use state::{Database, PvPaths, fs};
use tar::Builder;

use crate::test_host::write_postgres_support_files;

pub(crate) struct TestArtifact {
    pub(crate) archive: Vec<u8>,
    pub(crate) url: String,
    pub(crate) resource: Value,
    cache_name: String,
}

impl TestArtifact {
    pub(crate) fn stub(name: &str, track: &str, version: &str) -> Result<Self> {
        let root = tempdir()?;
        write_stub(&root.path().join(fixture_executable(name)))?;
        if name == "postgres" {
            pv_fake::write_fixture(&root.path().join("bin/initdb"), "#!/bin/sh\nexit 0\n")?;
            write_postgres_support_files(root.path())?;
        }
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
        let mut artifact =
            FixtureArtifact::new(name, version, "any").with_archive(tar.into_inner()?.finish()?);
        artifact.entry["published_at"] = "2026-06-08T00:00:00Z".into();
        let resource = single_track(name, track, &[&artifact]);
        let url = artifact.entry["url"].as_str().unwrap().to_owned();
        let sha256 = artifact.entry["sha256"].as_str().unwrap();
        Ok(Self {
            archive: artifact.bytes,
            url,
            resource,
            cache_name: format!("{sha256}-{name}-{version}-any.tar.gz"),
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
    seed_publication_time(&release, published_at_for(version))?;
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
