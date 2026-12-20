#![cfg(windows)]

use anyhow::{Context, Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use resources::testing::{
    FixtureArtifact, TarEntry::File, archive_bytes, manifest_with_resources, single_track,
};
use resources::{
    ArtifactInstaller, ArtifactManifest, PhpExtensionLoadKind, PhpExtensionModule, ResourceAdapter,
    TargetPlatform, TrackName, php_runtime_environment,
};
use state::testing::initialized_home;

#[test]
#[ignore = "requires locally built Windows candidate archives in PV_WINDOWS_ARCHIVES"]
#[expect(
    clippy::disallowed_methods,
    reason = "explicitly selected local artifact inputs"
)]
fn install_native_archives() -> Result<()> {
    let directory = Utf8PathBuf::from(std::env::var("PV_WINDOWS_ARCHIVES")?);
    let platform = TargetPlatform::current()?;
    let mut installed = 0;
    for archive in state::fs::read_dir_paths(&directory)? {
        let Some(name) = archive
            .file_name()
            .and_then(|file| file.strip_suffix("-windows-amd64.tar.gz"))
        else {
            continue;
        };
        let (resource, track) = name.split_once('-').context("invalid candidate name")?;
        let (_directory, paths) = initialized_home()?;
        let adapter = ResourceAdapter::for_target(resource, platform)?;
        let fixture = FixtureArtifact::new(resource, "1.0.0-pv1", platform.as_str())
            .with_archive(fs_err::read(&archive)?);
        let manifest = ArtifactManifest::parse(&manifest_with_resources(&[single_track(
            resource,
            track,
            &[&fixture],
        )]))?;
        let track = TrackName::new(track)?;
        let selected = manifest.select_latest(adapter.resource_name(), &track, platform)?;
        let installer = ArtifactInstaller::new(paths.resources());
        let release = installer
            .install(&adapter, &track, selected.artifact, &archive)
            .with_context(|| format!("installing {archive}"))?;
        adapter.validate_installation(release.release_path())?;
        installed += 1;
    }
    ensure!(installed > 0, "no candidate archives in {directory}");
    Ok(())
}

#[test]
fn install_switch_and_repair_a_windows_track() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let platform = TargetPlatform::current()?;
    assert_eq!(platform.as_str(), "windows-amd64");
    let installer = ArtifactInstaller::new(paths.resources());
    let adapter = ResourceAdapter::for_target("php", platform)?;
    let track = TrackName::new("8.5")?;
    let archive = paths.downloads().join("php.tar.gz");
    let current = paths.resources().join("php/8.5/current/bin/php.exe");

    for (version, corrupt) in [
        ("8.5.6-pv1", false),
        ("8.5.7-pv1", true),
        ("8.5.7-pv1", false),
    ] {
        let bytes = archive_bytes([File("php/bin/php.exe", 0o755, version.as_bytes())])?;
        let artifact = FixtureArtifact::new("php", version, platform.as_str()).with_archive(bytes);
        let manifest = ArtifactManifest::parse(&manifest_with_resources(&[single_track(
            "php",
            "8.5",
            &[&artifact],
        )]))?;
        let selected = manifest.select_latest(adapter.resource_name(), &track, platform)?;
        fs_err::write(&archive, &artifact.bytes)?;
        let installed = installer.install(&adapter, &track, selected.artifact, &archive)?;
        assert_eq!(fs_err::read_to_string(&current)?, version);
        if corrupt {
            fs_err::remove_file(installed.release_path().join("bin/php.exe"))?;
        }
    }
    Ok(())
}

#[test]
fn composer_stays_portable_and_php_reads_both_configuration_directories() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let platform = TargetPlatform::current()?;
    let root = paths.resources().join("php/8.5/current");
    let composer = ResourceAdapter::for_target("composer", platform)?;
    assert_eq!(composer.executable_path(&root), root.join("composer.phar"));
    let modules = [PhpExtensionModule {
        name: "curl".into(),
        load_kind: PhpExtensionLoadKind::Extension,
        relative_path: "bin/ext/php_curl.dll".into(),
    }];
    let env = php_runtime_environment(&paths, "8.5", "8.5-curl", &root, &modules)?;
    let entries = env["PHP_INI_SCAN_DIR"]
        .split(';')
        .map(Utf8Path::new)
        .collect::<Vec<_>>();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0], paths.resources().join("php/8.5/etc/conf.d"));
    assert_eq!(
        fs_err::read_to_string(entries[1].join("50-pv-extensions.ini"))?,
        format!("extension={}\n", root.join("bin/ext/php_curl.dll"))
    );
    Ok(())
}
