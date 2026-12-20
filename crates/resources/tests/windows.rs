#![cfg(windows)]

use std::process::Command;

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
        if resource == "php" {
            let root = release.release_path();
            resources::ensure_php_track_defaults(&paths, track.as_str())?;
            let environment =
                php_runtime_environment(&paths, track.as_str(), track.as_str(), root, &[])?;
            let result = Command::new(adapter.executable_path(root))
                .envs(environment)
                .args(["-r", r#"
                    foreach (['curl','openssl','mbstring','exif','gd','pdo_mysql','pdo_pgsql','pdo_sqlite','zip','Zend OPcache'] as $ext) {
                        if (!extension_loaded($ext)) {fwrite(STDERR, $ext); exit(1);}
                    }
                    if (!is_file(ini_get('curl.cainfo'))) exit(2);
                    echo PHP_MAJOR_VERSION, '.', PHP_MINOR_VERSION;
                "#])
                .output()?;
            ensure!(
                result.status.success() && result.stderr.is_empty(),
                "{result:?}"
            );
            assert_eq!(String::from_utf8(result.stdout)?, track.as_str());
            let defaults = resources::php_track_defaults(&paths, track.as_str())?;
            state::fs::write_sensitive_file(
                &defaults.conf_dir.join("user.ini"),
                "curl.cainfo=\"C:/Team roots/approved.pem\"\n",
            )?;
            assert!(!resources::windows_php::has_openssl_ca(
                &paths,
                track.as_str()
            )?);
            let environment =
                php_runtime_environment(&paths, track.as_str(), track.as_str(), root, &[])?;
            let custom = Command::new(adapter.executable_path(root))
                .envs(environment)
                .args(["-r", "echo ini_get('curl.cainfo');"])
                .output()?;
            assert_eq!(
                String::from_utf8(custom.stdout)?,
                "C:/Team roots/approved.pem"
            );
            state::fs::write_sensitive_file(
                &defaults.conf_dir.join("openssl.ini"),
                "openssl.capath=C:/team\n",
            )?;
            assert!(resources::windows_php::has_openssl_ca(
                &paths,
                track.as_str()
            )?);
        }
        installed += 1;
    }
    ensure!(installed > 0, "no candidate archives in {directory}");
    Ok(())
}

#[test]
fn unreadable_trust_does_not_preserve_a_stale_ca() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let bundle = resources::windows_php::ca_bundle(&paths);
    state::fs::write_sensitive_file(&paths.config().join("php/public.pem"), "public roots")?;
    state::fs::write_sensitive_file(&bundle, "public roots\nold local CA")?;
    state::fs::write_sensitive_file(&paths.ca_certificate(), "damaged certificate")?;
    assert!(resources::windows_php::refresh_ca_bundle(&paths).is_err());
    assert_eq!(fs_err::read_to_string(bundle)?, "public roots");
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
    state::fs::write_sensitive_file(&root.join("bin/cacert.pem"), "public")?;
    let modules = [PhpExtensionModule {
        name: "soap".into(),
        load_kind: PhpExtensionLoadKind::Extension,
        relative_path: "bin/ext/php_soap.dll".into(),
    }];
    let env = php_runtime_environment(&paths, "8.5", "8.5-soap", &root, &modules)?;
    let lock = paths.config().join("php/ca.lock");
    let original = fs_err::metadata(&lock)?.permissions();
    let mut protected = original.clone();
    protected.set_readonly(true);
    fs_err::set_permissions(&lock, protected)?;
    let reused = php_runtime_environment(&paths, "8.5", "8.5-soap", &root, &modules);
    fs_err::set_permissions(&lock, original)?;
    assert_eq!(reused?, env);
    let entries = env["PHP_INI_SCAN_DIR"]
        .split(';')
        .map(Utf8Path::new)
        .collect::<Vec<_>>();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[1], paths.resources().join("php/8.5/etc/conf.d"));
    assert_eq!(
        fs_err::read_to_string(entries[2].join("50-pv-extensions.ini"))?,
        format!(
            "extension=\"{}/bin/ext/php_soap.dll\"\n",
            root.as_str().replace('\\', "/")
        )
    );
    Ok(())
}
