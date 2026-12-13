//! PHP and Composer launch the same PHP installations and share the same lock contract.
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use cli::{Answer, Environment, Prompt, PromptKind};
use config::ProjectConfigFile;
use resources::{ResourceHttpClient, TargetPlatform};
use serde_json::{Value, json};
use state::{
    Database, LinkProjectInput, ProjectMode, ProjectRecord, PvPaths, RuntimeLifecycleLock,
    StateError, fs,
};

use super::resource_cli::{MANIFEST_URL, ScriptedClient, pv_paths};

#[derive(Debug)]
pub(crate) struct TestEnvironment {
    home: PathBuf,
    current_dir: PathBuf,
    vars: BTreeMap<String, OsString>,
    client: ScriptedClient,
    pub(crate) target_platform: Option<TargetPlatform>,
    exec_calls: RefCell<Vec<ExecCall>>,
    pub(crate) terminal_width: Cell<Option<usize>>,
}

impl TestEnvironment {
    pub(crate) fn new(home: &Utf8Path, current_dir: &Utf8Path, client: ScriptedClient) -> Self {
        Self {
            home: home.as_std_path().to_path_buf(),
            current_dir: current_dir.as_std_path().to_path_buf(),
            vars: BTreeMap::new(),
            client,
            target_platform: Some(TargetPlatform::DarwinArm64),
            exec_calls: RefCell::new(Vec::new()),
            terminal_width: Cell::new(None),
        }
    }

    pub(crate) fn with_terminal(self) -> Self {
        self.terminal_width.set(Some(100));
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
    fn inspect_low_ports(&self) -> Result<platform::LowPortInspection, platform::PlatformError> {
        Err(platform::PlatformError::PrivilegedHelperUnavailable)
    }

    fn var_os(&self, key: &str) -> Option<OsString> {
        self.vars.get(key).cloned()
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        if cfg!(target_os = "macos") {
            let paths = PvPaths::for_home(
                Utf8Path::from_path(&self.home)
                    .ok_or_else(|| io::Error::other("fixture home is not UTF-8"))?,
            );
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
        self.terminal_width.get().is_some()
    }

    fn terminal_width(&self) -> Option<usize> {
        self.terminal_width.get()
    }

    fn stdin_is_terminal(&self) -> bool {
        self.terminal_width.get().is_some()
    }

    fn stderr_is_terminal(&self) -> bool {
        self.terminal_width.get().is_some()
    }

    fn prompt(&self, prompt: &Prompt<'_>) -> io::Result<Answer> {
        let PromptKind::Confirm { default } = prompt.kind else {
            return Err(io::Error::other("only confirmations are scripted"));
        };

        Ok(Answer::Confirmed(default))
    }

    fn open_url(&self, _url: &str) -> io::Result<()> {
        Ok(())
    }

    fn exec(&self, program: &Path, args: &[String]) -> io::Result<ExitCode> {
        self.exec_with_env(program, args, &[])
    }

    fn exec_with_env(
        &self,
        program: &Path,
        args: &[String],
        env: &[(OsString, OsString)],
    ) -> io::Result<ExitCode> {
        if cfg!(target_os = "macos") {
            // PHP must not inherit the initialization lock for its lifetime.
            let paths = PvPaths::for_home(
                Utf8Path::from_path(&self.home)
                    .ok_or_else(|| io::Error::other("fixture home is not UTF-8"))?,
            );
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

    fn artifact_manifest_url(&self) -> Option<String> {
        Some(MANIFEST_URL.to_string())
    }

    fn resource_http_client(&self) -> Option<&dyn ResourceHttpClient> {
        Some(&self.client)
    }

    fn target_platform(&self) -> Option<TargetPlatform> {
        self.target_platform
    }
}

pub(crate) fn register_project(
    home: &Utf8Path,
    project: &Utf8Path,
    primary_hostname: &str,
) -> anyhow::Result<ProjectRecord> {
    register_project_with_mode(home, project, primary_hostname, ProjectMode::Served)
}

pub(crate) fn register_project_with_mode(
    home: &Utf8Path,
    project: &Utf8Path,
    primary_hostname: &str,
    mode: ProjectMode,
) -> anyhow::Result<ProjectRecord> {
    let config_file = ProjectConfigFile::read_from_root(project)?;
    let project_path = config_file
        .path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Project config path has no parent"))?
        .to_path_buf();
    let mut database = Database::open(&pv_paths(home))?;
    let result = database.link_project_with_mode(
        LinkProjectInput {
            path: project_path,
            original_path: project.to_path_buf(),
            primary_hostname: primary_hostname.to_string(),
            config_path: config_file.path,
            desired_php_track: None,
        },
        mode,
    )?;

    Ok(result.project)
}

#[derive(Debug)]
pub(crate) struct PhpPairArtifacts {
    pub(crate) php: FixtureArtifact,
    pub(crate) frankenphp: FixtureArtifact,
}

pub(crate) fn php_pair_artifacts(version: &str) -> PhpPairArtifacts {
    php_pair_artifacts_for_platform(version, TargetPlatform::DarwinArm64)
}

pub(crate) fn php_pair_artifacts_for_platform(
    version: &str,
    target_platform: TargetPlatform,
) -> PhpPairArtifacts {
    PhpPairArtifacts {
        php: runtime_fixture_artifact("php", version, "bin/php", target_platform),
        frankenphp: runtime_fixture_artifact(
            "frankenphp",
            version,
            "bin/frankenphp",
            target_platform,
        ),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FixtureArtifact {
    resource_name: String,
    version: String,
    platform: String,
    executable_path: String,
    revoked_reason: Option<String>,
}

pub(crate) fn runtime_fixture_artifact(
    resource_name: &str,
    version: &str,
    executable_path: &str,
    target_platform: TargetPlatform,
) -> FixtureArtifact {
    FixtureArtifact {
        resource_name: resource_name.to_string(),
        version: version.to_string(),
        platform: target_platform.as_str().to_string(),
        executable_path: executable_path.to_string(),
        revoked_reason: None,
    }
}

pub(crate) fn revoked_artifact(mut artifact: FixtureArtifact, reason: &str) -> FixtureArtifact {
    artifact.revoked_reason = Some(reason.to_string());
    artifact
}

pub(crate) fn composer_fixture_artifact(version: &str) -> FixtureArtifact {
    FixtureArtifact {
        resource_name: "composer".to_string(),
        version: version.to_string(),
        platform: "any".to_string(),
        executable_path: "composer.phar".to_string(),
        revoked_reason: None,
    }
}

pub(crate) fn prepare_existing_php_pair_releases(
    home: &Utf8Path,
    track: &str,
    artifacts: &PhpPairArtifacts,
) -> anyhow::Result<()> {
    prepare_existing_release(home, track, &artifacts.php)?;
    prepare_existing_release(home, track, &artifacts.frankenphp)?;

    Ok(())
}

pub(crate) fn prepare_existing_release(
    home: &Utf8Path,
    track: &str,
    artifact: &FixtureArtifact,
) -> anyhow::Result<()> {
    let executable = release_path(home, track, artifact).join(&artifact.executable_path);
    pv_fake::write_fixture(&executable, "fixture executable\n")
}

pub(crate) fn record_installed_php(
    home: &Utf8Path,
    track: &str,
    version: &str,
) -> anyhow::Result<Utf8PathBuf> {
    let artifact = runtime_fixture_artifact("php", version, "bin/php", TargetPlatform::DarwinArm64);
    record_installed_artifact(home, track, &artifact)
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

pub(crate) fn record_installed_php_with_extensions(
    home: &Utf8Path,
    track: &str,
    version: &str,
    extensions: &[&str],
) -> anyhow::Result<Utf8PathBuf> {
    let artifacts = php_pair_artifacts(version);
    record_installed_php_pair(home, track, &artifacts)?;
    let standalone = release_path(home, track, &artifacts.php);
    let serving = release_path(home, track, &artifacts.frankenphp);
    write_extension_catalog(&standalone, extensions)?;
    write_extension_catalog(&serving, extensions)?;

    Ok(standalone)
}

pub(crate) fn write_extension_catalog(
    release: &Utf8Path,
    extensions: &[&str],
) -> anyhow::Result<()> {
    let mut metadata = Vec::new();
    for extension in extensions {
        let path = format!("lib/php/extensions/{extension}.so");
        let load_kind = if *extension == "xdebug" {
            "zend_extension"
        } else {
            "extension"
        };
        pv_fake::write_fixture(&release.join(&path), "")?;
        metadata.push(json!({"name": extension, "load_kind": load_kind, "path": path}));
    }
    pv_fake::write_fixture(
        &release.join("share/pv/php-extensions.json"),
        &serde_json::to_string(&metadata)?,
    )?;
    Ok(())
}

pub(crate) fn record_installed_php_pair(
    home: &Utf8Path,
    track: &str,
    artifacts: &PhpPairArtifacts,
) -> anyhow::Result<()> {
    prepare_existing_php_pair_releases(home, track, artifacts)?;
    let php_release = release_path(home, track, &artifacts.php);
    point_current_release(home, track, &artifacts.php)?;
    let frankenphp_release = release_path(home, track, &artifacts.frankenphp);
    point_current_release(home, track, &artifacts.frankenphp)?;
    let mut database = Database::open(&pv_paths(home))?;
    database.record_managed_resource_track_installed(
        "php",
        track,
        &artifacts.php.version,
        &php_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        track,
        &artifacts.frankenphp.version,
        &frankenphp_release,
    )?;

    Ok(())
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

pub(crate) fn manifest_with_resources(resources: &[Value]) -> String {
    json!({
        "schema_version": 1,
        "minimum_pv_version": "0.1.0",
        "resources": resources,
    })
    .to_string()
}

pub(crate) fn manifest_resource(name: &str, default_track: &str, tracks: Vec<Value>) -> Value {
    json!({"name": name, "default_track": default_track, "tracks": tracks})
}

pub(crate) fn manifest_track(name: &str, artifacts: &[&FixtureArtifact]) -> Value {
    let artifacts = artifacts.iter().map(|artifact| {
        let mut entry = json!({
            "artifact_version": artifact.version,
            "upstream_version": artifact.version.trim_end_matches("-pv1"),
            "pv_build_revision": "1",
            "platform": artifact.platform,
            "url": format!("https://artifacts.example.test/{}-{}-{}.tar.gz", artifact.resource_name, artifact.version, artifact.platform),
            "sha256": "0".repeat(64),
            "size": 0,
            "published_at": published_at_for(&artifact.version),
        });
        if let Some(reason) = &artifact.revoked_reason {
            entry["revoked"] = json!(true);
            entry["revocation_reason"] = json!(reason);
        }
        entry
    }).collect::<Vec<_>>();
    json!({"name": name, "artifacts": artifacts})
}

fn published_at_for(version: &str) -> &'static str {
    match version {
        "2.8.0-pv1" => "2026-05-26T16:30:00Z",
        "2.8.1-pv1" => "2026-05-27T16:30:00Z",
        "8.3.24-pv1" => "2026-05-27T12:30:00Z",
        "8.4.7-pv1" => "2026-05-25T13:30:00Z",
        "8.4.8-pv1" => "2026-05-26T13:30:00Z",
        "8.4.9-pv1" => "2026-05-27T13:30:00Z",
        _ => "2026-05-26T13:30:00Z",
    }
}

pub(crate) fn with_tempdir_filters(
    root: &Utf8Path,
    assertions: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut settings = insta::Settings::clone_current();
    settings.add_filter(root.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.bind(assertions)
}
