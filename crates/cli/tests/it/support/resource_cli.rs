use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use cli::{Answer, Environment, Prompt, PromptKind};
pub(crate) use resources::testing::ScriptedClient;
use resources::testing::{FixtureArtifact, manifest_with_resources, single_track};
use resources::{ResourceHttpClient, TargetPlatform};
use state::{
    Database, ManagedResourceTrackInstallInput, ManagedResourceTrackRecord, PortRequest, PvPaths,
    RuntimeLifecycleLock, RuntimeObservedStatus, RuntimeSubject, StateError, fs,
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

#[derive(Debug)]
pub(crate) struct TestEnvironment {
    home: Utf8PathBuf,
    current_dir: PathBuf,
    vars: BTreeMap<String, OsString>,
    client: ScriptedClient,
    pub(crate) target_platform: TargetPlatform,
    exec_calls: RefCell<Vec<ExecCall>>,
    pub(crate) terminal_width: Option<usize>,
    interactive: bool,
}

impl TestEnvironment {
    pub(crate) fn new(home: &Utf8Path, current_dir: &Utf8Path, client: ScriptedClient) -> Self {
        Self {
            home: home.to_owned(),
            current_dir: current_dir.as_std_path().to_path_buf(),
            vars: BTreeMap::new(),
            client,
            target_platform: TargetPlatform::DarwinArm64,
            exec_calls: RefCell::new(Vec::new()),
            terminal_width: None,
            interactive: false,
        }
    }

    pub(crate) fn with_terminal(mut self, width: usize) -> Self {
        self.terminal_width = Some(width);
        self.interactive = true;
        self
    }

    pub(crate) fn with_var(mut self, key: &str, value: impl Into<OsString>) -> Self {
        self.vars.insert(key.to_string(), value.into());
        self
    }

    pub(crate) fn text_request_count(&self) -> usize {
        self.client.text_request_count()
    }

    pub(crate) fn byte_request_count(&self) -> usize {
        self.client.byte_request_count()
    }

    pub(crate) fn assert_offline(&self) {
        assert_eq!(self.text_request_count(), 0);
        assert_eq!(self.byte_request_count(), 0);
    }

    pub(crate) fn exec_calls(&self) -> Vec<ExecCall> {
        self.exec_calls.borrow().clone()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExecCall {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
}

fn exec_env_snapshot(env: &[(OsString, OsString)]) -> Vec<(String, String)> {
    env.iter()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

impl Environment for TestEnvironment {
    fn var_os(&self, key: &str) -> Option<OsString> {
        self.vars.get(key).cloned()
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone().into_std_path_buf())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        if cfg!(target_os = "macos") {
            let paths = PvPaths::for_home(&self.home);
            if !matches!(
                RuntimeLifecycleLock::acquire_exclusive(&paths),
                Err(StateError::CoordinationLockHeld { .. })
            ) {
                return Err(io::Error::other(
                    "initialization must hold lifecycle admission",
                ));
            }
        }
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

    fn stdin_is_terminal(&self) -> bool {
        self.interactive
    }

    fn stderr_is_terminal(&self) -> bool {
        self.interactive
    }

    fn prompt(&self, prompt: &Prompt<'_>) -> io::Result<Answer> {
        let PromptKind::Confirm { default } = prompt.kind else {
            return Err(io::Error::other("only confirmations are scripted"));
        };

        Ok(Answer::Confirmed(default))
    }

    fn exec(
        &self,
        program: &Path,
        args: &[String],
        env: &[(OsString, OsString)],
    ) -> io::Result<ExitCode> {
        if cfg!(target_os = "macos") {
            // PHP must not inherit the initialization lock for its lifetime.
            let paths = PvPaths::for_home(&self.home);
            let _exclusive =
                RuntimeLifecycleLock::acquire_exclusive(&paths).map_err(io::Error::other)?;
        }
        self.exec_calls.borrow_mut().push(ExecCall {
            program: program.to_path_buf(),
            args: args.to_vec(),
            env: exec_env_snapshot(env),
        });

        Ok(ExitCode::SUCCESS)
    }

    fn resource_http_client(&self) -> Option<&dyn ResourceHttpClient> {
        Some(&self.client)
    }

    fn target_platform(&self) -> resources::Result<TargetPlatform> {
        Ok(self.target_platform)
    }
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
        PortRequest::resource_port(spec.resource_name, track, port_name, port, port, port),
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
