//! PHP and Composer launch the same PHP installations and share the same lock contract.
use camino::{Utf8Path, Utf8PathBuf};
use config::ProjectConfigFile;
pub(crate) use resources::testing::{
    manifest_resource, manifest_track, manifest_with_resources, single_track,
};
use resources::{TargetPlatform, testing::FixtureArtifact};
use serde_json::json;
use state::{Database, LinkProjectInput, ProjectMode, ProjectRecord, PvPaths};

pub(crate) use super::resource_cli::{
    ExecCall, TestEnvironment, prepare_existing_release, record_installed_artifact, release_path,
};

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
    let mut database = Database::open(&PvPaths::for_home(home))?;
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

pub(crate) fn runtime_fixture_artifact(
    resource_name: &str,
    version: &str,
    executable_path: &str,
    target_platform: TargetPlatform,
) -> FixtureArtifact {
    FixtureArtifact::new(
        resource_name,
        version,
        target_platform.as_str(),
        executable_path,
    )
}

pub(crate) fn composer_fixture_artifact(version: &str) -> FixtureArtifact {
    FixtureArtifact::new("composer", version, "any", "composer.phar")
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

pub(crate) fn record_installed_php(
    home: &Utf8Path,
    track: &str,
    version: &str,
) -> anyhow::Result<Utf8PathBuf> {
    let artifact = runtime_fixture_artifact("php", version, "bin/php", TargetPlatform::DarwinArm64);
    record_installed_artifact(home, track, &artifact)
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
    record_installed_artifact(home, track, &artifacts.php)?;
    record_installed_artifact(home, track, &artifacts.frankenphp)?;
    Ok(())
}
