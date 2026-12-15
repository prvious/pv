use std::os::unix::fs::PermissionsExt;

use anyhow::Result;
use camino::Utf8Path;
use camino_tempfile::tempdir;

use insta::assert_debug_snapshot;
use resources::testing::{
    FixtureArtifact,
    TarEntry::{self, Fifo, File, Link, UncheckedPath},
    archive_bytes, manifest_with_resources, single_track,
};
use resources::{
    ArtifactInstall, ArtifactInstaller, ArtifactManifest, ResourcesError, TargetPlatform,
    TrackName, redis_adapter,
};
use tar::EntryType;

fn install_archive(
    root: &Utf8Path,
    version: &str,
    archive: &Utf8Path,
) -> resources::Result<ArtifactInstall> {
    let adapter = redis_adapter()?;
    let track = TrackName::new("7.2")?;
    let artifact = FixtureArtifact::new("redis", version, "darwin-arm64", "bin/redis-server");
    let manifest = ArtifactManifest::parse(&manifest_with_resources(&[single_track(
        "redis",
        "7.2",
        &[&artifact],
    )]))?;
    let selected = manifest.select_latest(
        adapter.resource_name(),
        &track,
        TargetPlatform::new("darwin-arm64")?,
    )?;
    ArtifactInstaller::new(root.join("resources")).install(
        &adapter,
        &track,
        selected.artifact(),
        archive,
    )
}

fn install_redis(root: &Utf8Path, version: &str) -> Result<ArtifactInstall> {
    let archive = root.join(format!("{version}.tar.gz"));
    let path = format!("redis-{version}/bin/redis-server");
    fs_err::write(
        &archive,
        archive_bytes([File(&path, 0o755, b"redis executable")])?,
    )?;
    Ok(install_archive(root, version, &archive)?)
}

#[test]
fn artifact_installer_replaces_corrupt_existing_release_from_archive() -> Result<()> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let first_install = install_redis(root, "7.2.5-pv1")?;
    let original = install_summary(&first_install, root)?;
    let required_path = first_install.release_path().join("bin/redis-server");
    fs_err::remove_file(&required_path)?;
    let reinstalled = install_redis(root, "7.2.5-pv1")?;
    assert_eq!(install_summary(&reinstalled, root)?, original);
    assert_debug_snapshot!((
        install_summary(&reinstalled, tempdir.path())?,
        required_path.exists(),
        reinstalled
            .release_path()
            .parent()
            .map(sorted_file_names)
            .transpose()?,
    ));

    Ok(())
}

#[test]
fn artifact_installer_keeps_current_release_when_new_archive_fails_validation() -> Result<()> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let first_install = install_redis(root, "7.2.5-pv1")?;
    let broken = root.join("redis-7.2.6.tar.gz");
    fs_err::write(
        &broken,
        archive_bytes([File(
            "redis-7.2.6-pv1/README.md",
            0o755,
            b"missing redis-server",
        )])?,
    )?;
    let failed_install = install_archive(root, "7.2.6-pv1", &broken);
    assert_debug_snapshot!((
        failed_install,
        read_link(&first_install.current_path())?,
        first_install.release_path().exists(),
        first_install
            .release_path()
            .parent()
            .map(sorted_file_names)
            .transpose()?,
    ));

    Ok(())
}

#[test]
fn artifact_installer_retains_current_and_previous_releases() -> Result<()> {
    let tempdir = tempdir()?;
    for version in ["7.2.5-pv1", "7.2.6-pv1", "7.2.7-pv1"] {
        install_redis(tempdir.path(), version)?;
    }

    let releases_dir = tempdir.path().join("resources/redis/7.2/releases");
    let current_path = tempdir.path().join("resources/redis/7.2/current");

    assert_eq!(
        sorted_file_names(&releases_dir)?,
        vec!["7.2.6-pv1", "7.2.7-pv1"]
    );
    assert_eq!(read_link(&current_path)?, "releases/7.2.7-pv1");

    Ok(())
}

#[test]
fn artifact_installer_rejects_unsafe_entries_and_invalid_roots() -> Result<()> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let outside = root.join("outside");
    fs_err::create_dir_all(&outside)?;
    let archive = root.join("redis.tar.gz");
    let reject = |case: &str, entries: Vec<TarEntry<'_>>| -> Result<()> {
        fs_err::write(&archive, archive_bytes(entries)?)?;
        let result = install_archive(root, "7.2.5-pv1", &archive);
        assert!(
            matches!(result, Err(ResourcesError::InvalidArtifactArchive { .. })),
            "{case}: {result:?}"
        );
        assert!(!outside.join("redis-server").exists(), "{case}");
        assert!(
            !root.join("resources/redis/7.2/current").is_symlink(),
            "{case}"
        );
        Ok(())
    };
    let executable = |name| File(name, 0o755, b"redis executable");
    let server = "redis-7.2.5-pv1/bin/redis-server";
    reject(
        "symlink",
        vec![
            Link(EntryType::Symlink, "redis-7.2.5-pv1/bin", outside.as_str()),
            executable(server),
        ],
    )?;
    reject(
        "hardlink",
        vec![Link(
            EntryType::Link,
            "redis-7.2.6-pv1/bin/redis-server",
            "target",
        )],
    )?;
    reject("fifo", vec![Fifo("redis-7.2.7-pv1/pipe")])?;
    let absolute = outside.join("redis-server");
    for path in [
        "redis-7.2.5-pv1/../../outside/redis-server",
        absolute.as_str(),
    ] {
        reject(path, vec![UncheckedPath(path, 0o755, b"redis executable")])?;
    }
    reject("empty", vec![])?;
    reject("single-top-level-file", vec![executable("redis-server")])?;
    reject(
        "multi-root",
        vec![
            executable(server),
            executable("redis-7.2.5-pv1-extra/bin/redis-server"),
        ],
    )?;

    Ok(())
}

#[test]
fn artifact_installer_keeps_current_release_when_pruning_fails() -> Result<()> {
    let tempdir = tempdir()?;
    let first = install_redis(tempdir.path(), "7.2.5-pv1")?;
    let releases_dir = tempdir.path().join("resources/redis/7.2/releases");
    let stale_locked_dir = releases_dir.join("7.2.4-pv1/locked");
    fs_err::create_dir_all(&stale_locked_dir)?;
    fs_err::write(stale_locked_dir.join("file"), b"locked")?;
    set_dir_mode(&stale_locked_dir, 0o500)?;

    let result = install_redis(tempdir.path(), "7.2.6-pv1");
    assert!(matches!(
        result.unwrap_err().downcast_ref::<ResourcesError>(),
        Some(ResourcesError::Filesystem { .. })
    ));
    assert_eq!(read_link(&first.current_path())?, "releases/7.2.5-pv1");
    set_dir_mode(&stale_locked_dir, 0o700)?;

    Ok(())
}

#[test]
fn artifact_installer_rejects_malformed_current_pointer_before_pruning() -> Result<()> {
    let tempdir = tempdir()?;
    let first = install_redis(tempdir.path(), "7.2.5-pv1")?;
    let track_dir = tempdir.path().join("resources/redis/7.2");
    let current_path = first.current_path();
    fs_err::remove_file(&current_path)?;
    fs_err::os::unix::fs::symlink("../outside-current", &current_path)?;
    let error = install_redis(tempdir.path(), "7.2.6-pv1").unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ResourcesError>(),
        Some(ResourcesError::InvalidArtifactLayout { .. })
    ));
    assert_eq!(
        sorted_file_names(&track_dir.join("releases"))?,
        vec!["7.2.5-pv1"]
    );
    assert_eq!(read_link(&current_path)?, "../outside-current");

    Ok(())
}

fn install_summary(install: &ArtifactInstall, root: &Utf8Path) -> Result<(String, String, String)> {
    Ok((
        relative_path(root, install.release_path())?,
        relative_path(root, &install.current_path())?,
        read_link(&install.current_path())?,
    ))
}

fn relative_path(root: &Utf8Path, path: &Utf8Path) -> Result<String> {
    Ok(path.strip_prefix(root)?.to_string())
}

fn sorted_file_names(path: &Utf8Path) -> Result<Vec<String>> {
    let mut file_names = path
        .read_dir_utf8()?
        .map(|entry| {
            entry
                .map(|entry| entry.file_name().to_string())
                .map_err(anyhow::Error::from)
        })
        .collect::<Result<Vec<_>>>()?;
    file_names.sort();

    Ok(file_names)
}

fn set_dir_mode(path: &Utf8Path, mode: u32) -> Result<()> {
    fs_err::set_permissions(path, std::fs::Permissions::from_mode(mode))?;

    Ok(())
}

fn read_link(path: &Utf8Path) -> Result<String> {
    Ok(fs_err::read_link(path)?.to_string_lossy().into_owned())
}
