use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{ErrorKind, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use flate2::Compression;
use flate2::write::GzEncoder;
use insta::assert_debug_snapshot;
use resources::{
    ArtifactDownloader, ArtifactManifest, ArtifactManifestCache, ArtifactManifestSource,
    ArtifactVersion, DownloadProgress, DownloadProgressEvent, ManagedResourceCommandError,
    ManagedResourceCommands, ManagedResourceInstall, ManagedResourceRemovalIntent,
    ManagedResourceTrack, ManagedResourceUninstallOptions, ManagedResourceUpdate,
    ManagedResourceUpdateCheck, ManagedResourceUpdateCheckTrack, ManagedResourceUpdateStatus,
    NoDownloadProgress, PHP_TRACK_DEFAULT_INI, ResourceAdapter, ResourceHttpClient, ResourceName,
    ResourceOperation, ResourceOperationEvent, ResourceOperationOutcome, ResourcesError,
    TargetPlatform, TrackName, TrackSelector, composer_adapter, frankenphp_adapter, php_adapter,
    php_track_defaults,
};
use sha2::{Digest, Sha256};
use state::{Database, ManagedResourceTrackRecord, PvPaths, fs};
use tar::{Builder, Header};

#[test]
fn managed_resource_commands_install_update_list_and_uninstall_fake_adapter() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let first_artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let second_artifact = fixture_artifact("7.2.6-pv1", "second")?;
    let first_manifest = manifest_with_artifacts(&[&first_artifact]);
    let second_manifest = manifest_with_artifacts(&[&first_artifact, &second_artifact]);
    let client = ScriptedClient::new()
        .with_text(&first_manifest)
        .with_bytes(first_artifact.bytes())
        .with_text(&second_manifest)
        .with_bytes(second_artifact.bytes());

    let installed = commands.install(&adapter, TrackSelector::Latest, &client)?;
    let updated = commands.update(&adapter, &client)?;
    let listed_after_update = commands.list(Some(adapter.resource_name()))?;
    let removal_intent = commands.uninstall(
        adapter.resource_name(),
        updated.installs()[0].track(),
        ManagedResourceUninstallOptions::default(),
    )?;
    let listed_after_uninstall = commands.list(Some(adapter.resource_name()))?;
    let state_after_uninstall = raw_track_records_summary(&paths, tempdir.path())?;

    assert_debug_snapshot!((
        install_summary(&installed, tempdir.path())?,
        update_summary(&updated, tempdir.path())?,
        track_records_summary(&listed_after_update, tempdir.path())?,
        removal_intent_summary(&removal_intent),
        track_records_summary(&listed_after_uninstall, tempdir.path())?,
        state_after_uninstall,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_install_redis_when_php_has_an_unknown_load_kind() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let target = TargetPlatform::DarwinArm64;
    let commands = ManagedResourceCommands::new(paths, MANIFEST_URL, target);
    let redis = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let redis_artifact = fixture_artifact("7.2.5-pv1", "redis")?;
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let manifest = manifest_with_resources(&[
        manifest_resource("php", "8.4", vec![manifest_track("8.4", vec![&php_artifact])]),
        manifest_resource("redis", "7.2", vec![manifest_track("7.2", vec![&redis_artifact])]),
    ])
    .replacen(
        r#""artifact_version": "8.4.8-pv1","#,
        r#""artifact_version": "8.4.8-pv1",
            "php_extensions": [{"name": "redis", "load_kind": "future_extension", "path": "lib/redis.so"}],"#,
        1,
    );
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(redis_artifact.bytes());

    let installed = commands.install(&redis, TrackSelector::Latest, &client)?;
    assert_eq!(installed.artifact_version().as_str(), "7.2.5-pv1");

    let parsed = ArtifactManifest::parse(&manifest)?;
    assert!(matches!(
        parsed.select_latest(&ResourceName::new("php")?, &TrackName::new("8.4")?, target),
        Err(ResourcesError::NoInstallableArtifact { .. })
    ));
    assert_debug_snapshot!(parsed.warnings());
    assert!(matches!(
        ArtifactManifest::parse_strict(&manifest),
        Err(ResourcesError::InvalidManifest { .. })
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_report_download_progress() -> Result<()> {
    let tempdir = tempdir()?;
    let commands_in = |home: &str| {
        ManagedResourceCommands::new(
            PvPaths::for_home(tempdir.path().join(home)),
            MANIFEST_URL,
            TargetPlatform::DarwinArm64,
        )
    };
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let first_artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let second_artifact = fixture_artifact("7.2.6-pv1", "second")?;
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;

    let install_progress = RecordingDownloadProgress::default();
    let install_client = ScriptedClient::new()
        .with_text(&manifest_with_artifacts(&[&first_artifact]))
        .with_bytes(first_artifact.bytes());
    commands_in("install").install_with_progress(
        &adapter,
        TrackSelector::Latest,
        &install_client,
        &install_progress,
    )?;

    let update_progress = RecordingDownloadProgress::default();
    let update_commands = commands_in("update");
    let update_client = ScriptedClient::new()
        .with_text(&manifest_with_artifacts(&[&first_artifact]))
        .with_bytes(first_artifact.bytes())
        .with_text(&manifest_with_artifacts(&[
            &first_artifact,
            &second_artifact,
        ]))
        .with_bytes(second_artifact.bytes());
    update_commands.install(&adapter, TrackSelector::Latest, &update_client)?;
    update_commands.update_with_progress(&adapter, &update_client, &update_progress)?;

    let php_pair_progress = RecordingDownloadProgress::default();
    let php_pair_client = ScriptedClient::new()
        .with_text(&manifest_with_resources(&[
            manifest_resource(
                "php",
                "8.4",
                vec![manifest_track("8.4", vec![&php_artifact])],
            ),
            manifest_resource(
                "frankenphp",
                "8.4",
                vec![manifest_track("8.4", vec![&frankenphp_artifact])],
            ),
        ]))
        .with_bytes(php_artifact.bytes())
        .with_bytes(frankenphp_artifact.bytes());
    commands_in("php-pair").install_php_pair_with_progress(
        TrackSelector::Latest,
        &php_pair_client,
        &php_pair_progress,
    )?;

    assert_debug_snapshot!([
        ("install", install_progress.events()),
        ("update", update_progress.events()),
        ("php_pair", php_pair_progress.events()),
    ]);

    Ok(())
}

#[test]
fn managed_resource_commands_install_uses_prefetched_download_snapshot_without_rehashing()
-> Result<()> {
    let tempdir = tempdir()?;
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let artifact = fixture_artifact("7.2.5-pv1", "original")?;
    let replacement = fixture_artifact("7.2.5-pv1", "replacement")?;
    let manifest = manifest_with_artifacts(&[&artifact]);

    for (home, from_cache, symlinked) in [
        ("fresh", false, false),
        ("cached", true, false),
        #[cfg(unix)]
        ("symlinked", false, true),
    ] {
        let paths = PvPaths::for_home(tempdir.path().join(home));
        let commands =
            ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
        let client = ScriptedClient::new()
            .with_text(&manifest)
            .with_bytes(artifact.bytes());
        let snapshot = commands.manifest_snapshot_with_progress(&client, &NoDownloadProgress)?;
        let resolved =
            commands.resolve_install_artifact(&adapter, TrackName::new("7.2")?, &snapshot)?;
        let downloader = ArtifactDownloader::new(paths.downloads());
        let mut download = downloader.download(resolved.artifact(), &client)?;
        if from_cache {
            download = downloader.download(resolved.artifact(), &client)?;
        }
        assert_eq!(download.is_from_cache(), from_cache);
        write_fixture_bytes(download.path(), replacement.bytes())?;
        if symlinked {
            let target = tempdir.path().join("redirected");
            fs::rename(paths.downloads(), &target)?;
            fs::symlink_file(&target, paths.downloads())?;
        }

        let install = commands.install_resolved_artifact_with_progress(
            &adapter,
            resolved,
            Some(&download),
            &NoDownloadProgress,
        )?;
        let installed_content =
            fs::read_to_string(&install.current_artifact_path().join("bin/pv-fake-resource"))?;

        assert_eq!(installed_content, "fake resource original", "{home}");
        assert_eq!(install.downloaded_from_cache(), from_cache);
        assert_eq!(client.byte_request_count(), 1);
        assert_eq!(fs::path_entry_exists(download.path())?, symlinked);
    }

    Ok(())
}

#[test]
fn failed_prefetched_install_does_not_record_desired_state() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/missing"])?;
    let artifact = fixture_artifact("7.2.5-pv1", "invalid")?;
    let client = ScriptedClient::new()
        .with_text(&manifest_with_artifacts(&[&artifact]))
        .with_bytes(artifact.bytes());
    let snapshot = commands.manifest_snapshot_with_progress(&client, &NoDownloadProgress)?;
    let resolved =
        commands.resolve_install_artifact(&adapter, TrackName::new("7.2")?, &snapshot)?;
    let download =
        ArtifactDownloader::new(paths.downloads()).download(resolved.artifact(), &client)?;

    let result = commands.install_resolved_artifact_with_progress(
        &adapter,
        resolved,
        Some(&download),
        &NoDownloadProgress,
    );

    assert!(matches!(
        result,
        Err(ManagedResourceCommandError::Resources(
            ResourcesError::InvalidArtifactLayout { .. }
        ))
    ));
    assert!(raw_track_records_summary(&paths, tempdir.path())?.is_empty());
    assert!(fs::path_entry_exists(download.path())?);

    Ok(())
}

#[test]
fn managed_resource_commands_install_rolls_back_artifact_when_installed_state_write_fails()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("caddy", &["bin/pv-fake-resource"])?;
    let artifact = fixture_artifact("2.10.2-pv1", "caddy")?;
    let manifest = manifest_with_resources(&[manifest_resource(
        "caddy",
        "2",
        vec![manifest_track("2", vec![&artifact])],
    )]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(artifact.bytes())
        .with_text(&manifest);
    let mut database = Database::open(&paths)?;
    state::testing::transaction(&mut database, |transaction| {
        transaction.execute_batch(
            "CREATE TRIGGER fail_caddy_installed_state
            BEFORE UPDATE OF installed_version ON managed_resource_tracks
            WHEN NEW.resource_name = 'caddy'
            AND NEW.track = '2'
            AND NEW.installed_version IS NOT NULL
            BEGIN
                SELECT RAISE(ABORT, 'forced installed-state failure');
            END;",
        )?;

        Ok(())
    })?;
    drop(database);

    let result = commands.install(&adapter, TrackSelector::Latest, &client);

    assert!(matches!(
        result,
        Err(ManagedResourceCommandError::State(
            state::StateError::Sqlite(_)
        ))
    ));
    assert!(!path_exists(&release_path(
        &paths,
        "caddy",
        "2",
        artifact.version.as_str(),
    ))?);
    assert_eq!(symlink_target(&current_path(&paths, "caddy", "2"))?, None);

    let mut database = Database::open(&paths)?;
    state::testing::transaction(&mut database, |transaction| {
        transaction.execute_batch("DROP TRIGGER fail_caddy_installed_state")?;
        Ok(())
    })?;
    let retried = commands.install(&adapter, TrackSelector::Latest, &client)?;
    assert!(retried.downloaded_from_cache());
    assert_eq!(client.byte_request_count(), 1);
    assert_eq!(
        fs::read_dir_paths(paths.downloads())?,
        [paths.downloads().join("manifest.json")]
    );

    Ok(())
}

#[test]
fn managed_resource_commands_keep_installed_state_when_update_validation_fails() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let first_artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let broken_artifact = fixture_artifact_with_entries("7.2.6-pv1", &[("README.md", "broken")])?;
    let first_manifest = manifest_with_artifacts(&[&first_artifact]);
    let broken_manifest = manifest_with_artifacts(&[&first_artifact, &broken_artifact]);
    let client = ScriptedClient::new()
        .with_text(&first_manifest)
        .with_bytes(first_artifact.bytes())
        .with_text(&broken_manifest)
        .with_bytes(broken_artifact.bytes());

    let installed = commands.install(&adapter, TrackSelector::Latest, &client)?;
    let failed_update = commands.update(&adapter, &client);
    let listed_after_failure = commands.list(Some(adapter.resource_name()))?;

    assert_debug_snapshot!((
        install_summary(&installed, tempdir.path())?,
        failed_update,
        track_records_summary(&listed_after_failure, tempdir.path())?,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_reject_update_when_current_pointer_is_missing() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let first_artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let second_artifact = fixture_artifact("8.0.1-pv1", "8.0")?;
    let first_manifest = manifest_with_artifacts(&[&first_artifact]);
    let second_manifest = manifest_with_resources(&[manifest_resource(
        "redis",
        "8.0",
        vec![manifest_track("8.0", vec![&second_artifact])],
    )]);
    let client = ScriptedClient::new()
        .with_text(&first_manifest)
        .with_bytes(first_artifact.bytes())
        .with_text(&second_manifest)
        .with_text(&second_manifest)
        .with_bytes(second_artifact.bytes());
    let installed = commands.install(&adapter, TrackSelector::Latest, &client)?;
    let current_path = installed
        .current_artifact_path()
        .parent()
        .and_then(Utf8Path::parent)
        .ok_or_else(|| anyhow::anyhow!("missing installed track directory"))?
        .join("current");
    fs::delete_file(&current_path)?;

    let checked = commands.check_updates(&client)?;
    assert_debug_snapshot!(managed_resource_update_check_summary(
        &checked,
        tempdir.path()
    )?);
    let failed_update = commands.update(&adapter, &client);
    let snapshot = commands.manifest_snapshot_with_progress(&client, &NoDownloadProgress)?;
    let download_client = CountingBytesClient::new(second_artifact.bytes());
    let failed_prefetched_update = commands
        .update_all_installed_from_manifest_prefetched_with_progress(
            &[&adapter],
            &snapshot,
            &download_client,
            &NoDownloadProgress,
        );
    let listed_after_failure = commands.list(Some(adapter.resource_name()))?;

    for result in [failed_update, failed_prefetched_update] {
        assert!(
            matches!(
                &result,
                Err(ManagedResourceCommandError::Resources(
                    ResourcesError::InvalidArtifactLayout { resource, .. }
                )) if resource == "redis"
            ),
            "{result:?}"
        );
    }
    assert!(fs::path_entry_exists(installed.current_artifact_path())?);
    assert_eq!(client.byte_request_count(), 1);
    assert_eq!(download_client.request_count(), 0);
    assert_eq!(listed_after_failure.len(), 1);
    assert_eq!(
        listed_after_failure[0].installed_version().as_str(),
        "7.2.5-pv1"
    );

    Ok(())
}

#[test]
fn managed_resource_commands_report_revoked_latest_fallback() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let fallback_artifact = fixture_artifact("7.2.6-pv1", "fallback")?;
    let revoked_artifact = revoked_fixture_artifact("7.2.7-pv1", "revoked", "bad package")?;
    let manifest = manifest_with_artifacts(&[&fallback_artifact, &revoked_artifact]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(fallback_artifact.bytes());
    let snapshot = commands.manifest_snapshot_with_progress(&client, &NoDownloadProgress)?;
    let resolved =
        commands.resolve_install_artifact(&adapter, TrackName::new("7.2")?, &snapshot)?;
    let download =
        ArtifactDownloader::new(paths.downloads()).download(resolved.artifact(), &client)?;
    let installed = commands.install_resolved_artifact_with_progress(
        &adapter,
        resolved,
        Some(&download),
        &NoDownloadProgress,
    )?;

    assert_debug_snapshot!(install_summary(&installed, tempdir.path())?);

    Ok(())
}

#[test]
fn managed_resource_commands_update_all_installed_tracks_from_one_manifest_refresh() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let first_72_artifact = fixture_artifact("7.2.5-pv1", "7.2 first")?;
    let second_72_artifact = fixture_artifact("7.2.6-pv1", "7.2 second")?;
    let first_80_artifact = fixture_artifact("8.0.1-pv1", "8.0 first")?;
    let second_80_artifact = fixture_artifact("8.0.2-pv1", "8.0 second")?;
    let initial_manifest = manifest_with_tracks(&[
        ("7.2", &[&first_72_artifact]),
        ("8.0", &[&first_80_artifact]),
    ]);
    let updated_manifest = manifest_with_tracks(&[
        ("7.2", &[&first_72_artifact, &second_72_artifact]),
        ("8.0", &[&first_80_artifact, &second_80_artifact]),
    ]);
    let client = ScriptedClient::new()
        .with_text(&initial_manifest)
        .with_bytes(first_72_artifact.bytes())
        .with_text(&initial_manifest)
        .with_bytes(first_80_artifact.bytes())
        .with_text(&updated_manifest)
        .with_bytes(second_72_artifact.bytes())
        .with_bytes(second_80_artifact.bytes());

    commands.install(&adapter, TrackSelector::Latest, &client)?;
    commands.install(
        &adapter,
        TrackSelector::Track(TrackName::new("8.0")?),
        &client,
    )?;
    let updated = commands.update(&adapter, &client)?;
    let listed_after_update = commands.list(Some(adapter.resource_name()))?;
    let manifest_request_count = client.text_request_count();

    assert_debug_snapshot!((
        update_summary(&updated, tempdir.path())?,
        track_records_summary(&listed_after_update, tempdir.path())?,
        manifest_request_count,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_prefetched_update_deduplicates_shared_artifacts_across_tracks()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let first_72_artifact = fixture_artifact("7.2.5-pv1", "7.2 first")?;
    let first_80_artifact = fixture_artifact("8.0.1-pv1", "8.0 first")?;
    let shared_artifact = fixture_artifact("7.2.6-pv1", "shared")?;
    let initial_manifest = manifest_with_tracks(&[
        ("7.2", &[&first_72_artifact]),
        ("8.0", &[&first_80_artifact]),
    ]);
    let install_client = ScriptedClient::new()
        .with_text(&initial_manifest)
        .with_bytes(first_72_artifact.bytes())
        .with_text(&initial_manifest)
        .with_bytes(first_80_artifact.bytes());
    commands.install(&adapter, TrackSelector::Latest, &install_client)?;
    commands.install(
        &adapter,
        TrackSelector::Track(TrackName::new("8.0")?),
        &install_client,
    )?;

    let updated_manifest = manifest_with_tracks(&[
        ("7.2", &[&first_72_artifact, &shared_artifact]),
        ("8.0", &[&first_80_artifact, &shared_artifact]),
    ]);
    let manifest_client = ScriptedClient::new().with_text(&updated_manifest);
    let snapshot =
        commands.manifest_snapshot_with_progress(&manifest_client, &NoDownloadProgress)?;
    let download_client = CountingBytesClient::new(shared_artifact.bytes());
    let updated = commands.update_all_installed_from_manifest_prefetched_with_progress(
        &[&adapter],
        &snapshot,
        &download_client,
        &NoDownloadProgress,
    )?;
    let installed_tracks = updated
        .installs()
        .iter()
        .map(|install| install.track().as_str())
        .collect::<Vec<_>>();

    assert_debug_snapshot!((installed_tracks, download_client.request_count()), @r###"
    (
        [
            "7.2",
            "8.0",
        ],
        1,
    )
    "###);

    Ok(())
}

#[test]
fn managed_resource_commands_prefetched_update_reports_blocked_tracks_alongside_download_failures()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let mailpit = FakeAdapter::new("mailpit", &["bin/pv-fake-resource"])?;
    let redis = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let rustfs = FakeAdapter::new("rustfs", &["bin/pv-fake-resource"])?;
    let first_mailpit = runtime_fixture_artifact(
        "mailpit",
        "1.0.0-pv1",
        "bin/pv-fake-resource",
        "mailpit first",
    )?;
    let second_mailpit = runtime_fixture_artifact(
        "mailpit",
        "1.0.1-pv1",
        "bin/pv-fake-resource",
        "mailpit second",
    )?;
    let first_72_artifact = fixture_artifact("7.2.5-pv1", "7.2 first")?;
    let first_80_artifact = fixture_artifact("8.0.1-pv1", "8.0 first")?;
    let shared_artifact = fixture_artifact("7.2.6-pv1", "shared")?;
    let rustfs_artifact = runtime_fixture_artifact(
        "rustfs",
        "1.0.0-pv1",
        "bin/pv-fake-resource",
        "rustfs first",
    )?;
    let initial_manifest = manifest_with_resources(&[
        manifest_resource(
            "mailpit",
            "1.0",
            vec![manifest_track("1.0", vec![&first_mailpit])],
        ),
        manifest_resource(
            "redis",
            "7.2",
            vec![
                manifest_track("7.2", vec![&first_72_artifact]),
                manifest_track("8.0", vec![&first_80_artifact]),
            ],
        ),
        manifest_resource(
            "rustfs",
            "1.0",
            vec![manifest_track("1.0", vec![&rustfs_artifact])],
        ),
    ]);
    let install_client = ScriptedClient::new()
        .with_text(&initial_manifest)
        .with_bytes(first_mailpit.bytes())
        .with_text(&initial_manifest)
        .with_bytes(first_72_artifact.bytes())
        .with_text(&initial_manifest)
        .with_bytes(first_80_artifact.bytes())
        .with_text(&initial_manifest)
        .with_bytes(rustfs_artifact.bytes());
    commands.install(&mailpit, TrackSelector::Latest, &install_client)?;
    commands.install(
        &redis,
        TrackSelector::Track(TrackName::new("7.2")?),
        &install_client,
    )?;
    commands.install(
        &redis,
        TrackSelector::Track(TrackName::new("8.0")?),
        &install_client,
    )?;
    commands.install(&rustfs, TrackSelector::Latest, &install_client)?;

    let updated_manifest = manifest_with_resources(&[
        manifest_resource(
            "mailpit",
            "1.0",
            vec![manifest_track("1.0", vec![&first_mailpit, &second_mailpit])],
        ),
        manifest_resource(
            "redis",
            "7.2",
            vec![
                manifest_track("7.2", vec![&first_72_artifact, &shared_artifact]),
                manifest_track("8.0", vec![&first_80_artifact, &shared_artifact]),
            ],
        ),
    ]);
    let manifest_client = ScriptedClient::new()
        .with_text(&updated_manifest)
        .with_text(&updated_manifest);
    let checked = commands.check_updates(&manifest_client)?;
    let checked_rustfs = checked
        .tracks()
        .iter()
        .find(|track| track.resource_name() == rustfs.resource_name())
        .ok_or_else(|| anyhow::anyhow!("expected a RustFS update check"))?;
    assert_eq!(
        checked_rustfs.status(),
        ManagedResourceUpdateStatus::Blocked
    );
    let check_reason = checked_rustfs
        .reason()
        .ok_or_else(|| anyhow::anyhow!("expected a RustFS blocker reason"))?;
    let snapshot =
        commands.manifest_snapshot_with_progress(&manifest_client, &NoDownloadProgress)?;
    let download_client = CountingBytesClient::new(second_mailpit.bytes());
    let result = commands.update_all_installed_from_manifest_prefetched_with_progress(
        &[&mailpit, &rustfs, &redis],
        &snapshot,
        &download_client,
        &NoDownloadProgress,
    );
    let Err(ManagedResourceCommandError::PartialUpdate { source, update }) = result else {
        bail!("expected a partial update with failed shared Redis download");
    };
    assert_eq!(
        update.blocked_tracks(),
        [format!("rustfs 1.0: blocked ({check_reason})")]
    );
    let ManagedResourceCommandError::UpdateFailures { failures } = *source else {
        bail!("expected aggregated update failures");
    };
    let failure_summary = failures
        .iter()
        .map(|failure| {
            let (kind, subject) = match failure.error() {
                ManagedResourceCommandError::Resources(
                    ResourcesError::ArtifactChecksumMismatch { url, .. },
                ) => ("checksum mismatch", url.to_owned()),
                error => bail!("unexpected error for {}: {error}", failure.label()),
            };

            Ok((failure.label().to_owned(), kind, subject))
        })
        .collect::<Result<Vec<_>>>()?;
    let completed = update
        .installs()
        .iter()
        .map(|install| {
            (
                install.resource_name().as_str(),
                install.track().as_str(),
                install.artifact_version().as_str(),
            )
        })
        .collect::<Vec<_>>();
    let installed = commands
        .list(None)?
        .into_iter()
        .map(|track| {
            (
                track.resource_name().as_str().to_owned(),
                track.track().as_str().to_owned(),
                track.installed_version().as_str().to_owned(),
            )
        })
        .collect::<Vec<_>>();

    assert_debug_snapshot!((completed, update.blocked_tracks(), failure_summary, download_client.request_count(), installed), @r###"
    (
        [
            (
                "mailpit",
                "1.0",
                "1.0.1-pv1",
            ),
        ],
        [
            "rustfs 1.0: blocked (artifact manifest does not include Managed Resource `rustfs`)",
        ],
        [
            (
                "redis 7.2",
                "checksum mismatch",
                "https://artifacts.example.test/redis-7.2.6-pv1-darwin-arm64.tar.gz",
            ),
            (
                "redis 8.0",
                "checksum mismatch",
                "https://artifacts.example.test/redis-7.2.6-pv1-darwin-arm64.tar.gz",
            ),
        ],
        2,
        [
            (
                "mailpit",
                "1.0",
                "1.0.1-pv1",
            ),
            (
                "redis",
                "7.2",
                "7.2.5-pv1",
            ),
            (
                "redis",
                "8.0",
                "8.0.1-pv1",
            ),
            (
                "rustfs",
                "1.0",
                "1.0.0-pv1",
            ),
        ],
    )
    "###);

    Ok(())
}

#[test]
fn managed_resource_commands_update_without_installed_tracks_does_not_refresh_manifest()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let client = ScriptedClient::new();

    let updated = commands.update(&adapter, &client)?;
    let updated_php_pairs = commands.update_php_pairs(&client)?;

    assert_debug_snapshot!((
        update_summary(&updated, tempdir.path())?,
        install_summaries(updated_php_pairs.installs(), tempdir.path())?,
        client.text_request_count(),
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_check_updates_is_read_only() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let first_artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let second_artifact = fixture_artifact("7.2.6-pv1", "second")?;
    let first_manifest = manifest_with_artifacts(&[&first_artifact]);
    let php_current = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4.8")?;
    let php_new = runtime_fixture_artifact("php", "8.4.9-pv1", "bin/php", "php 8.4.9")?;
    let frankenphp_current = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4.8",
    )?;
    let frankenphp_new = runtime_fixture_artifact(
        "frankenphp",
        "8.4.9-pv1",
        "bin/frankenphp",
        "frankenphp 8.4.9",
    )?;
    let second_manifest = manifest_with_resources(&[
        manifest_resource(
            "redis",
            "7.2",
            vec![manifest_track("7.2", vec![&first_artifact, &second_artifact])],
        ),
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_current, &php_new])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&frankenphp_current, &frankenphp_new])],
        ),
    ])
    .replacen(
        r#""artifact_version": "8.4.9-pv1","#,
        r#""artifact_version": "8.4.9-pv1",
            "php_extensions": [{"name": "redis", "load_kind": "future_extension", "path": "lib/redis.so"}],"#,
        1,
    );
    let mut revoked_manifest: serde_json::Value = serde_json::from_str(&second_manifest)?;
    let frankenphp = revoked_manifest["resources"]
        .as_array_mut()
        .and_then(|resources| {
            resources
                .iter_mut()
                .find(|resource| resource["name"] == "frankenphp")
        })
        .ok_or_else(|| anyhow::anyhow!("missing FrankenPHP manifest entry"))?;
    let revoked_artifact = &mut frankenphp["tracks"][0]["artifacts"][0];
    revoked_artifact["revoked"] = true.into();
    revoked_artifact["revocation_reason"] = "bad build".into();
    let client = ScriptedClient::new()
        .with_text(&first_manifest)
        .with_bytes(first_artifact.bytes())
        .with_text(&second_manifest)
        .with_bytes(php_current.bytes())
        .with_bytes(frankenphp_current.bytes())
        .with_text(&second_manifest)
        .with_text(&revoked_manifest.to_string());

    commands.install(&adapter, TrackSelector::Latest, &client)?;
    commands.install_php_pair(TrackSelector::Latest, &client)?;
    let listed_before_check = commands.list(None)?;
    let installed_patch = ArtifactVersion::new("8.4.8-pv1")?;
    for (case, statuses) in [
        (
            "managed_resource_commands_check_updates_is_read_only",
            [ManagedResourceUpdateStatus::Current; 2],
        ),
        (
            "managed_resource_commands_check_revoked_php_pair_without_replacement",
            [
                ManagedResourceUpdateStatus::Blocked,
                ManagedResourceUpdateStatus::Revoked,
            ],
        ),
    ] {
        let checked = commands.check_updates(&client)?;
        let listed_after_check = commands.list(None)?;

        assert_eq!(listed_after_check, listed_before_check);
        for (resource_name, status) in ["php", "frankenphp"].into_iter().zip(statuses) {
            let track = checked
                .tracks()
                .iter()
                .find(|track| track.resource_name().as_str() == resource_name)
                .ok_or_else(|| anyhow::anyhow!("expected update check for {resource_name}"))?;
            assert_eq!(track.status(), status, "{resource_name}");
            assert_eq!(
                track.latest_artifact_version(),
                (status == ManagedResourceUpdateStatus::Current).then_some(&installed_patch),
            );
        }

        assert_eq!(client.byte_request_count(), 3);
        assert_debug_snapshot!(
            case,
            (
                managed_resource_update_check_summary(&checked, tempdir.path())?,
                track_records_summary(&listed_after_check, tempdir.path())?,
                client.text_request_count(),
                client.byte_request_count(),
            )
        );
    }

    Ok(())
}

#[test]
fn managed_resource_commands_check_updates_reports_manifest_blockers() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let installed = fixture_artifact("7.2.5-pv1", "installed")?;
    let install_client = ScriptedClient::new()
        .with_text(&manifest_with_artifacts(&[&installed]))
        .with_bytes(installed.bytes());
    commands.install(&adapter, TrackSelector::Latest, &install_client)?;
    let incompatible_manifest = manifest_with_artifacts(&[&fixture_artifact("7.2.6-pv1", "new")?])
        .replacen(
            "\"minimum_pv_version\": \"0.1.0\"",
            "\"minimum_pv_version\": \"999.0.0\"",
            1,
        );
    let revoked = revoked_fixture_artifact("7.2.5-pv1", "installed", "bad package")?;
    for (case, manifest) in [
        (
            "managed_resource_commands_check_updates_marks_installed_tracks_blocked_by_newer_pv",
            incompatible_manifest,
        ),
        (
            "managed_resource_commands_check_updates_reports_revoked_redis_without_replacement",
            manifest_with_artifacts(&[&revoked]),
        ),
    ] {
        let client = ScriptedClient::new().with_text(&manifest);
        let checked = commands.check_updates(&client)?;
        assert_debug_snapshot!(
            case,
            managed_resource_update_check_summary(&checked, tempdir.path())?
        );
    }

    Ok(())
}

#[test]
fn managed_resource_commands_skip_artifacts_that_require_newer_pv() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let redis = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let mailpit = FakeAdapter::new("mailpit", &["bin/mailpit"])?;
    let redis_old = fixture_artifact("7.2.5-pv1", "compatible")?;
    let redis_new = fixture_artifact("7.2.6-pv1", "future")?;
    let redis_latest = fixture_artifact("7.2.7-pv1", "latest")?;
    let mailpit_artifact = runtime_fixture_artifact("mailpit", "1.0.0-pv1", "bin/mailpit", "mail")?;
    let manifest = |redis_artifacts| {
        manifest_with_resources(&[
            manifest_resource("redis", "7.2", vec![manifest_track("7.2", redis_artifacts)]),
            manifest_resource(
                "mailpit",
                "1",
                vec![manifest_track("1", vec![&mailpit_artifact])],
            ),
        ])
        .replacen(
            r#""artifact_version": "7.2.6-pv1","#,
            r#""artifact_version": "7.2.6-pv1", "minimum_pv_version": "998.0.0","#,
            1,
        )
        .replacen(
            r#""artifact_version": "7.2.7-pv1","#,
            r#""artifact_version": "7.2.7-pv1", "minimum_pv_version": "999.0.0","#,
            1,
        )
        .replacen(
            r#""url": "https://artifacts.example.test/redis-7.2.6-pv1-darwin-arm64.tar.gz","#,
            r#""url": {"future_encoding": true},"#,
            1,
        )
    };

    let blocked_manifest = manifest(vec![&redis_new, &redis_latest]);
    let fallback_manifest = manifest(vec![&redis_old, &redis_new, &redis_latest]);
    assert!(matches!(
        ArtifactManifest::parse_strict(&blocked_manifest),
        Err(ResourcesError::InvalidManifest { .. })
    ));
    let client = ScriptedClient::new()
        .with_text(&blocked_manifest)
        .with_text(&blocked_manifest)
        .with_bytes(mailpit_artifact.bytes())
        .with_text(&fallback_manifest)
        .with_bytes(redis_old.bytes())
        .with_text(&blocked_manifest);

    let blocked = commands.install(&redis, TrackSelector::Latest, &client);
    let Err(ManagedResourceCommandError::Resources(error)) = blocked else {
        bail!("expected a resource version error, got {blocked:?}");
    };
    assert!(matches!(
        error,
        ResourcesError::ArtifactRequiresNewerPv { .. }
    ));
    assert_eq!(error.to_string(), "needs PV 998.0.0; run `pv update`");

    let mailpit_install = commands.install(&mailpit, TrackSelector::Latest, &client)?;
    assert_eq!(mailpit_install.artifact_version().as_str(), "1.0.0-pv1");

    let redis_install = commands.install(&redis, TrackSelector::Latest, &client)?;
    assert_eq!(redis_install.artifact_version().as_str(), "7.2.5-pv1");

    let checked = commands.check_updates(&client)?;
    assert_debug_snapshot!(managed_resource_update_check_summary(
        &checked,
        tempdir.path()
    )?);
    assert_eq!(client.byte_request_count(), 2);

    Ok(())
}

#[test]
fn managed_resource_commands_install_php_pair_resolves_latest_once_for_both_resources() -> Result<()>
{
    let tempdir = tempdir()?;
    let php_84_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_83_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.3.22-pv1",
        "bin/frankenphp",
        "frankenphp 8.3",
    )?;
    let frankenphp_84_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let php_new = runtime_fixture_artifact("php", "8.4.9-pv1", "bin/php", "php 8.4.9")?;
    let frankenphp_new = runtime_fixture_artifact(
        "frankenphp",
        "8.4.9-pv1",
        "bin/frankenphp",
        "frankenphp 8.4.9",
    )?;
    let cases = [
        (
            "different_defaults",
            vec![&php_84_artifact],
            vec![&frankenphp_84_artifact],
        ),
        (
            "unknown_php_load_kind",
            vec![&php_84_artifact, &php_new],
            vec![&frankenphp_84_artifact, &frankenphp_new],
        ),
    ];
    for (name, php_artifacts, frankenphp_artifacts) in cases {
        let root = tempdir.path().join(name);
        let paths = PvPaths::for_home(root.join("home"));
        let commands =
            ManagedResourceCommands::new(paths, MANIFEST_URL, TargetPlatform::DarwinArm64);
        let manifest = manifest_with_resources(&[
            manifest_resource("php", "8.4", vec![manifest_track("8.4", php_artifacts)]),
            manifest_resource(
                "frankenphp",
                "8.3",
                vec![
                    manifest_track("8.3", vec![&frankenphp_83_artifact]),
                    manifest_track("8.4", frankenphp_artifacts),
                ],
            ),
        ])
        .replacen(
            r#""artifact_version": "8.4.9-pv1","#,
            r#""artifact_version": "8.4.9-pv1",
                "php_extensions": [{"name": "redis", "load_kind": "future_extension", "path": "lib/redis.so"}],"#,
            1,
        );
        let client = ScriptedClient::new()
            .with_text(&manifest)
            .with_bytes(php_84_artifact.bytes())
            .with_bytes(frankenphp_84_artifact.bytes());

        let installed = commands.install_php_pair(TrackSelector::Latest, &client)?;
        assert_eq!(client.text_request_count(), 1);
        assert_eq!(
            installed.php().artifact_version().as_str(),
            "8.4.8-pv1",
            "{name}"
        );
        assert_eq!(
            installed.frankenphp().artifact_version().as_str(),
            "8.4.8-pv1",
            "{name}"
        );

        if name == "different_defaults" {
            assert_debug_snapshot!((
                install_summary(installed.php(), &root)?,
                install_summary(installed.frankenphp(), &root)?,
                track_records_summary(&commands.list(None)?, &root)?,
                client.text_request_count(),
            ));
        }

        let manifest_client = ScriptedClient::new().with_text(&manifest);
        let refresh = commands
            .latest_manifest_snapshot_with_progress(&manifest_client, &NoDownloadProgress)?;
        let client = CountingBytesClient::new(&[]);
        let update = commands.update_all_installed_from_manifest_prefetched_with_progress(
            &[],
            &refresh,
            &client,
            &NoDownloadProgress,
        )?;
        assert!(update.installs().is_empty(), "{name}");
        assert_eq!(client.request_count(), 0);
    }

    Ok(())
}

#[test]
fn managed_resource_commands_install_php_pair_seeds_track_defaults() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_artifact])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&frankenphp_artifact])],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(php_artifact.bytes())
        .with_bytes(frankenphp_artifact.bytes());

    let installed = commands.install_php_pair(TrackSelector::Latest, &client)?;
    let defaults = php_track_defaults(&paths, installed.php().track().as_str())?;

    assert_eq!(
        fs::read_to_string(defaults.php_ini())?,
        PHP_TRACK_DEFAULT_INI
    );
    assert!(fs::path_is_directory(defaults.conf_dir())?);
    assert_debug_snapshot!((
        install_summary(installed.php(), tempdir.path())?,
        install_summary(installed.frankenphp(), tempdir.path())?,
        defaults.php_ini().strip_prefix(tempdir.path())?.to_string(),
        defaults
            .conf_dir()
            .strip_prefix(tempdir.path())?
            .to_string(),
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_php_pair_second_artifact_failure_rolls_back_php() -> Result<()> {
    let tempdir = tempdir()?;
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let invalid_frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/not-frankenphp",
        "invalid frankenphp 8.4",
    )?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let pair_manifest = |frankenphp: &FixtureArtifact| {
        manifest_with_resources(&[
            manifest_resource(
                "php",
                "8.4",
                vec![manifest_track("8.4", vec![&php_artifact])],
            ),
            manifest_resource(
                "frankenphp",
                "8.4",
                vec![manifest_track("8.4", vec![frankenphp])],
            ),
        ])
    };

    // A prefetched pair whose FrankenPHP archive has the wrong layout.
    let prefetched_root = tempdir.path().join("prefetched");
    let prefetched_paths = PvPaths::for_home(prefetched_root.join("home"));
    let commands = ManagedResourceCommands::new(
        prefetched_paths.clone(),
        MANIFEST_URL,
        TargetPlatform::DarwinArm64,
    );
    let client = ScriptedClient::new()
        .with_text(&pair_manifest(&invalid_frankenphp_artifact))
        .with_bytes(php_artifact.bytes())
        .with_bytes(invalid_frankenphp_artifact.bytes());
    let snapshot = commands.manifest_snapshot_with_progress(&client, &NoDownloadProgress)?;
    let track = TrackName::new("8.4")?;
    let php = commands.resolve_install_artifact(&php_adapter()?, track.clone(), &snapshot)?;
    let frankenphp = commands.resolve_install_artifact(&frankenphp_adapter()?, track, &snapshot)?;
    let downloader = ArtifactDownloader::new(prefetched_paths.downloads());
    let php_download = downloader.download(php.artifact(), &client)?;
    let frankenphp_download = downloader.download(frankenphp.artifact(), &client)?;
    let prefetched_result = commands.install_resolved_php_pair_with_progress(
        php,
        Some(&php_download),
        frankenphp,
        Some(&frankenphp_download),
        &NoDownloadProgress,
    );

    // A direct install whose FrankenPHP download fails.
    let direct_root = tempdir.path().join("direct");
    let direct_paths = PvPaths::for_home(direct_root.join("home"));
    let direct_client = ScriptedClient::new()
        .with_text(&pair_manifest(&frankenphp_artifact))
        .with_bytes(php_artifact.bytes());
    let direct_result = ManagedResourceCommands::new(
        direct_paths.clone(),
        MANIFEST_URL,
        TargetPlatform::DarwinArm64,
    )
    .install_php_pair(TrackSelector::Latest, &direct_client);

    for (root, paths) in [
        (&prefetched_root, &prefetched_paths),
        (&direct_root, &direct_paths),
    ] {
        assert!(!path_exists(&release_path(
            paths,
            "php",
            "8.4",
            php_artifact.version.as_str(),
        ))?);
        assert_eq!(symlink_target(&current_path(paths, "php", "8.4"))?, None);
        assert!(raw_track_records_summary(paths, root)?.is_empty());
    }
    assert_debug_snapshot!((
        prefetched_result,
        direct_result,
        direct_client.byte_request_count(),
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_install_php_pair_preflights_frankenphp_track_before_mutation()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.3.22-pv1",
        "bin/frankenphp",
        "frankenphp 8.3",
    )?;
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_artifact])],
        ),
        manifest_resource(
            "frankenphp",
            "8.3",
            vec![manifest_track("8.3", vec![&frankenphp_artifact])],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(php_artifact.bytes());

    let result = commands.install_php_pair(TrackSelector::Latest, &client);
    let state_after_failure = raw_track_records_summary(&paths, tempdir.path())?;

    assert_debug_snapshot!((result, state_after_failure, client.byte_request_count(),));

    Ok(())
}

#[test]
fn managed_resource_commands_install_composer_failure_removes_prepared_php_pair() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1", "v2")?;
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_artifact])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&frankenphp_artifact])],
        ),
        manifest_resource(
            "composer",
            "2",
            vec![manifest_track("2", vec![&composer_artifact])],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(php_artifact.bytes())
        .with_bytes(frankenphp_artifact.bytes());

    let result = commands.install_composer_with_php_pair(TrackSelector::Latest, &client);
    let state_after_failure = raw_track_records_summary(&paths, tempdir.path())?;
    let php_release_exists = path_exists(&release_path(
        &paths,
        "php",
        "8.4",
        php_artifact.version.as_str(),
    ))?;
    let frankenphp_release_exists = path_exists(&release_path(
        &paths,
        "frankenphp",
        "8.4",
        frankenphp_artifact.version.as_str(),
    ))?;
    let php_current_target = symlink_target(&current_path(&paths, "php", "8.4"))?;
    let frankenphp_current_target = symlink_target(&current_path(&paths, "frankenphp", "8.4"))?;

    assert!(!php_release_exists);
    assert!(!frankenphp_release_exists);
    assert_eq!(php_current_target, None);
    assert_eq!(frankenphp_current_target, None);

    assert_debug_snapshot!((
        result,
        state_after_failure,
        php_release_exists,
        frankenphp_release_exists,
        php_current_target,
        frankenphp_current_target,
        client.byte_request_count(),
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_install_composer_with_php_pair_seeds_track_defaults() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1", "v2")?;
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_artifact])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&frankenphp_artifact])],
        ),
        manifest_resource(
            "composer",
            "2",
            vec![manifest_track("2", vec![&composer_artifact])],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(php_artifact.bytes())
        .with_bytes(frankenphp_artifact.bytes())
        .with_bytes(composer_artifact.bytes());

    let installed = commands.install_composer_with_php_pair(TrackSelector::Latest, &client)?;
    let defaults = php_track_defaults(&paths, installed.php_pair().php().track().as_str())?;

    assert_eq!(
        fs::read_to_string(defaults.php_ini())?,
        PHP_TRACK_DEFAULT_INI
    );
    assert!(fs::path_is_directory(defaults.conf_dir())?);
    assert_debug_snapshot!((
        install_summary(installed.php_pair().php(), tempdir.path())?,
        install_summary(installed.php_pair().frankenphp(), tempdir.path())?,
        install_summary(installed.composer(), tempdir.path())?,
        defaults.php_ini().strip_prefix(tempdir.path())?.to_string(),
        defaults
            .conf_dir()
            .strip_prefix(tempdir.path())?
            .to_string(),
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_update_php_pairs_uses_installed_track_union_and_one_manifest_refresh()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let php_adapter = php_adapter()?;
    let frankenphp_adapter = frankenphp_adapter()?;
    let php_83_artifact = runtime_fixture_artifact("php", "8.3.23-pv1", "bin/php", "php 8.3")?;
    let php_84_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_83_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.3.23-pv1",
        "bin/frankenphp",
        "frankenphp 8.3",
    )?;
    let frankenphp_84_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let php_83_update_artifact =
        runtime_fixture_artifact("php", "8.3.24-pv1", "bin/php", "php 8.3 update")?;
    let php_84_update_artifact =
        runtime_fixture_artifact("php", "8.4.9-pv1", "bin/php", "php 8.4 update")?;
    let frankenphp_83_update_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.3.24-pv1",
        "bin/frankenphp",
        "frankenphp 8.3 update",
    )?;
    let frankenphp_84_update_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.9-pv1",
        "bin/frankenphp",
        "frankenphp 8.4 update",
    )?;
    let initial_manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![
                manifest_track("8.3", vec![&php_83_artifact]),
                manifest_track("8.4", vec![&php_84_artifact]),
            ],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![
                manifest_track("8.3", vec![&frankenphp_83_artifact]),
                manifest_track("8.4", vec![&frankenphp_84_artifact]),
            ],
        ),
    ]);
    let updated_manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![
                manifest_track("8.3", vec![&php_83_artifact, &php_83_update_artifact]),
                manifest_track("8.4", vec![&php_84_artifact, &php_84_update_artifact]),
            ],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![
                manifest_track(
                    "8.3",
                    vec![&frankenphp_83_artifact, &frankenphp_83_update_artifact],
                ),
                manifest_track(
                    "8.4",
                    vec![&frankenphp_84_artifact, &frankenphp_84_update_artifact],
                ),
            ],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&initial_manifest)
        .with_bytes(php_84_artifact.bytes())
        .with_text(&initial_manifest)
        .with_bytes(frankenphp_83_artifact.bytes())
        .with_text(&updated_manifest)
        .with_bytes(php_83_update_artifact.bytes())
        .with_bytes(frankenphp_83_update_artifact.bytes())
        .with_bytes(php_84_update_artifact.bytes())
        .with_bytes(frankenphp_84_update_artifact.bytes());

    commands.install(&php_adapter, TrackSelector::Latest, &client)?;
    commands.install(
        &frankenphp_adapter,
        TrackSelector::Track(TrackName::new("8.3")?),
        &client,
    )?;
    let manifest_requests_before_update = client.text_request_count();
    let updated = commands.update_php_pairs(&client)?;
    let listed_after_update = commands.list(None)?;
    let manifest_refreshes_during_update =
        client.text_request_count() - manifest_requests_before_update;

    assert_debug_snapshot!((
        install_summaries(updated.installs(), tempdir.path())?,
        track_records_summary(&listed_after_update, tempdir.path())?,
        manifest_refreshes_during_update,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_update_php_pairs_preserves_existing_php_ini() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let old_php = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "old php")?;
    let old_frankenphp =
        runtime_fixture_artifact("frankenphp", "8.4.8-pv1", "bin/frankenphp", "old fpm")?;
    let new_php = runtime_fixture_artifact("php", "8.4.9-pv1", "bin/php", "new php")?;
    let new_frankenphp =
        runtime_fixture_artifact("frankenphp", "8.4.9-pv1", "bin/frankenphp", "new fpm")?;
    let initial_manifest = manifest_with_resources(&[
        manifest_resource("php", "8.4", vec![manifest_track("8.4", vec![&old_php])]),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&old_frankenphp])],
        ),
    ]);
    let updated_manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&old_php, &new_php])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track(
                "8.4",
                vec![&old_frankenphp, &new_frankenphp],
            )],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&initial_manifest)
        .with_bytes(old_php.bytes())
        .with_bytes(old_frankenphp.bytes())
        .with_text(&updated_manifest)
        .with_bytes(new_php.bytes())
        .with_bytes(new_frankenphp.bytes());

    commands.install_php_pair(TrackSelector::Latest, &client)?;
    let defaults = php_track_defaults(&paths, "8.4")?;
    fs::write_sensitive_file(defaults.php_ini(), "memory_limit = 768M\n")?;

    let updated = commands.update_php_pairs(&client)?;

    assert_eq!(
        fs::read_to_string(defaults.php_ini())?,
        "memory_limit = 768M\n"
    );
    assert_debug_snapshot!(install_summaries(updated.installs(), tempdir.path())?);

    Ok(())
}

#[test]
fn managed_resource_commands_update_php_pairs_preflights_all_pairs_before_mutation() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let php_update_artifact =
        runtime_fixture_artifact("php", "8.4.9-pv1", "bin/php", "php 8.4 update")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let frankenphp_decoy_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.3.23-pv1",
        "bin/frankenphp",
        "frankenphp 8.3",
    )?;
    let initial_manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_artifact])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&frankenphp_artifact])],
        ),
    ]);
    let broken_update_manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track(
                "8.4",
                vec![&php_artifact, &php_update_artifact],
            )],
        ),
        manifest_resource(
            "frankenphp",
            "8.3",
            vec![manifest_track("8.3", vec![&frankenphp_decoy_artifact])],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&initial_manifest)
        .with_bytes(php_artifact.bytes())
        .with_bytes(frankenphp_artifact.bytes())
        .with_text(&broken_update_manifest)
        .with_bytes(php_update_artifact.bytes());

    commands.install_php_pair(TrackSelector::Latest, &client)?;
    let state_before_update = raw_track_records_summary(&paths, tempdir.path())?;
    let byte_downloads_before_update = client.byte_request_count();
    let result = commands.update_php_pairs(&client);
    let state_after_update = raw_track_records_summary(&paths, tempdir.path())?;
    let byte_downloads_during_update = client.byte_request_count() - byte_downloads_before_update;
    let old_php_release_exists = path_exists(&release_path(
        &paths,
        "php",
        "8.4",
        php_artifact.version.as_str(),
    ))?;
    let new_php_release_exists = path_exists(&release_path(
        &paths,
        "php",
        "8.4",
        php_update_artifact.version.as_str(),
    ))?;
    let php_current_target = symlink_target(&current_path(&paths, "php", "8.4"))?;

    assert!(old_php_release_exists);
    assert!(!new_php_release_exists);
    assert_eq!(php_current_target.as_deref(), Some("releases/8.4.8-pv1"));

    assert_debug_snapshot!((
        result,
        state_before_update,
        state_after_update,
        old_php_release_exists,
        new_php_release_exists,
        php_current_target,
        byte_downloads_during_update,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_update_php_pairs_second_artifact_failure_preserves_pair_state()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let php_update_artifact =
        runtime_fixture_artifact("php", "8.4.9-pv1", "bin/php", "php 8.4 update")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let frankenphp_update_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.9-pv1",
        "bin/frankenphp",
        "frankenphp 8.4 update",
    )?;
    let initial_manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_artifact])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&frankenphp_artifact])],
        ),
    ]);
    let update_manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track(
                "8.4",
                vec![&php_artifact, &php_update_artifact],
            )],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track(
                "8.4",
                vec![&frankenphp_artifact, &frankenphp_update_artifact],
            )],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&initial_manifest)
        .with_bytes(php_artifact.bytes())
        .with_bytes(frankenphp_artifact.bytes())
        .with_text(&update_manifest)
        .with_bytes(php_update_artifact.bytes());

    commands.install_php_pair(TrackSelector::Latest, &client)?;
    let state_before_update = raw_track_records_summary(&paths, tempdir.path())?;
    let byte_downloads_before_update = client.byte_request_count();
    let result = commands.update_php_pairs(&client);
    let state_after_update = raw_track_records_summary(&paths, tempdir.path())?;
    let byte_downloads_during_update = client.byte_request_count() - byte_downloads_before_update;
    let old_php_release_exists = path_exists(&release_path(
        &paths,
        "php",
        "8.4",
        php_artifact.version.as_str(),
    ))?;
    let new_php_release_exists = path_exists(&release_path(
        &paths,
        "php",
        "8.4",
        php_update_artifact.version.as_str(),
    ))?;
    let php_current_target = symlink_target(&current_path(&paths, "php", "8.4"))?;

    assert!(old_php_release_exists);
    assert!(!new_php_release_exists);
    assert_eq!(php_current_target.as_deref(), Some("releases/8.4.8-pv1"));

    assert_debug_snapshot!((
        result,
        state_before_update,
        state_after_update,
        old_php_release_exists,
        new_php_release_exists,
        php_current_target,
        byte_downloads_during_update,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_uninstall_php_pair_records_both_removal_intents() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_artifact])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&frankenphp_artifact])],
        ),
    ]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(php_artifact.bytes())
        .with_bytes(frankenphp_artifact.bytes());

    commands.install_php_pair(TrackSelector::Latest, &client)?;
    let intent = commands.uninstall_php_pair(
        &TrackName::new("8.4")?,
        ManagedResourceUninstallOptions::new()
            .prune(true)
            .force(true),
    )?;
    let state_after_uninstall = raw_track_records_summary(&paths, tempdir.path())?;

    assert_debug_snapshot!((
        removal_intent_summary(intent.php()),
        removal_intent_summary(intent.frankenphp()),
        state_after_uninstall,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_uninstall_php_pair_refusal_leaves_php_installed() -> Result<()> {
    let tempdir = tempdir()?;
    let php_artifact = runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", "php 8.4")?;
    let frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/frankenphp",
        "frankenphp 8.4",
    )?;
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track("8.4", vec![&php_artifact])],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track("8.4", vec![&frankenphp_artifact])],
        ),
    ]);
    let mut results = Vec::new();

    for case in ["missing_frankenphp", "in_use_frankenphp"] {
        let root = tempdir.path().join(case);
        let paths = PvPaths::for_home(root.join("home"));
        let commands =
            ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
        let client = ScriptedClient::new()
            .with_text(&manifest)
            .with_bytes(php_artifact.bytes())
            .with_bytes(frankenphp_artifact.bytes());
        if case == "missing_frankenphp" {
            commands.install(&php_adapter()?, TrackSelector::Latest, &client)?;
        } else {
            commands.install_php_pair(TrackSelector::Latest, &client)?;
            set_usage_count(&paths, "frankenphp", "8.4", 2)?;
        }

        let state_before_uninstall = raw_track_records_summary(&paths, &root)?;
        let result = commands.uninstall_php_pair(
            &TrackName::new("8.4")?,
            ManagedResourceUninstallOptions::default(),
        );
        let state_after_uninstall = raw_track_records_summary(&paths, &root)?;
        results.push((case, result, state_before_uninstall, state_after_uninstall));
    }

    assert_debug_snapshot!(results);

    Ok(())
}

#[test]
fn managed_resource_commands_install_update_and_uninstall_composer_track_two() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let first_artifact = composer_fixture_artifact("2.8.0-pv1", "first")?;
    let second_artifact = composer_fixture_artifact("2.8.1-pv1", "second")?;
    let first_manifest = manifest_with_resources(&[manifest_resource(
        "composer",
        "2",
        vec![manifest_track("2", vec![&first_artifact])],
    )]);
    let second_manifest = manifest_with_resources(&[manifest_resource(
        "composer",
        "2",
        vec![manifest_track("2", vec![&first_artifact, &second_artifact])],
    )]);
    let client = ScriptedClient::new()
        .with_text(&first_manifest)
        .with_bytes(first_artifact.bytes())
        .with_text(&second_manifest)
        .with_bytes(second_artifact.bytes());

    let installed = commands.install_composer(&client)?;
    let updated = commands.update_composer(&client)?;
    let intent = commands.uninstall_composer(ManagedResourceUninstallOptions::new().prune(true))?;
    let state_after_uninstall = raw_track_records_summary(&paths, tempdir.path())?;

    assert_debug_snapshot!((
        install_summary(&installed, tempdir.path())?,
        update_summary(&updated, tempdir.path())?,
        removal_intent_summary(&intent),
        state_after_uninstall,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_update_composer_ignores_installed_non_v2_tracks() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let composer = composer_adapter()?;
    let first_v1_artifact = composer_fixture_artifact("1.0.0-pv1", "v1 first")?;
    let second_v1_artifact = composer_fixture_artifact("1.0.1-pv1", "v1 second")?;
    let first_v2_artifact = composer_fixture_artifact("2.8.0-pv1", "v2 first")?;
    let second_v2_artifact = composer_fixture_artifact("2.8.1-pv1", "v2 second")?;
    let initial_manifest = manifest_with_resources(&[manifest_resource(
        "composer",
        "2",
        vec![
            manifest_track("1", vec![&first_v1_artifact]),
            manifest_track("2", vec![&first_v2_artifact]),
        ],
    )]);
    let updated_manifest = manifest_with_resources(&[manifest_resource(
        "composer",
        "2",
        vec![
            manifest_track("1", vec![&first_v1_artifact, &second_v1_artifact]),
            manifest_track("2", vec![&first_v2_artifact, &second_v2_artifact]),
        ],
    )]);
    let client = ScriptedClient::new()
        .with_text(&initial_manifest)
        .with_bytes(first_v1_artifact.bytes())
        .with_text(&initial_manifest)
        .with_bytes(first_v2_artifact.bytes())
        .with_text(&updated_manifest)
        .with_bytes(second_v2_artifact.bytes());

    commands.install(
        &composer,
        TrackSelector::Track(TrackName::new("1")?),
        &client,
    )?;
    commands.install_composer(&client)?;
    let byte_downloads_before_update = client.byte_request_count();
    let updated = commands.update_composer(&client)?;
    let listed_after_update = commands.list(Some(composer.resource_name()))?;
    let byte_downloads_during_update = client.byte_request_count() - byte_downloads_before_update;

    assert_debug_snapshot!((
        update_summary(&updated, tempdir.path())?,
        track_records_summary(&listed_after_update, tempdir.path())?,
        byte_downloads_during_update,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_update_requires_fresh_manifest_after_cache_exists() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let manifest = manifest_with_artifacts(&[&artifact]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(artifact.bytes())
        .with_text_error(ResourcesError::HttpRequestFailed {
            url: MANIFEST_URL.to_string(),
            reason: "offline".to_string(),
        });

    commands.install(&adapter, TrackSelector::Latest, &client)?;
    let update = commands.update(&adapter, &client);

    assert_debug_snapshot!(update);

    Ok(())
}

#[test]
fn managed_resource_commands_install_from_saved_manifest_but_cannot_check_after_server_error()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let manifest = manifest_with_artifacts(&[&artifact]);
    let server_error = ResourcesError::HttpStatusFailed {
        url: MANIFEST_URL.to_string(),
        status_code: 503,
    };
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_text_error(server_error.clone())
        .with_bytes(artifact.bytes())
        .with_text_error(server_error);
    ArtifactManifestCache::new(paths.downloads()).refresh(MANIFEST_URL, &client)?;

    let installed = commands.install(&adapter, TrackSelector::Latest, &client)?;
    assert_debug_snapshot!(install_summary(&installed, tempdir.path())?);
    assert!(matches!(
        commands.check_updates(&client),
        Err(ManagedResourceCommandError::Resources(
            ResourcesError::HttpStatusFailed {
                status_code: 503,
                ..
            }
        ))
    ));
    assert_eq!(client.byte_request_count(), 1);

    Ok(())
}

#[test]
fn managed_resource_commands_install_reports_cached_manifest_fallback() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let manifest = manifest_with_artifacts(&[&artifact]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(artifact.bytes())
        .with_text_error(ResourcesError::HttpRequestFailed {
            url: MANIFEST_URL.to_string(),
            reason: "offline".to_string(),
        });

    let progress = RecordingDownloadProgress::default();
    commands.install_with_progress(&adapter, TrackSelector::Latest, &client, &progress)?;
    let reinstalled =
        commands.install_with_progress(&adapter, TrackSelector::Latest, &client, &progress)?;

    assert_debug_snapshot!(install_summary(&reinstalled, tempdir.path())?);
    assert_eq!(
        progress.operations(),
        [
            "manifest started",
            "manifest succeeded",
            "install redis:7.2:7.2.5-pv1 started",
            "install redis:7.2:7.2.5-pv1 skipped",
            "download redis:7.2:7.2.5-pv1 started",
            "download redis:7.2:7.2.5-pv1 succeeded",
            "install redis:7.2:7.2.5-pv1 started",
            "install redis:7.2:7.2.5-pv1 succeeded",
            "manifest started",
            "manifest fallback: HTTP request failed for `https://artifacts.example.test/manifest.json`: offline",
            "install redis:7.2:7.2.5-pv1 started",
            "install redis:7.2:7.2.5-pv1 succeeded",
        ]
    );

    Ok(())
}

#[test]
fn managed_resource_operations_are_announced_before_execution() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands = ManagedResourceCommands::new(paths, MANIFEST_URL, TargetPlatform::DarwinArm64);
    let artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let progress = RecordingDownloadProgress::default();
    let adapter = OperationCheckingAdapter {
        inner: FakeAdapter::new("redis", &["bin/pv-fake-resource"])?,
        operations: &progress.operations,
    };
    let client = OperationCheckingClient {
        inner: ScriptedClient::new()
            .with_text(&manifest_with_artifacts(&[&artifact]))
            .with_bytes(artifact.bytes()),
        operations: &progress.operations,
    };

    commands.install_with_progress(&adapter, TrackSelector::Latest, &client, &progress)?;

    Ok(())
}

#[test]
fn managed_resource_commands_install_uses_existing_release_without_downloading_again() -> Result<()>
{
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let manifest = manifest_with_artifacts(&[&artifact]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(artifact.bytes())
        .with_text(&manifest);

    let installed = commands.install(&adapter, TrackSelector::Latest, &client)?;
    assert_eq!(
        fs::read_dir_paths(paths.downloads())?,
        [paths.downloads().join("manifest.json")]
    );
    let reinstalled = commands.install(&adapter, TrackSelector::Latest, &client)?;
    let artifact_download_count = client.byte_request_count();

    assert_debug_snapshot!((
        install_summary(&installed, tempdir.path())?,
        install_summary(&reinstalled, tempdir.path())?,
        artifact_download_count,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_uninstall_rejects_in_use_tracks_without_force() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let adapter = FakeAdapter::new("redis", &["bin/pv-fake-resource"])?;
    let artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let manifest = manifest_with_artifacts(&[&artifact]);
    let client = ScriptedClient::new()
        .with_text(&manifest)
        .with_bytes(artifact.bytes());
    let resource_name = ResourceName::new("redis")?;
    let track = TrackName::new("7.2")?;

    commands.install(&adapter, TrackSelector::Latest, &client)?;
    set_usage_count(&paths, "redis", "7.2", 2)?;

    let rejected = commands.uninstall(
        &resource_name,
        &track,
        ManagedResourceUninstallOptions::default(),
    );
    let forced = commands.uninstall(
        &resource_name,
        &track,
        ManagedResourceUninstallOptions::new().force(true),
    )?;

    assert_debug_snapshot!((rejected, removal_intent_summary(&forced)));

    Ok(())
}

#[test]
fn managed_resource_commands_uninstall_rejects_tracks_that_are_not_installed() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let commands =
        ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TargetPlatform::DarwinArm64);
    let resource_name = ResourceName::new("redis")?;
    let results = [TrackName::new("7.2")?, TrackName::new("latest")?]
        .into_iter()
        .map(|track| {
            commands.uninstall(
                &resource_name,
                &track,
                ManagedResourceUninstallOptions::default(),
            )
        })
        .collect::<Vec<_>>();

    assert_debug_snapshot!(results);

    Ok(())
}

struct OperationCheckingAdapter<'progress> {
    inner: FakeAdapter,
    operations: &'progress RefCell<Vec<String>>,
}

impl ResourceAdapter for OperationCheckingAdapter<'_> {
    fn resource_name(&self) -> &ResourceName {
        self.inner.resource_name()
    }

    fn validate_installation(&self, root: &Utf8Path) -> resources::Result<()> {
        assert_operation_started(self.operations, "install redis:7.2:7.2.5-pv1 started");

        self.inner.validate_installation(root)
    }
}

struct OperationCheckingClient<'progress> {
    inner: ScriptedClient,
    operations: &'progress RefCell<Vec<String>>,
}

impl ResourceHttpClient for OperationCheckingClient<'_> {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        assert_operation_started(self.operations, "manifest started");

        self.inner.get_text(url)
    }

    fn download(&self, url: &str, writer: &mut dyn Write) -> resources::Result<()> {
        assert_operation_started(self.operations, "download redis:7.2:7.2.5-pv1 started");

        self.inner.download(url, writer)
    }
}

fn assert_operation_started(operations: &RefCell<Vec<String>>, expected: &str) {
    assert_eq!(
        operations.borrow().last().map(String::as_str),
        Some(expected)
    );
}

struct FakeAdapter {
    resource_name: ResourceName,
    required_paths: Vec<Utf8PathBuf>,
}

impl FakeAdapter {
    fn new(resource_name: &str, required_paths: &[&str]) -> Result<Self> {
        Ok(Self {
            resource_name: ResourceName::new(resource_name)?,
            required_paths: required_paths.iter().map(Utf8PathBuf::from).collect(),
        })
    }
}

impl ResourceAdapter for FakeAdapter {
    fn resource_name(&self) -> &ResourceName {
        &self.resource_name
    }

    fn validate_installation(&self, root: &Utf8Path) -> resources::Result<()> {
        for required_path in &self.required_paths {
            if !root.join(required_path).exists() {
                return Err(ResourcesError::InvalidArtifactLayout {
                    resource: self.resource_name.as_str().to_string(),
                    reason: format!("missing required path `{required_path}`"),
                });
            }
        }

        Ok(())
    }
}

#[derive(Clone, Debug)]
struct FixtureArtifact {
    resource_name: String,
    version: String,
    platform: String,
    bytes: Vec<u8>,
    sha256: String,
    revoked_reason: Option<String>,
}

impl FixtureArtifact {
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

struct ManifestResourceFixture<'a> {
    name: &'a str,
    default_track: &'a str,
    tracks: Vec<ManifestTrackFixture<'a>>,
}

struct ManifestTrackFixture<'a> {
    name: &'a str,
    artifacts: Vec<&'a FixtureArtifact>,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct InstallSnapshot {
    resource_name: String,
    track: String,
    artifact_version: String,
    current_artifact_path: String,
    manifest_source: String,
    revoked_latest: Option<RevokedLatestSnapshot>,
    downloaded_from_cache: bool,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct TrackRecordSnapshot {
    resource_name: String,
    track: String,
    installed_version: String,
    current_artifact_path: String,
    usage_count: i64,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct RevokedLatestSnapshot {
    artifact_version: String,
    reason: String,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct RemovalIntentSnapshot {
    resource_name: String,
    track: String,
    prune: bool,
    force: bool,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct RawTrackRecordSnapshot {
    resource_name: String,
    track: String,
    desired_state: String,
    installed_version: Option<String>,
    current_artifact_path: Option<String>,
    usage_count: i64,
    removal_prune: bool,
    removal_force: bool,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct UpdateCheckTrackSnapshot {
    status: String,
    resource_name: String,
    track: String,
    current_artifact_version: String,
    current_artifact_path: String,
    latest_artifact_version: Option<String>,
    current_revocation: Option<RevokedLatestSnapshot>,
    latest_revocation: Option<RevokedLatestSnapshot>,
    blocked_by: Option<String>,
    reason: Option<String>,
}

fn update_summary(update: &ManagedResourceUpdate, root: &Utf8Path) -> Result<Vec<InstallSnapshot>> {
    install_summaries(update.installs(), root)
}

fn managed_resource_update_check_summary(
    check: &ManagedResourceUpdateCheck,
    root: &Utf8Path,
) -> Result<Vec<UpdateCheckTrackSnapshot>> {
    check
        .tracks()
        .iter()
        .map(|track| managed_resource_update_check_track_summary(track, root))
        .collect()
}

fn managed_resource_update_check_track_summary(
    track: &ManagedResourceUpdateCheckTrack,
    root: &Utf8Path,
) -> Result<UpdateCheckTrackSnapshot> {
    Ok(UpdateCheckTrackSnapshot {
        status: format!("{:?}", track.status()),
        resource_name: track.resource_name().as_str().to_string(),
        track: track.track().as_str().to_string(),
        current_artifact_version: track.current_artifact_version().as_str().to_string(),
        current_artifact_path: track
            .current_artifact_path()
            .strip_prefix(root)?
            .to_string(),
        latest_artifact_version: track
            .latest_artifact_version()
            .map(|version| version.as_str().to_string()),
        current_revocation: track
            .current_revocation()
            .map(revoked_update_check_snapshot),
        latest_revocation: track.latest_revocation().map(revoked_update_check_snapshot),
        blocked_by: track.blocked_by().map(ToString::to_string),
        reason: track.reason().map(ToString::to_string),
    })
}

fn revoked_update_check_snapshot(
    revocation: &resources::ManagedResourceUpdateRevocation,
) -> RevokedLatestSnapshot {
    RevokedLatestSnapshot {
        artifact_version: revocation.artifact_version().as_str().to_string(),
        reason: revocation.reason().to_string(),
    }
}

fn install_summaries(
    installs: &[ManagedResourceInstall],
    root: &Utf8Path,
) -> Result<Vec<InstallSnapshot>> {
    installs
        .iter()
        .map(|install| install_summary(install, root))
        .collect()
}

fn install_summary(install: &ManagedResourceInstall, root: &Utf8Path) -> Result<InstallSnapshot> {
    Ok(InstallSnapshot {
        resource_name: install.resource_name().as_str().to_string(),
        track: install.track().as_str().to_string(),
        artifact_version: install.artifact_version().as_str().to_string(),
        current_artifact_path: install
            .current_artifact_path()
            .strip_prefix(root)?
            .to_string(),
        manifest_source: manifest_source_summary(install.manifest_source()),
        revoked_latest: install
            .revoked_latest()
            .map(|revoked_latest| RevokedLatestSnapshot {
                artifact_version: revoked_latest.artifact_version().as_str().to_string(),
                reason: revoked_latest.reason().to_string(),
            }),
        downloaded_from_cache: install.downloaded_from_cache(),
    })
}

fn manifest_source_summary(source: &ArtifactManifestSource) -> String {
    match source {
        ArtifactManifestSource::Latest => "Latest".to_string(),
        ArtifactManifestSource::Cached { reason } => format!("Cached: {reason}"),
    }
}

fn track_records_summary(
    records: &[ManagedResourceTrack],
    root: &Utf8Path,
) -> Result<Vec<TrackRecordSnapshot>> {
    records
        .iter()
        .map(|record| track_record_summary(record, root))
        .collect()
}

fn track_record_summary(
    record: &ManagedResourceTrack,
    root: &Utf8Path,
) -> Result<TrackRecordSnapshot> {
    Ok(TrackRecordSnapshot {
        resource_name: record.resource_name().as_str().to_string(),
        track: record.track().as_str().to_string(),
        installed_version: record.installed_version().as_str().to_string(),
        current_artifact_path: record
            .current_artifact_path()
            .strip_prefix(root)?
            .to_string(),
        usage_count: record.usage_count(),
    })
}

fn removal_intent_summary(intent: &ManagedResourceRemovalIntent) -> RemovalIntentSnapshot {
    RemovalIntentSnapshot {
        resource_name: intent.resource_name().as_str().to_string(),
        track: intent.track().as_str().to_string(),
        prune: intent.prune(),
        force: intent.force(),
    }
}

fn raw_track_records_summary(
    paths: &PvPaths,
    root: &Utf8Path,
) -> Result<Vec<RawTrackRecordSnapshot>> {
    let database = Database::open(paths)?;
    database
        .managed_resource_tracks()?
        .iter()
        .map(|record| raw_track_record_summary(record, root))
        .collect()
}

fn raw_track_record_summary(
    record: &ManagedResourceTrackRecord,
    root: &Utf8Path,
) -> Result<RawTrackRecordSnapshot> {
    Ok(RawTrackRecordSnapshot {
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

#[derive(Debug)]
struct ScriptedClient {
    text_responses: RefCell<VecDeque<Result<String, ResourcesError>>>,
    byte_responses: RefCell<VecDeque<ScriptedByteResponse>>,
    text_request_count: Cell<usize>,
    byte_request_count: Cell<usize>,
}

#[derive(Debug)]
struct CountingBytesClient {
    bytes: Vec<u8>,
    request_count: AtomicUsize,
}

impl CountingBytesClient {
    fn new(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            request_count: AtomicUsize::new(0),
        }
    }

    fn request_count(&self) -> usize {
        self.request_count.load(Ordering::SeqCst)
    }
}

impl ResourceHttpClient for CountingBytesClient {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        Err(ResourcesError::HttpRequestFailed {
            url: url.to_string(),
            reason: "counting byte client does not serve manifests".to_string(),
        })
    }

    fn download(&self, url: &str, writer: &mut dyn Write) -> resources::Result<()> {
        self.request_count.fetch_add(1, Ordering::SeqCst);
        writer
            .write_all(&self.bytes)
            .map_err(|source| ResourcesError::DownloadWriteFailed {
                url: url.to_string(),
                reason: source.to_string(),
            })
    }
}

enum ScriptedByteResponse {
    Bytes(Vec<u8>),
    Error(ResourcesError),
}

impl std::fmt::Debug for ScriptedByteResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => formatter
                .debug_tuple("Bytes")
                .field(&format!("{} byte(s)", bytes.len()))
                .finish(),
            Self::Error(error) => formatter.debug_tuple("Error").field(error).finish(),
        }
    }
}

impl ScriptedClient {
    fn new() -> Self {
        Self {
            text_responses: RefCell::new(VecDeque::new()),
            byte_responses: RefCell::new(VecDeque::new()),
            text_request_count: Cell::new(0),
            byte_request_count: Cell::new(0),
        }
    }

    fn with_text(self, text: &str) -> Self {
        self.text_responses
            .borrow_mut()
            .push_back(Ok(text.to_string()));
        self
    }

    fn with_text_error(self, error: ResourcesError) -> Self {
        self.text_responses.borrow_mut().push_back(Err(error));
        self
    }

    fn with_bytes(self, bytes: &[u8]) -> Self {
        self.byte_responses
            .borrow_mut()
            .push_back(ScriptedByteResponse::Bytes(bytes.to_vec()));
        self
    }

    fn text_request_count(&self) -> usize {
        self.text_request_count.get()
    }

    fn byte_request_count(&self) -> usize {
        self.byte_request_count.get()
    }
}

impl ResourceHttpClient for ScriptedClient {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        self.text_request_count
            .set(self.text_request_count.get() + 1);
        self.text_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| {
                Err(ResourcesError::HttpRequestFailed {
                    url: url.to_string(),
                    reason: "no scripted text response".to_string(),
                })
            })
    }

    fn download(&self, url: &str, writer: &mut dyn Write) -> resources::Result<()> {
        self.byte_request_count
            .set(self.byte_request_count.get() + 1);
        let response = self
            .byte_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| {
                ScriptedByteResponse::Error(ResourcesError::HttpRequestFailed {
                    url: url.to_string(),
                    reason: "no scripted byte response".to_string(),
                })
            });
        let bytes = match response {
            ScriptedByteResponse::Bytes(bytes) => bytes,
            ScriptedByteResponse::Error(error) => return Err(error),
        };
        writer
            .write_all(&bytes)
            .map_err(|source| ResourcesError::DownloadWriteFailed {
                url: url.to_string(),
                reason: source.to_string(),
            })
    }
}

#[derive(Default)]
struct RecordingDownloadProgress {
    events: RefCell<Vec<String>>,
    operations: RefCell<Vec<String>>,
}

impl RecordingDownloadProgress {
    fn events(&self) -> Vec<String> {
        self.events.borrow().clone()
    }

    fn operations(&self) -> Vec<String> {
        self.operations.borrow().clone()
    }
}

impl DownloadProgress for RecordingDownloadProgress {
    fn report(&self, event: DownloadProgressEvent<'_>) {
        self.events.borrow_mut().push(match event {
            DownloadProgressEvent::Started { artifact } => {
                format!(
                    "started {} {} {} total={}",
                    artifact.resource_name(),
                    artifact.track(),
                    artifact.artifact_version(),
                    artifact.size()
                )
            }
            DownloadProgressEvent::Advanced {
                artifact,
                downloaded_bytes,
            } => {
                format!(
                    "advanced {} {} {} downloaded={}/{}",
                    artifact.resource_name(),
                    artifact.track(),
                    artifact.artifact_version(),
                    downloaded_bytes,
                    artifact.size()
                )
            }
            DownloadProgressEvent::Finished {
                artifact,
                downloaded_bytes,
            } => {
                format!(
                    "finished {} {} {} downloaded={}/{}",
                    artifact.resource_name(),
                    artifact.track(),
                    artifact.artifact_version(),
                    downloaded_bytes,
                    artifact.size()
                )
            }
        });
    }

    fn operation_started(&self, operation: ResourceOperation<'_>) {
        self.operations
            .borrow_mut()
            .push(format!("{} started", resource_operation_name(operation)));
    }

    fn operation_finished(&self, event: ResourceOperationEvent<'_, '_>) {
        let operation = resource_operation_name(event.operation);
        let outcome = match event.outcome {
            ResourceOperationOutcome::Succeeded => "succeeded".to_owned(),
            ResourceOperationOutcome::Failed => "failed".to_owned(),
            ResourceOperationOutcome::Skipped => "skipped".to_owned(),
            ResourceOperationOutcome::Fallback { reason } => format!("fallback: {reason}"),
        };
        self.operations
            .borrow_mut()
            .push(format!("{operation} {outcome}"));
    }
}

fn resource_operation_name(operation: ResourceOperation<'_>) -> String {
    match operation {
        ResourceOperation::Manifest => "manifest".to_owned(),
        ResourceOperation::Download(artifact) => format!(
            "download {}:{}:{}",
            artifact.resource_name(),
            artifact.track(),
            artifact.artifact_version()
        ),
        ResourceOperation::Install(artifact) => format!(
            "install {}:{}:{}",
            artifact.resource_name(),
            artifact.track(),
            artifact.artifact_version()
        ),
    }
}

fn fixture_artifact(version: &str, marker: &str) -> Result<FixtureArtifact> {
    fixture_artifact_with_entries(
        version,
        &[("bin/pv-fake-resource", &format!("fake resource {marker}"))],
    )
}

fn revoked_fixture_artifact(version: &str, marker: &str, reason: &str) -> Result<FixtureArtifact> {
    let mut artifact = fixture_artifact(version, marker)?;
    artifact.revoked_reason = Some(reason.to_string());

    Ok(artifact)
}

fn runtime_fixture_artifact(
    resource_name: &str,
    version: &str,
    executable_path: &str,
    marker: &str,
) -> Result<FixtureArtifact> {
    fixture_artifact_for(
        resource_name,
        version,
        "darwin-arm64",
        &[(executable_path, marker)],
    )
}

fn composer_fixture_artifact(version: &str, marker: &str) -> Result<FixtureArtifact> {
    fixture_artifact_for(
        "composer",
        version,
        "any",
        &[("composer.phar", &format!("composer {marker}"))],
    )
}

fn fixture_artifact_with_entries(
    version: &str,
    entries: &[(&str, &str)],
) -> Result<FixtureArtifact> {
    fixture_artifact_for("redis", version, "darwin-arm64", entries)
}

fn fixture_artifact_for(
    resource_name: &str,
    version: &str,
    platform: &str,
    entries: &[(&str, &str)],
) -> Result<FixtureArtifact> {
    let root = format!("{resource_name}-{version}-{platform}");
    let bytes = fixture_archive_bytes(&root, entries)?;
    let sha256 = sha256_hex(&bytes);

    Ok(FixtureArtifact {
        resource_name: resource_name.to_string(),
        version: version.to_string(),
        platform: platform.to_string(),
        bytes,
        sha256,
        revoked_reason: None,
    })
}

fn fixture_archive_bytes(root: &str, entries: &[(&str, &str)]) -> Result<Vec<u8>> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);

    for (path, content) in entries {
        let path = format!("{root}/{path}");
        let mut header = Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, path, content.as_bytes())?;
    }

    let encoder = builder.into_inner()?;
    Ok(encoder.finish()?)
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);

    for byte in digest {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }

    hex
}

fn manifest_with_artifacts(artifacts: &[&FixtureArtifact]) -> String {
    manifest_with_tracks(&[("7.2", artifacts)])
}

fn manifest_with_tracks(tracks: &[(&str, &[&FixtureArtifact])]) -> String {
    let tracks = tracks
        .iter()
        .map(|(track, artifacts)| manifest_track(track, artifacts.to_vec()))
        .collect::<Vec<_>>();

    manifest_with_resources(&[manifest_resource("redis", "7.2", tracks)])
}

fn manifest_resource<'a>(
    name: &'a str,
    default_track: &'a str,
    tracks: Vec<ManifestTrackFixture<'a>>,
) -> ManifestResourceFixture<'a> {
    ManifestResourceFixture {
        name,
        default_track,
        tracks,
    }
}

fn manifest_track<'a>(
    name: &'a str,
    artifacts: Vec<&'a FixtureArtifact>,
) -> ManifestTrackFixture<'a> {
    ManifestTrackFixture { name, artifacts }
}

fn manifest_with_resources(resources: &[ManifestResourceFixture<'_>]) -> String {
    let resources = resources
        .iter()
        .map(|resource| {
            let tracks = resource
                .tracks
                .iter()
                .map(manifest_track_json)
                .collect::<Vec<_>>()
                .join(",");

            format!(
                r#"{{
      "name": "{}",
      "default_track": "{}",
      "tracks": [
        {tracks}
      ]
    }}"#,
                resource.name, resource.default_track,
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!(
        r#"
{{
  "schema_version": 1,
  "minimum_pv_version": "0.1.0",
  "resources": [
    {resources}
  ]
}}
"#
    )
}

fn manifest_track_json(track: &ManifestTrackFixture<'_>) -> String {
    let artifacts = track
        .artifacts
        .iter()
        .map(|artifact| {
            let revocation = artifact
                .revoked_reason
                .as_ref()
                .map_or_else(String::new, |reason| {
                    format!(
                        r#",
              "revoked": true,
              "revocation_reason": "{reason}""#
                    )
                });

            format!(
                r#"{{
              "artifact_version": "{}",
              "upstream_version": "{}",
              "pv_build_revision": "1",
              "platform": "{}",
              "url": "https://artifacts.example.test/{}-{}-{}.tar.gz",
              "sha256": "{}",
              "size": {},
              "published_at": "{}"{revocation}
            }}"#,
                artifact.version,
                artifact.version.trim_end_matches("-pv1"),
                artifact.platform,
                artifact.resource_name,
                artifact.version,
                artifact.platform,
                artifact.sha256,
                artifact.bytes.len(),
                published_at_for(&artifact.version),
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!(
        r#"{{
          "name": "{}",
          "artifacts": [
            {artifacts}
          ]
        }}"#,
        track.name,
    )
}

fn published_at_for(version: &str) -> &'static str {
    match version {
        "1.0.0-pv1" => "2026-05-25T16:30:00Z",
        "1.0.1-pv1" => "2026-05-26T16:00:00Z",
        "2.8.0-pv1" => "2026-05-26T16:30:00Z",
        "2.8.1-pv1" => "2026-05-27T16:30:00Z",
        "2.11.4-pv1" => "2026-05-26T17:30:00Z",
        "2.11.5-pv1" => "2026-05-27T17:30:00Z",
        "8.3.22-pv1" => "2026-05-25T12:30:00Z",
        "8.3.23-pv1" => "2026-05-26T12:30:00Z",
        "8.3.24-pv1" => "2026-05-27T12:30:00Z",
        "8.4.8-pv1" => "2026-05-26T13:30:00Z",
        "8.4.9-pv1" => "2026-05-27T13:30:00Z",
        "7.2.5-pv1" => "2026-05-26T14:30:00Z",
        "7.2.6-pv1" => "2026-05-27T14:30:00Z",
        "7.2.7-pv1" => "2026-05-28T14:30:00Z",
        "8.0.1-pv1" => "2026-05-26T15:30:00Z",
        "8.0.2-pv1" => "2026-05-27T15:30:00Z",
        _ => "2026-05-28T14:30:00Z",
    }
}

const MANIFEST_URL: &str = "https://artifacts.example.test/manifest.json";

#[expect(
    clippy::disallowed_methods,
    reason = "test replaces a prefetched archive to prove install does not hash it again"
)]
fn write_fixture_bytes(path: &Utf8Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)?;

    Ok(())
}

fn release_path(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
    artifact_version: &str,
) -> Utf8PathBuf {
    paths
        .resources()
        .join(resource_name)
        .join(track)
        .join("releases")
        .join(artifact_version)
}

fn current_path(paths: &PvPaths, resource_name: &str, track: &str) -> Utf8PathBuf {
    paths
        .resources()
        .join(resource_name)
        .join(track)
        .join("current")
}

#[expect(
    clippy::disallowed_methods,
    reason = "managed resource command tests inspect fixture filesystem state"
)]
fn path_exists(path: &Utf8Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_metadata) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "managed resource command tests inspect fixture current symlinks"
)]
fn symlink_target(path: &Utf8Path) -> Result<Option<String>> {
    match std::fs::read_link(path) {
        Ok(target) => Ok(Some(target.to_string_lossy().into_owned())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn set_usage_count(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
    usage_count: i64,
) -> Result<()> {
    let mut database = Database::open(paths)?;
    state::testing::transaction(&mut database, |transaction| {
        transaction.execute(
            "UPDATE managed_resource_tracks
            SET usage_count = ?1
            WHERE resource_name = ?2 AND track = ?3",
            (usage_count, resource_name, track),
        )?;

        Ok(())
    })?;

    Ok(())
}
