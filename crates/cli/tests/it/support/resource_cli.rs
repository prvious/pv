use std::io;
use std::path::PathBuf;

use camino::{Utf8Path, Utf8PathBuf};
use cli::Environment;
pub(crate) use resources::testing::ScriptedClient;
use resources::testing::{FixtureArtifact, manifest_with_resources, single_track};
use resources::{ResourceHttpClient, ResourcesError, TargetPlatform};
use state::{
    Database, ManagedResourceTrackRecord, PortRequest, PvPaths, RuntimeObservedStatus,
    RuntimeSubject, fs,
};

pub(crate) const MANIFEST_URL: &str = "https://artifacts.example.test/manifest.json";

#[derive(Clone, Copy)]
pub(crate) struct ResourceCliSpec {
    pub(crate) resource_name: &'static str,
    pub(crate) executable_path: &'static str,
}

#[derive(Debug)]
pub(crate) struct TestEnvironment {
    home: PathBuf,
    current_dir: PathBuf,
    client: ScriptedClient,
    pub(crate) target_platform_resolution_fails: bool,
    /// Renders stdout as a terminal of this width.
    pub(crate) terminal_width: Option<usize>,
}

impl TestEnvironment {
    pub(crate) fn new(home: &Utf8Path, current_dir: &Utf8Path, client: ScriptedClient) -> Self {
        Self {
            home: home.as_std_path().to_path_buf(),
            current_dir: current_dir.as_std_path().to_path_buf(),
            client,
            target_platform_resolution_fails: false,
            terminal_width: None,
        }
    }

    pub(crate) fn text_request_count(&self) -> usize {
        self.client.text_request_count()
    }

    pub(crate) fn byte_request_count(&self) -> usize {
        self.client.byte_request_count()
    }
}

impl Environment for TestEnvironment {
    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.current_dir.clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from("/bin/pv"))
    }

    fn stdout_is_terminal(&self) -> bool {
        self.terminal_width.is_some()
    }

    fn terminal_width(&self) -> Option<usize> {
        self.terminal_width
    }

    fn artifact_manifest_url(&self) -> Option<String> {
        Some(MANIFEST_URL.to_string())
    }

    fn resource_http_client(&self) -> Option<&dyn ResourceHttpClient> {
        Some(&self.client)
    }

    fn target_platform(&self) -> Option<TargetPlatform> {
        Some(TargetPlatform::DarwinArm64)
    }

    fn resolve_target_platform(&self) -> resources::Result<TargetPlatform> {
        if self.target_platform_resolution_fails {
            return Err(ResourcesError::UnsupportedPlatform {
                platform: "linux-aarch64".to_string(),
            });
        }

        Ok(TargetPlatform::DarwinArm64)
    }
}

pub(crate) fn managed_resource_records(
    database: &Database,
    spec: ResourceCliSpec,
) -> anyhow::Result<Vec<ManagedResourceTrackRecord>> {
    Ok(database
        .managed_resource_tracks()?
        .into_iter()
        .filter(|record| record.resource_name == spec.resource_name)
        .collect())
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
pub(crate) struct ResourceRecordSnapshot {
    resource_name: String,
    track: String,
    desired_state: String,
    installed_version: Option<String>,
    current_artifact_path: Option<String>,
    usage_count: i64,
    removal_prune: bool,
    removal_force: bool,
}

pub(crate) fn resource_record_snapshots(
    records: &[ManagedResourceTrackRecord],
    root: &Utf8Path,
) -> anyhow::Result<Vec<ResourceRecordSnapshot>> {
    records
        .iter()
        .map(|record| resource_record_snapshot(record, root))
        .collect()
}

fn resource_record_snapshot(
    record: &ManagedResourceTrackRecord,
    root: &Utf8Path,
) -> anyhow::Result<ResourceRecordSnapshot> {
    Ok(ResourceRecordSnapshot {
        resource_name: record.resource_name.clone(),
        track: record.track.clone(),
        desired_state: format!("{:?}", record.desired_state),
        installed_version: record.installed_version.clone(),
        current_artifact_path: record
            .current_artifact_path
            .as_ref()
            .map(|path| path.strip_prefix(root).map(Utf8Path::to_string))
            .transpose()?,
        usage_count: record.usage_count,
        removal_prune: record.removal_prune,
        removal_force: record.removal_force,
    })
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
    let mut database = Database::open(&pv_paths(home))?;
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
    let current = pv_paths(home)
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
    pv_paths(home)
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
        PortRequest::resource_port(spec.resource_name, track, port_name, port, port, port),
        |_| true,
    )?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::Resource {
            name: spec.resource_name.to_string(),
            track: track.to_string(),
        },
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

pub(crate) fn pv_paths(home: &Utf8Path) -> PvPaths {
    PvPaths::for_home(home.to_path_buf())
}
