use std::io::{self, Write};

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
pub(crate) use resources::testing::ScriptedClient;
use resources::testing::{FixtureArtifact, manifest_with_resources, single_track};
use state::{
    Database, ManagedResourceTrackInstallInput, ManagedResourceTrackRecord, PortRequest, PvPaths,
    RuntimeObservedStatus, RuntimeSubject, fs,
};

pub(crate) const REPORT_TRACKS: [(&str, &str, &str); 6] = [
    ("php", "8.4", "8.4.8-pv1"),
    ("mysql", "8.0", "8.0.36-pv1"),
    ("postgres", "16", "16.4-pv1"),
    ("redis", "7", "7.2.5-pv1"),
    ("mailpit", "1", "1.20.0-pv1"),
    ("rustfs", "1", "1.0.0-pv1"),
];

pub(crate) fn seed_installed_tracks<'a>(
    paths: &PvPaths,
    tracks: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) -> anyhow::Result<Database> {
    let mut database = Database::open(paths)?;
    for (resource_name, track, installed_version) in tracks {
        let artifact = paths
            .resources()
            .join(resource_name)
            .join(track)
            .join("artifact");
        database.record_managed_resource_tracks_desired_and_installed(&[
            ManagedResourceTrackInstallInput {
                resource_name,
                track,
                installed_version,
                current_artifact_path: &artifact,
            },
        ])?;
    }
    Ok(database)
}

#[derive(Clone, Copy)]
pub(crate) struct ResourceCliSpec {
    pub(crate) resource_name: &'static str,
    pub(crate) executable_path: &'static str,
}

pub(crate) fn resource_records(
    database: &Database,
    root: &Utf8Path,
) -> anyhow::Result<Vec<ManagedResourceTrackRecord>> {
    let mut records = database.managed_resource_tracks()?;
    for record in &mut records {
        record.updated_at.clear();
        if let Some(path) = &mut record.current_artifact_path {
            *path = path.strip_prefix(root)?.to_owned();
        }
    }
    Ok(records)
}

impl ResourceCliSpec {
    pub(crate) fn artifact(self, version: &str) -> FixtureArtifact {
        let mut artifact = FixtureArtifact::new(
            self.resource_name,
            version,
            "darwin-arm64",
            self.executable_path,
        );
        artifact.entry["published_at"] = "2026-05-26T13:30:00Z".into();
        artifact
    }
}

pub(crate) fn prepare_existing_release(
    home: &Utf8Path,
    track: &str,
    artifact: &FixtureArtifact,
) -> anyhow::Result<()> {
    let executable = release_path(home, track, artifact).join(&artifact.executable_path);
    pv_fake::write_fixture(&executable, "fixture executable\n")
}

pub(crate) fn record_installed_artifact(
    home: &Utf8Path,
    track: &str,
    artifact: &FixtureArtifact,
) -> anyhow::Result<Utf8PathBuf> {
    prepare_existing_release(home, track, artifact)?;
    let release = release_path(home, track, artifact);
    point_current_release(home, track, artifact)?;
    let mut database = Database::open(&PvPaths::for_home(home))?;
    database.record_managed_resource_track_installed(
        &artifact.resource_name,
        track,
        &artifact.version,
        &release,
    )?;

    Ok(release)
}

fn point_current_release(
    home: &Utf8Path,
    track: &str,
    artifact: &FixtureArtifact,
) -> anyhow::Result<()> {
    let current = PvPaths::for_home(home)
        .resources()
        .join(&artifact.resource_name)
        .join(track)
        .join("current");
    fs::symlink_file(
        &Utf8PathBuf::from(format!("releases/{}", artifact.version)),
        &current,
    )?;

    Ok(())
}

pub(crate) fn release_path(
    home: &Utf8Path,
    track: &str,
    artifact: &FixtureArtifact,
) -> Utf8PathBuf {
    PvPaths::for_home(home)
        .resources()
        .join(&artifact.resource_name)
        .join(track)
        .join("releases")
        .join(&artifact.version)
}

pub(crate) fn seed_running_resource(
    paths: &PvPaths,
    track: &str,
    port_name: &str,
    port: u16,
    spec: ResourceCliSpec,
) -> anyhow::Result<()> {
    let mut database = Database::open(paths)?;
    database.assign_port(
        PortRequest::resource(spec.resource_name, track, port_name, port),
        |_| true,
    )?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource(spec.resource_name, track),
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;

    Ok(())
}

pub(crate) fn resource_manifest(
    default_track: &str,
    artifacts: &[&FixtureArtifact],
    spec: ResourceCliSpec,
) -> String {
    manifest_with_resources(&[single_track(spec.resource_name, default_track, artifacts)])
}

pub(crate) fn outside_project() -> anyhow::Result<(Utf8TempDir, Utf8PathBuf, Utf8PathBuf)> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    Ok((tempdir, home, current_dir))
}

pub(crate) struct ClosedStderr;

impl Write for ClosedStderr {
    fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
