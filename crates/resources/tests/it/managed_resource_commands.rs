use std::assert_matches;
use std::cell::RefCell;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};

use insta::{Settings, assert_debug_snapshot};
use resources::testing::{
    FixtureArtifact, MANIFEST_URL, ObservedClient, Request, TarEntry, archive_bytes,
    manifest_document, manifest_resource, manifest_track, manifest_with_resources, single_track,
};
use resources::{
    ArtifactManifest, COMPOSER_TRACK, ManagedResourceCommandError, ManagedResourceCommands,
    ManagedResourceUninstallOptions, ManagedResourceUpdateFailure, ManagedResourceUpdateStatus,
    ManifestPolicy::{AllowCached, LatestOnly},
    NoDownloadProgress, PHP_TRACK_DEFAULT_INI, PhpTrackDefaults, ResourceAdapter, ResourceName,
    ResourcesError, TargetPlatform, TrackName, TrackSelector, caddy_adapter, composer_adapter,
    frankenphp_adapter, php_adapter, php_track_defaults, remove_all_releases,
};
use serde_json::json;
use state::testing::{execute, execute_batch, test_home};
use state::{
    Database, JobsLock, ManagedResourceDesiredState, PvPaths, ReleaseChannel, StateError,
    UpdateLock, fs,
};

use crate::download::{OnWaiting, RecordingDownloadProgress, ScriptedClient};

const TARGET: TargetPlatform = TargetPlatform::DarwinArm64;

#[test]
fn releases_are_never_deleted_through_a_symlink() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let release = tempdir.path().join("other/app/web/releases/1");
    fs::ensure_user_dir(&release)?;
    fs::ensure_user_dir(paths.root())?;
    fs::symlink_file(&tempdir.path().join("other"), paths.resources())?;

    remove_all_releases(paths.resources())?;
    assert!(fs::path_is_directory(&release)?);
    Ok(())
}

#[test]
fn managed_resource_commands_install_redis_when_php_has_an_unknown_load_kind() -> Result<()> {
    let (_tempdir, _paths, commands) = test_commands()?;
    let target = TARGET;
    let redis = ResourceAdapter::for_target("redis", TARGET)?;
    let redis_artifact = fixture_artifact("7.2.5-pv1", "redis")?;
    let mut php_artifact = runtime_artifact("php", "8.4.8-pv1", "php 8.4")?;
    unknown_php_extension(&mut php_artifact);
    let manifest = manifest_with_resources(&[
        single_track("php", "8.4", &[&php_artifact]),
        single_track("redis", "7.2", &[&redis_artifact]),
    ]);
    let client = ScriptedClient::default()
        .with_text(&manifest)
        .with_bytes(&redis_artifact.bytes);

    let installed = commands.install(&redis, TrackSelector::Latest, &client)?;
    assert_eq!(installed.artifact_version().as_str(), "7.2.5-pv1");

    let parsed = ArtifactManifest::parse(&manifest)?;
    assert_matches!(
        parsed.select_latest(&ResourceName::new("php")?, &TrackName::new("8.4")?, target),
        Err(ResourcesError::NoInstallableArtifact { .. })
    );
    assert_debug_snapshot!(parsed.warnings());
    assert_matches!(
        ArtifactManifest::parse_strict(&manifest),
        Err(ResourcesError::InvalidManifest { .. })
    );

    Ok(())
}

#[test]
fn redis_repairs_reuses_and_updates_the_installed_release() -> Result<()> {
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    // Start with a broken release. Progress must bracket its removal and promotion.
    let release = paths.resources().join("redis/7.2/releases/7.2.5-pv1");
    let first = fixture_artifact("7.2.5-pv1", "first")?;
    let second = fixture_artifact("7.2.6-pv1", "second")?;
    let executable = adapter.executable_path(&release);
    fs_err::create_dir_all(&executable)?;
    let install_progress = RecordingDownloadProgress::watching(executable);
    let install_client = ObservedClient {
        client: redis_client(&first),
        before: |request: Request<'_>| {
            install_progress.request(match request {
                Request::Text => MANIFEST_URL,
                Request::Download(url) => url,
            })
        },
    };
    let installed = commands.install_with_progress(
        &adapter,
        TrackSelector::Latest,
        &install_client,
        &install_progress,
    )?;

    let cache = paths.downloads().join("manifest.json");
    let current = current_path(&paths, "redis", "7.2");
    assert_eq!(fs::read_dir_paths(paths.downloads())?, [cache.as_path()]);
    let cached_manifest = fs::file_identity(&cache)?;
    let pointer = pv_fs::symlink_metadata(&current)?.ino();
    let client = install_client
        .client
        .with_text(&manifest_with_artifacts(&[&first]));
    let reinstalled = commands.install(&adapter, TrackSelector::Latest, &client)?;
    assert_eq!(client.text_requests(), [MANIFEST_URL, MANIFEST_URL]);
    assert_eq!(client.byte_request_count(), 1);
    assert_eq!(fs::file_identity(&cache)?, cached_manifest);
    assert_eq!(pv_fs::symlink_metadata(&current)?.ino(), pointer);

    let update_progress = RecordingDownloadProgress::default();
    let latest = manifest_with_artifacts(&[&first, &second]);
    let client = client.with_text(&latest).with_bytes(&second.bytes);
    let updated = commands.update(&adapter, &client, &update_progress)?;
    assert_eq!(fs::read_to_string(&cache)?, latest);
    assert_eq!(
        symlink_target(&current)?.as_deref(),
        Some("releases/7.2.6-pv1")
    );
    let listed_after_update = commands.list(Some(adapter.resource_name()))?;
    commands.uninstall(
        adapter.resource_name(),
        updated.installs[0].track(),
        ManagedResourceUninstallOptions::default(),
    )?;
    let listed_after_uninstall = commands.list(Some(adapter.resource_name()))?;
    let state_after_uninstall = Database::open(&paths)?.managed_resource_tracks()?;

    assert_eq!(client.byte_request_count(), 2);
    assert_debug_snapshot!((
        installed,
        install_progress.events(),
        reinstalled,
        updated,
        update_progress.events(),
        listed_after_update,
        listed_after_uninstall,
        state_after_uninstall,
    ));

    Ok(())
}

fn downloaded_archive(paths: &PvPaths) -> Result<Utf8PathBuf> {
    let archives = fs::read_dir_paths(paths.downloads())?
        .into_iter()
        .filter(|path| path.as_str().ends_with(".tar.gz"))
        .collect::<Vec<_>>();
    let [archive]: [_; 1] = archives.try_into().unwrap();
    Ok(archive)
}

fn single_failure(failures: Vec<ManagedResourceUpdateFailure>) -> Box<ManagedResourceCommandError> {
    let [failure]: [_; 1] = failures.try_into().unwrap();
    failure.error
}

#[test]
fn managed_resource_commands_install_uses_prefetched_download_snapshot_without_rehashing()
-> Result<()> {
    let tempdir = tempdir()?;
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let artifact = fixture_artifact("7.2.5-pv1", "original")?;
    let replacement = fixture_artifact("7.2.5-pv1", "replacement")?;
    let manifest = manifest_with_artifacts(&[&artifact]);

    for (home, from_cache, symlinked) in [
        ("fresh", false, false),
        ("cached", true, false),
        ("symlinked", false, true),
    ] {
        let paths = PvPaths::for_home(tempdir.path().join(home));
        let commands = ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TARGET);
        let client = ScriptedClient::default()
            .with_text(&manifest)
            .with_bytes(&artifact.bytes);
        let snapshot = commands.manifest_snapshot(AllowCached, &client, &NoDownloadProgress)?;
        let plan =
            commands.resolve_install_artifact(&adapter, &TrackName::new("7.2")?, &snapshot)?;
        let prefetch = || commands.prefetch_installs([&plan], &client, &NoDownloadProgress);
        if from_cache {
            drop(prefetch());
        }
        assert_eq!(client.byte_request_count(), usize::from(from_cache));
        let batch = prefetch();
        let archive = downloaded_archive(&paths)?;
        assert_eq!(fs_err::read(&archive)?, artifact.bytes);
        fs_err::write(&archive, &replacement.bytes)?;
        if symlinked {
            let target = tempdir.path().join("redirected");
            fs::rename(paths.downloads(), &target)?;
            fs::symlink_file(&target, paths.downloads())?;
        }

        let [install]: [_; 1] = batch
            .install(plan, &NoDownloadProgress)
            .unwrap()
            .try_into()
            .unwrap();
        let installed_content =
            fs::read_to_string(&install.current_artifact_path().join("bin/redis-server"))?;

        assert_eq!(installed_content, "fake resource original", "{home}");
        assert_eq!(client.byte_request_count(), 1);
        assert_eq!(fs::path_entry_exists(&archive)?, symlinked);
    }

    Ok(())
}

#[test]
fn failed_prefetched_install_does_not_record_desired_state() -> Result<()> {
    let (_tempdir, paths, commands) = test_commands()?;
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let artifact = runtime_fixture_artifact("redis", "7.2.5-pv1", "README.md", "invalid")?;
    let client = redis_client(&artifact);
    let snapshot = commands.manifest_snapshot(AllowCached, &client, &NoDownloadProgress)?;
    let plan = commands.resolve_install_artifact(&adapter, &TrackName::new("7.2")?, &snapshot)?;
    let batch = commands.prefetch_installs([&plan], &client, &NoDownloadProgress);
    let result = batch
        .install(plan, &NoDownloadProgress)
        .map_err(|failures| *single_failure(failures));

    assert_matches!(
        result,
        Err(ManagedResourceCommandError::Resources(
            ResourcesError::InvalidArtifactLayout { .. }
        ))
    );
    assert!(
        Database::open(&paths)?
            .managed_resource_tracks()?
            .is_empty()
    );
    assert_eq!(fs_err::read(downloaded_archive(&paths)?)?, artifact.bytes);

    Ok(())
}

#[test]
fn managed_resource_commands_install_rolls_back_artifact_when_installed_state_write_fails()
-> Result<()> {
    let (_tempdir, paths, commands) = test_commands()?;
    let adapter = caddy_adapter()?;
    let artifact = runtime_artifact("caddy", "2.10.2-pv1", "caddy")?;
    let manifest = manifest_with_resources(&[single_track("caddy", "2", &[&artifact])]);
    let client = ScriptedClient::default()
        .with_text(&manifest)
        .with_bytes(&artifact.bytes)
        .with_text(&manifest);
    let mut database = Database::open(&paths)?;
    execute_batch(
        &mut database,
        "CREATE TRIGGER fail_caddy_installed_state
            BEFORE UPDATE OF installed_version ON managed_resource_tracks
            WHEN NEW.resource_name = 'caddy'
            AND NEW.track = '2'
            AND NEW.installed_version IS NOT NULL
            BEGIN
                SELECT RAISE(ABORT, 'forced installed-state failure');
            END;",
    )?;
    drop(database);

    assert_matches!(
        commands.install(&adapter, TrackSelector::Latest, &client),
        Err(ManagedResourceCommandError::State(
            state::StateError::Sqlite(_)
        ))
    );
    assert!(!release_exists(&paths, "2", &artifact)?);
    assert_eq!(symlink_target(&current_path(&paths, "caddy", "2"))?, None);

    let mut database = Database::open(&paths)?;
    execute_batch(&mut database, "DROP TRIGGER fail_caddy_installed_state")?;
    let retried = commands.install(&adapter, TrackSelector::Latest, &client)?;
    assert!(retried.current_artifact_path().join("bin/caddy").is_file());
    assert_eq!(client.byte_request_count(), 1);
    assert_eq!(
        fs::read_dir_paths(paths.downloads())?,
        [paths.downloads().join("manifest.json")]
    );

    Ok(())
}

#[test]
fn direct_changes_leave_the_jobs_lock_free_until_their_downloads_are_done() -> Result<()> {
    let [php, frankenphp] = php_pair()?;
    let composer = composer_fixture_artifact("2.8.1-pv1", "v2")?;
    let old_redis = fixture_artifact("7.2.5-pv1", "old")?;
    let redis = fixture_artifact("7.2.6-pv1", "new")?;
    let manifest = manifest_with_resources(&[
        single_track("php", "8.4", &[&php]),
        single_track("frankenphp", "8.4", &[&frankenphp]),
        single_track("composer", "2", &[&composer]),
        single_track("redis", "7.2", &[&redis]),
    ]);
    let archives = [&php, &frankenphp, &composer, &redis].map(|artifact| {
        let url = artifact.entry["url"].as_str().unwrap();
        (url.to_owned(), artifact.bytes.clone())
    });

    for command in [
        "redis:install",
        "redis:update",
        "php:install",
        "php:use",
        "composer:install",
    ] {
        let (_tempdir, paths, commands) = test_commands()?;
        let adapter = ResourceAdapter::for_target("redis", TARGET)?;
        if command == "redis:update" {
            commands.install(&adapter, TrackSelector::Latest, &redis_client(&old_redis))?;
        }
        let tracks_before = Database::open(&paths)?.managed_resource_tracks()?;
        // A daemon job starts during the download and ends once the command waits for it.
        let job = RefCell::new(None);
        let client = ObservedClient {
            client: ScriptedClient::serving(manifest.clone(), archives.clone()),
            before: |request: Request<'_>| {
                if let Request::Download(_) = request {
                    job.borrow_mut()
                        .get_or_insert_with(|| JobsLock::acquire(&paths).unwrap());
                    // The job must not find anything new to install.
                    let database = Database::open(&paths).unwrap();
                    assert_eq!(
                        database.managed_resource_tracks().unwrap(),
                        tracks_before,
                        "{command}"
                    );
                }
            },
        };
        let progress = OnWaiting(|| drop(job.take()));
        let latest = TrackSelector::Latest;
        match command {
            "redis:install" => {
                commands.install_with_progress(&adapter, latest, &client, &progress)?;
            }
            "redis:update" => {
                commands.update(&adapter, &client, &progress)?;
            }
            "php:install" => {
                commands.install_php_pair(latest, &client, &progress)?;
            }
            "php:use" => {
                let (_pair, lock) = commands.use_php_pair(latest, &client, &progress)?;
                assert_matches!(
                    JobsLock::acquire(&paths),
                    Err(StateError::CoordinationLockHeld { .. })
                );
                drop(lock);
            }
            _ => {
                commands.install_composer_with_php_pair(latest, &client, &progress)?;
            }
        }
        drop(JobsLock::acquire(&paths)?);
        assert_ne!(
            Database::open(&paths)?.managed_resource_tracks()?,
            tracks_before,
            "{command}"
        );
    }

    Ok(())
}

#[test]
fn redis_update_leaves_tracks_alone_that_change_during_its_download() -> Result<()> {
    let (_tempdir, paths, commands) = test_commands()?;
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let old = fixture_artifact("7.2.5-pv1", "old")?;
    let new = fixture_artifact("7.2.6-pv1", "new")?;
    let installed = commands.install(&adapter, TrackSelector::Latest, &redis_client(&old))?;
    // The update's manifest doesn't have this track.
    let other = fixture_artifact("7.4.1-pv1", "other")?;
    let other_client = ScriptedClient::default()
        .with_text(&manifest_with_tracks(&[
            ("7.2", &[&new]),
            ("7.4", &[&other]),
        ]))
        .with_bytes(&other.bytes);
    let client = ObservedClient {
        client: redis_client(&new),
        before: |request: Request<'_>| {
            if let Request::Download(_) = request {
                let other_track = TrackSelector::parse("7.4").unwrap();
                commands
                    .install(&adapter, other_track, &other_client)
                    .unwrap();
                commands
                    .uninstall(
                        adapter.resource_name(),
                        installed.track(),
                        ManagedResourceUninstallOptions::default(),
                    )
                    .unwrap();
            }
        },
    };

    let update = commands.update(&adapter, &client, &NoDownloadProgress)?;

    assert!(update.installs.is_empty());
    let record = Database::open(&paths)?.managed_resource_track("redis", "7.2")?;
    assert_eq!(record.desired_state, ManagedResourceDesiredState::Removed);
    assert!(!release_exists(&paths, "7.2", &new)?);

    Ok(())
}

#[test]
fn failed_redis_download_leaves_the_install_for_reconciliation() -> Result<()> {
    for pv_updates in [false, true] {
        let (_tempdir, paths, commands) = test_commands()?;
        let adapter = ResourceAdapter::for_target("redis", TARGET)?;
        let artifact = fixture_artifact("7.2.5-pv1", "first")?;
        let update = RefCell::new(None);
        let client = ObservedClient {
            client: ScriptedClient::default()
                .with_text(&manifest_with_artifacts(&[&artifact]))
                .with_bytes(b"corrupt"),
            before: |request: Request<'_>| {
                if pv_updates && let Request::Download(_) = request {
                    update.replace(Some(UpdateLock::acquire(&paths).unwrap()));
                }
            },
        };

        assert_matches!(
            commands.install(&adapter, TrackSelector::Latest, &client),
            Err(ManagedResourceCommandError::Resources(
                ResourcesError::ArtifactChecksumMismatch { .. }
            ))
        );
        let tracks = Database::open(&paths)?.managed_resource_tracks()?;
        if pv_updates {
            assert!(tracks.is_empty());
            continue;
        }
        assert_matches!(
            tracks.as_slice(),
            [record] if record.desired_state == ManagedResourceDesiredState::Installed
                && record.installed_version.is_none()
        );
    }

    Ok(())
}

#[test]
fn redis_install_stops_for_a_pv_update_and_keeps_its_download() -> Result<()> {
    let (_tempdir, paths, commands) = test_commands()?;
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let update = RefCell::new(None);
    let client = ObservedClient {
        client: redis_client(&artifact).with_text(&manifest_with_artifacts(&[&artifact])),
        before: |request: Request<'_>| {
            if let Request::Download(_) = request {
                update.replace(Some(UpdateLock::acquire(&paths).unwrap()));
            }
        },
    };

    assert_matches!(
        commands.install(&adapter, TrackSelector::Latest, &client),
        Err(ManagedResourceCommandError::State(
            StateError::CoordinationLockHeld { path }
        )) if path == paths.update_lock()
    );
    assert!(
        Database::open(&paths)?
            .managed_resource_tracks()?
            .is_empty()
    );

    drop(update.take());
    commands.install(&adapter, TrackSelector::Latest, &client)?;
    assert_eq!(client.client.byte_request_count(), 1);

    Ok(())
}

#[test]
fn redis_update_failures_keep_the_installed_track() -> Result<()> {
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let first_artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let client = redis_client(&first_artifact);
    let installed = commands.install(&adapter, TrackSelector::Latest, &client)?;
    let listed = commands.list(Some(adapter.resource_name()))?;
    let current = current_path(&paths, "redis", "7.2");
    let target = symlink_target(&current)?;

    let broken = runtime_fixture_artifact("redis", "7.2.6-pv1", "README.md", "broken")?;
    let client = client
        .with_text(&manifest_with_artifacts(&[&first_artifact, &broken]))
        .with_bytes(&broken.bytes);
    let invalid = commands.update(&adapter, &client, &NoDownloadProgress);
    assert_eq!(symlink_target(&current)?, target);
    assert_eq!(commands.list(Some(adapter.resource_name()))?, listed);
    assert_eq!(client.byte_request_count(), 2);

    let second_artifact = fixture_artifact("8.0.1-pv1", "8.0")?;
    let second_manifest =
        manifest_with_resources(&[single_track("redis", "8.0", &[&second_artifact])]);
    let client = client
        .with_text(&second_manifest)
        .with_text(&second_manifest)
        .with_bytes(&second_artifact.bytes);
    fs::remove_file(&current)?;

    let checked = commands.check_updates(&client)?;
    let failed_update = commands.update(&adapter, &client, &NoDownloadProgress);
    let snapshot = commands.manifest_snapshot(AllowCached, &client, &NoDownloadProgress)?;
    let download_client = ScriptedClient::default().with_bytes(&second_artifact.bytes);
    let failed_prefetched_update = commands.update_all_installed(
        std::slice::from_ref(&adapter),
        &snapshot,
        &download_client,
        &NoDownloadProgress,
    );
    assert_eq!(commands.list(Some(adapter.resource_name()))?, listed);
    assert!(fs::path_entry_exists(installed.current_artifact_path())?);
    assert_eq!(client.byte_request_count(), 2);
    assert_eq!(download_client.byte_request_count(), 0);
    assert_debug_snapshot!((
        installed,
        invalid,
        checked,
        failed_update,
        failed_prefetched_update,
        listed
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_report_revoked_latest_fallback() -> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let fallback_artifact = fixture_artifact("7.2.6-pv1", "fallback")?;
    let revoked_artifact = fixture_artifact("7.2.7-pv1", "revoked")?.revoked("bad package");
    let manifest = manifest_with_artifacts(&[&fallback_artifact, &revoked_artifact]);
    let client = ScriptedClient::default()
        .with_text(&manifest)
        .with_bytes(&fallback_artifact.bytes);
    let snapshot = commands.manifest_snapshot(AllowCached, &client, &NoDownloadProgress)?;
    let plan = commands.resolve_install_artifact(&adapter, &TrackName::new("7.2")?, &snapshot)?;
    let batch = commands.prefetch_installs([&plan], &client, &NoDownloadProgress);
    let [installed]: [_; 1] = batch
        .install(plan, &NoDownloadProgress)
        .unwrap()
        .try_into()
        .unwrap();

    assert_debug_snapshot!(installed);

    Ok(())
}

#[test]
fn managed_resource_commands_update_all_installed_tracks_from_one_manifest_refresh() -> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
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
    let client = ScriptedClient::default()
        .with_text(&initial_manifest)
        .with_bytes(&first_72_artifact.bytes)
        .with_text(&initial_manifest)
        .with_bytes(&first_80_artifact.bytes)
        .with_text(&updated_manifest)
        .with_bytes(&second_72_artifact.bytes)
        .with_bytes(&second_80_artifact.bytes);

    commands.install(&adapter, TrackSelector::Latest, &client)?;
    commands.install(
        &adapter,
        TrackSelector::Track(TrackName::new("8.0")?),
        &client,
    )?;
    let updated = commands.update(&adapter, &client, &NoDownloadProgress)?;
    let listed_after_update = commands.list(Some(adapter.resource_name()))?;
    let manifest_request_count = client.text_request_count();

    assert_debug_snapshot!((updated, listed_after_update, manifest_request_count,));

    Ok(())
}

#[test]
fn prefetched_update_reports_blockers_and_retries_both_tracks_with_one_download() -> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let mailpit = ResourceAdapter::for_target("mailpit", TARGET)?;
    let redis = ResourceAdapter::for_target("redis", TARGET)?;
    let rustfs = ResourceAdapter::for_target("rustfs", TARGET)?;
    let first_mailpit = runtime_artifact("mailpit", "1.0.0-pv1", "mailpit first")?;
    let second_mailpit = runtime_artifact("mailpit", "1.0.1-pv1", "mailpit second")?;
    let first_72_artifact = fixture_artifact("7.2.5-pv1", "7.2 first")?;
    let first_80_artifact = fixture_artifact("8.0.1-pv1", "8.0 first")?;
    let shared_artifact = fixture_artifact("7.2.6-pv1", "shared")?;
    let rustfs_artifact = runtime_artifact("rustfs", "1.0.0-pv1", "rustfs first")?;
    let initial_manifest = manifest_with_resources(&[
        single_track("mailpit", "1.0", &[&first_mailpit]),
        manifest_resource(
            "redis",
            "7.2",
            vec![
                manifest_track("7.2", &[&first_72_artifact]),
                manifest_track("8.0", &[&first_80_artifact]),
            ],
        ),
        single_track("rustfs", "1.0", &[&rustfs_artifact]),
    ]);
    for (adapter, track, artifact) in [
        (&mailpit, "1.0", &first_mailpit),
        (&redis, "7.2", &first_72_artifact),
        (&redis, "8.0", &first_80_artifact),
        (&rustfs, "1.0", &rustfs_artifact),
    ] {
        let client = ScriptedClient::default()
            .with_text(&initial_manifest)
            .with_bytes(&artifact.bytes);
        commands.install(
            adapter,
            TrackSelector::Track(TrackName::new(track)?),
            &client,
        )?;
    }

    let updated_manifest = manifest_with_resources(&[
        single_track("mailpit", "1.0", &[&first_mailpit, &second_mailpit]),
        manifest_resource(
            "redis",
            "7.2",
            vec![
                manifest_track("7.2", &[&first_72_artifact, &shared_artifact]),
                manifest_track("8.0", &[&first_80_artifact, &shared_artifact]),
            ],
        ),
    ]);
    let manifest_client = ScriptedClient::default()
        .with_text(&updated_manifest)
        .with_text(&updated_manifest);
    let checked = commands.check_updates(&manifest_client)?;
    let checked_rustfs = checked
        .tracks
        .iter()
        .find(|track| track.resource == rustfs.resource_name().as_str())
        .context("expected a RustFS update check")?;
    assert_eq!(checked_rustfs.status, ManagedResourceUpdateStatus::Blocked);
    let check_reason = checked_rustfs
        .reason
        .as_deref()
        .context("expected a RustFS blocker reason")?;
    let snapshot =
        commands.manifest_snapshot(AllowCached, &manifest_client, &NoDownloadProgress)?;
    // Mailpit succeeds, but the same bytes are wrong for the shared Redis archive.
    let download_client = ScriptedClient::default()
        .with_bytes(&second_mailpit.bytes)
        .with_bytes(&second_mailpit.bytes);
    let result = commands.update_all_installed(
        &[mailpit, rustfs, redis.clone()],
        &snapshot,
        &download_client,
        &NoDownloadProgress,
    );
    let Err(ManagedResourceCommandError::PartialUpdate { source, update }) = result else {
        bail!("expected a partial update with failed shared Redis download");
    };
    assert_eq!(
        update.blocked_tracks,
        [format!("rustfs 1.0: blocked ({check_reason})")]
    );
    assert_debug_snapshot!(
        "shared_download_partial_update",
        (
            &source,
            &update,
            download_client.byte_request_count(),
            commands.list(None)?
        )
    );
    let retry = ScriptedClient::default().with_bytes(&shared_artifact.bytes);
    let updated =
        commands.update_all_installed(&[redis], &snapshot, &retry, &NoDownloadProgress)?;
    let tracks = updated
        .installs
        .iter()
        .map(|install| install.track().as_str())
        .collect::<Vec<_>>();
    assert_eq!(tracks, ["7.2", "8.0"]);
    assert_eq!(retry.byte_request_count(), 1);
    Ok(())
}

#[test]
fn managed_resource_commands_update_without_installed_tracks_does_not_refresh_manifest()
-> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let client = ScriptedClient::default();

    let updated = commands.update(&adapter, &client, &NoDownloadProgress)?;
    assert_debug_snapshot!((updated, client.text_request_count()));

    Ok(())
}

#[test]
fn managed_resource_commands_check_updates_is_read_only() -> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let first_artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let second_artifact = fixture_artifact("7.2.6-pv1", "second")?;
    let first_manifest = manifest_with_artifacts(&[&first_artifact]);
    let [php_current, frankenphp_current] = php_artifacts("8.4.8-pv1", "8.4.8")?;
    let [mut php_new, frankenphp_new] = php_artifacts("8.4.9-pv1", "8.4.9")?;
    unknown_php_extension(&mut php_new);
    let manifest = |frankenphp: &FixtureArtifact| {
        manifest_with_resources(&[
            single_track("redis", "7.2", &[&first_artifact, &second_artifact]),
            single_track("php", "8.4", &[&php_current, &php_new]),
            single_track("frankenphp", "8.4", &[frankenphp, &frankenphp_new]),
        ])
    };
    let second_manifest = manifest(&frankenphp_current);
    let revoked_manifest = manifest(&frankenphp_current.clone().revoked("bad build"));
    let client = ScriptedClient::default()
        .with_text(&first_manifest)
        .with_bytes(&first_artifact.bytes)
        .with_text(&second_manifest)
        .with_bytes(&php_current.bytes)
        .with_bytes(&frankenphp_current.bytes)
        .with_text(&second_manifest)
        .with_text(&revoked_manifest);

    commands.install(&adapter, TrackSelector::Latest, &client)?;
    commands.install_php_pair(TrackSelector::Latest, &client, &NoDownloadProgress)?;
    let listed_before_check = commands.list(None)?;
    assert_debug_snapshot!(
        "managed_resource_commands_before_update_checks",
        listed_before_check
    );
    for case in [
        "managed_resource_commands_check_updates_is_read_only",
        "managed_resource_commands_check_revoked_php_pair_without_replacement",
    ] {
        let checked = commands.check_updates(&client)?;
        assert_eq!(commands.list(None)?, listed_before_check);
        assert_debug_snapshot!(
            case,
            (
                checked,
                client.text_request_count(),
                client.byte_request_count(),
            )
        );
    }

    Ok(())
}

#[test]
fn managed_resource_commands_check_updates_reports_manifest_blockers() -> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let installed = fixture_artifact("7.2.5-pv1", "installed")?;
    let install_client = redis_client(&installed);
    commands.install(&adapter, TrackSelector::Latest, &install_client)?;
    let mut incompatible_manifest: serde_json::Value = serde_json::from_str(
        &manifest_with_artifacts(&[&fixture_artifact("7.2.6-pv1", "new")?]),
    )?;
    incompatible_manifest["minimum_pv_version"] = "999.0.0".into();
    let revoked = fixture_artifact("7.2.5-pv1", "installed")?.revoked("bad package");
    let mut older = fixture_artifact("7.2.4-pv1", "older")?;
    older.entry["published_at"] = json!("2026-05-22T14:30:00Z");
    for (case, manifest) in [
        (
            "managed_resource_commands_check_updates_marks_installed_tracks_blocked_by_newer_pv",
            incompatible_manifest.to_string(),
        ),
        (
            "managed_resource_commands_check_updates_reports_revoked_redis_without_replacement",
            manifest_with_artifacts(&[&revoked]),
        ),
        (
            "revoked_install_with_only_an_older_fallback",
            manifest_with_artifacts(&[&older, &revoked]),
        ),
    ] {
        let client = ScriptedClient::default().with_text(&manifest);
        let checked = commands.check_updates(&client)?;
        assert_debug_snapshot!(case, checked);
    }

    Ok(())
}

#[test]
fn managed_resource_commands_skip_artifacts_that_require_newer_pv() -> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let redis = ResourceAdapter::for_target("redis", TARGET)?;
    let mailpit = ResourceAdapter::for_target("mailpit", TARGET)?;
    let redis_old = fixture_artifact("7.2.5-pv1", "compatible")?;
    let mut redis_new = fixture_artifact("7.2.6-pv1", "future")?;
    redis_new.entry["minimum_pv_version"] = "998.0.0".into();
    redis_new.entry["url"] = json!({"future_encoding": true});
    let mut redis_latest = fixture_artifact("7.2.7-pv1", "latest")?;
    redis_latest.entry["minimum_pv_version"] = "999.0.0".into();
    let mailpit_artifact = runtime_artifact("mailpit", "1.0.0-pv1", "mail")?;
    let manifest = |redis_artifacts: Vec<&FixtureArtifact>| {
        manifest_with_resources(&[
            single_track("redis", "7.2", &redis_artifacts),
            single_track("mailpit", "1", &[&mailpit_artifact]),
        ])
    };

    let blocked_manifest = manifest(vec![&redis_new, &redis_latest]);
    let fallback_manifest = manifest(vec![&redis_old, &redis_new, &redis_latest]);
    assert_matches!(
        ArtifactManifest::parse_strict(&blocked_manifest),
        Err(ResourcesError::InvalidManifest { .. })
    );
    let client = ScriptedClient::default()
        .with_text(&blocked_manifest)
        .with_text(&blocked_manifest)
        .with_bytes(&mailpit_artifact.bytes)
        .with_text(&fallback_manifest)
        .with_bytes(&redis_old.bytes)
        .with_text(&blocked_manifest);

    let blocked = commands.install(&redis, TrackSelector::Latest, &client);
    let Err(ManagedResourceCommandError::Resources(error)) = blocked else {
        bail!("expected a resource version error, got {blocked:?}");
    };
    assert_matches!(error, ResourcesError::ArtifactRequiresNewerPv { .. });
    assert_eq!(error.to_string(), "needs PV 998.0.0; run `pv update`");

    let mailpit_install = commands.install(&mailpit, TrackSelector::Latest, &client)?;
    assert_eq!(mailpit_install.artifact_version().as_str(), "1.0.0-pv1");

    let redis_install = commands.install(&redis, TrackSelector::Latest, &client)?;
    assert_eq!(redis_install.artifact_version().as_str(), "7.2.5-pv1");

    let checked = commands.check_updates(&client)?;
    assert_debug_snapshot!(checked);
    assert_eq!(client.byte_request_count(), 2);

    Ok(())
}

#[test]
fn managed_resource_commands_install_php_pair_resolves_latest_once_for_both_resources() -> Result<()>
{
    let tempdir = tempdir()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let [php_84_artifact, frankenphp_84_artifact] = php_pair()?;
    let frankenphp_83_artifact = runtime_artifact("frankenphp", "8.3.22-pv1", "frankenphp 8.3")?;
    let [mut php_new, frankenphp_new] = php_artifacts("8.4.9-pv1", "8.4.9")?;
    unknown_php_extension(&mut php_new);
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
        let commands = ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TARGET);
        let manifest = manifest_with_resources(&[
            single_track("php", "8.4", &php_artifacts),
            manifest_resource(
                "frankenphp",
                "8.3",
                vec![
                    manifest_track("8.3", &[&frankenphp_83_artifact]),
                    manifest_track("8.4", &frankenphp_artifacts),
                ],
            ),
        ]);
        let client = ScriptedClient::default()
            .with_text(&manifest)
            .with_bytes(&php_84_artifact.bytes)
            .with_bytes(&frankenphp_84_artifact.bytes);

        let progress = RecordingDownloadProgress::default();
        let installed = commands.install_php_pair(TrackSelector::Latest, &client, &progress)?;
        assert_eq!(client.text_request_count(), 1);
        assert_eq!(
            installed.php.artifact_version().as_str(),
            "8.4.8-pv1",
            "{name}"
        );
        assert_eq!(
            installed.frankenphp.artifact_version().as_str(),
            "8.4.8-pv1",
            "{name}"
        );

        if name == "different_defaults" {
            let defaults = checked_php_defaults(&paths, installed.php.track().as_str())?;
            assert_debug_snapshot!((
                defaults,
                installed.php,
                installed.frankenphp,
                commands.list(None)?,
                progress.events(),
            ));
        }

        let manifest_client = ScriptedClient::default().with_text(&manifest);
        let refresh =
            commands.manifest_snapshot(LatestOnly, &manifest_client, &NoDownloadProgress)?;
        let client = ScriptedClient::default();
        let update = commands.update_all_installed(&[], &refresh, &client, &NoDownloadProgress)?;
        assert!(update.installs.is_empty(), "{name}");
        assert_eq!(client.byte_request_count(), 0);
    }

    Ok(())
}

fn checked_php_defaults(paths: &PvPaths, track: &str) -> Result<PhpTrackDefaults> {
    let defaults = php_track_defaults(paths, track)?;
    assert_eq!(
        fs::read_to_string(&defaults.php_ini)?,
        PHP_TRACK_DEFAULT_INI
    );
    assert!(fs::path_is_directory(&defaults.conf_dir)?);
    Ok(defaults)
}

#[test]
fn managed_resource_commands_php_pair_second_artifact_failure_rolls_back_php() -> Result<()> {
    let [php_artifact, frankenphp_artifact] = php_pair()?;
    let invalid_frankenphp_artifact = runtime_fixture_artifact(
        "frankenphp",
        "8.4.8-pv1",
        "bin/not-frankenphp",
        "invalid frankenphp 8.4",
    )?;
    let pair_manifest = |frankenphp: &FixtureArtifact| {
        manifest_with_resources(&[
            single_track("php", "8.4", &[&php_artifact]),
            single_track("frankenphp", "8.4", &[frankenphp]),
        ])
    };

    // A prefetched pair whose FrankenPHP archive has the wrong layout.
    let (_prefetched, prefetched_paths, commands) = test_commands()?;
    let client = ScriptedClient::serving(
        pair_manifest(&invalid_frankenphp_artifact),
        [&php_artifact, &invalid_frankenphp_artifact].map(|artifact| {
            (
                artifact.entry["url"].as_str().unwrap().to_owned(),
                artifact.bytes.clone(),
            )
        }),
    );
    let snapshot = commands.manifest_snapshot(AllowCached, &client, &NoDownloadProgress)?;
    let plan = commands.resolve_install_php_pair(&TrackName::new("8.4")?, &snapshot)?;
    let batch = commands.prefetch_installs([&plan], &client, &NoDownloadProgress);
    let prefetched_result = batch
        .install(plan, &NoDownloadProgress)
        .map_err(single_failure);

    // A direct install whose FrankenPHP download fails.
    let (_direct, direct_paths, direct) = test_commands()?;
    let direct_client = ScriptedClient::default()
        .with_text(&pair_manifest(&frankenphp_artifact))
        .with_bytes(&php_artifact.bytes);
    let direct_result =
        direct.install_php_pair(TrackSelector::Latest, &direct_client, &NoDownloadProgress);

    for paths in [&prefetched_paths, &direct_paths] {
        assert!(!release_exists(paths, "8.4", &php_artifact)?);
        assert_eq!(symlink_target(&current_path(paths, "php", "8.4"))?, None);
        assert!(Database::open(paths)?.managed_resource_tracks()?.is_empty());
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
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let php_artifact = runtime_artifact("php", "8.4.8-pv1", "php 8.4")?;
    let frankenphp_artifact = runtime_artifact("frankenphp", "8.3.22-pv1", "frankenphp 8.3")?;
    let manifest = manifest_with_resources(&[
        single_track("php", "8.4", &[&php_artifact]),
        single_track("frankenphp", "8.3", &[&frankenphp_artifact]),
    ]);
    let client = ScriptedClient::default()
        .with_text(&manifest)
        .with_bytes(&php_artifact.bytes);

    let result = commands.install_php_pair(TrackSelector::Latest, &client, &NoDownloadProgress);
    let state_after_failure = Database::open(&paths)?.managed_resource_tracks()?;

    assert_debug_snapshot!((result, state_after_failure, client.byte_request_count(),));

    Ok(())
}

#[test]
fn managed_resource_commands_install_composer_failure_removes_prepared_php_pair() -> Result<()> {
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let pair = php_pair()?;
    let client = php_client(&pair, Some(&composer_fixture_artifact("2.8.1-pv1", "v2")?));
    let [php_artifact, frankenphp_artifact] = pair;

    let result = commands.install_composer_with_php_pair(
        TrackSelector::Latest,
        &client,
        &NoDownloadProgress,
    );
    let state_after_failure = Database::open(&paths)?.managed_resource_tracks()?;
    let php_release_exists = release_exists(&paths, "8.4", &php_artifact)?;
    let frankenphp_release_exists = release_exists(&paths, "8.4", &frankenphp_artifact)?;
    let php_current_target = symlink_target(&current_path(&paths, "php", "8.4"))?;
    let frankenphp_current_target = symlink_target(&current_path(&paths, "frankenphp", "8.4"))?;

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
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let composer = composer_fixture_artifact("2.8.1-pv1", "v2")?;
    let client = php_client(&php_pair()?, Some(&composer)).with_bytes(&composer.bytes);

    let installed = commands.install_composer_with_php_pair(
        TrackSelector::Latest,
        &client,
        &NoDownloadProgress,
    )?;
    let defaults = checked_php_defaults(&paths, installed.php_pair.php.track().as_str())?;
    assert_debug_snapshot!((installed, defaults));
    Ok(())
}

#[test]
fn managed_resource_commands_update_php_pairs_uses_installed_track_union_and_one_manifest_refresh()
-> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let php_adapter = php_adapter()?;
    let frankenphp_adapter = frankenphp_adapter()?;
    let old_83 = php_artifacts("8.3.23-pv1", "8.3")?;
    let old_84 = php_pair()?;
    let new_83 = php_artifacts("8.3.24-pv1", "8.3 update")?;
    let new_84 = php_artifacts("8.4.9-pv1", "8.4 update")?;
    let manifest = |versions: usize| {
        let resources = [0, 1].map(|index| {
            manifest_resource(
                &old_83[index].resource_name,
                "8.4",
                vec![
                    manifest_track("8.3", &[&old_83[index], &new_83[index]][..versions]),
                    manifest_track("8.4", &[&old_84[index], &new_84[index]][..versions]),
                ],
            )
        });
        manifest_with_resources(&resources)
    };
    let initial = manifest(1);
    // Only PHP 8.4 and FrankenPHP 8.3 are installed. Updating must complete both pairs.
    let client = ScriptedClient::default()
        .with_text(&initial)
        .with_bytes(&old_84[0].bytes)
        .with_text(&initial)
        .with_bytes(&old_83[1].bytes)
        .with_text(&manifest(2))
        .with_bytes(&new_83[0].bytes)
        .with_bytes(&new_83[1].bytes)
        .with_bytes(&new_84[0].bytes)
        .with_bytes(&new_84[1].bytes);

    commands.install(&php_adapter, TrackSelector::Latest, &client)?;
    commands.install(
        &frankenphp_adapter,
        TrackSelector::Track(TrackName::new("8.3")?),
        &client,
    )?;
    let manifest_requests_before_update = client.text_request_count();
    let snapshot = commands.manifest_snapshot(LatestOnly, &client, &NoDownloadProgress)?;
    let updated = commands.update_php_pairs(&snapshot, &client, &NoDownloadProgress)?;
    let listed_after_update = commands.list(None)?;
    let manifest_refreshes_during_update =
        client.text_request_count() - manifest_requests_before_update;

    assert_debug_snapshot!((
        updated.installs,
        listed_after_update,
        manifest_refreshes_during_update,
    ));

    Ok(())
}

#[test]
fn managed_resource_commands_update_php_pairs_preserves_existing_php_ini() -> Result<()> {
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let pair = php_pair()?;
    let [new_php, new_frankenphp] = php_artifacts("8.4.9-pv1", "8.4 update")?;
    let updated_manifest = manifest_with_resources(&[
        single_track("php", "8.4", &[&pair[0], &new_php]),
        single_track("frankenphp", "8.4", &[&pair[1], &new_frankenphp]),
    ]);
    let client = php_client(&pair, None)
        .with_text(&updated_manifest)
        .with_bytes(&new_php.bytes)
        .with_bytes(&new_frankenphp.bytes);

    commands.install_php_pair(TrackSelector::Latest, &client, &NoDownloadProgress)?;
    let defaults = checked_php_defaults(&paths, "8.4")?;
    fs::write_sensitive_file(&defaults.php_ini, "memory_limit = 768M\n")?;

    let snapshot = commands.manifest_snapshot(LatestOnly, &client, &NoDownloadProgress)?;
    let updated = commands.update_php_pairs(&snapshot, &client, &NoDownloadProgress)?;

    assert_eq!(
        fs::read_to_string(&defaults.php_ini)?,
        "memory_limit = 768M\n"
    );
    assert_debug_snapshot!(updated.installs);

    Ok(())
}

#[test]
fn update_php_pair_failures_preserve_installed_state() -> Result<()> {
    let pair = php_pair()?;
    let [php_artifact, frankenphp] = &pair;
    let [php_update_artifact, update] = php_artifacts("8.4.9-pv1", "8.4 update")?;
    let decoy = runtime_artifact("frankenphp", "8.3.23-pv1", "frankenphp 8.3")?;
    for (case, frankenphp_track) in [
        (
            "managed_resource_commands_update_php_pairs_preflights_all_pairs_before_mutation",
            single_track("frankenphp", "8.3", &[&decoy]),
        ),
        (
            "managed_resource_commands_update_php_pairs_second_artifact_failure_preserves_pair_state",
            single_track("frankenphp", "8.4", &[frankenphp, &update]),
        ),
    ] {
        let (tempdir, paths, commands) = test_commands()?;
        let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
        let update_manifest = manifest_with_resources(&[
            single_track("php", "8.4", &[php_artifact, &php_update_artifact]),
            frankenphp_track,
        ]);
        // No response for the second update download. Preflight must fail before either download.
        let client = php_client(&pair, None)
            .with_text(&update_manifest)
            .with_bytes(&php_update_artifact.bytes);

        commands.install_php_pair(TrackSelector::Latest, &client, &NoDownloadProgress)?;
        let state_before_update = Database::open(&paths)?.managed_resource_tracks()?;
        let byte_downloads_before_update = client.byte_request_count();
        let snapshot = commands.manifest_snapshot(LatestOnly, &client, &NoDownloadProgress)?;
        let result = commands.update_php_pairs(&snapshot, &client, &NoDownloadProgress);
        assert_eq!(
            Database::open(&paths)?.managed_resource_tracks()?,
            state_before_update,
            "{case}"
        );
        let byte_downloads_during_update =
            client.byte_request_count() - byte_downloads_before_update;
        let old_php_release_exists = release_exists(&paths, "8.4", php_artifact)?;
        let new_php_release_exists = release_exists(&paths, "8.4", &php_update_artifact)?;
        let php_current_target = symlink_target(&current_path(&paths, "php", "8.4"))?;

        assert_debug_snapshot!(
            case,
            (
                result,
                state_before_update,
                old_php_release_exists,
                new_php_release_exists,
                php_current_target,
                byte_downloads_during_update,
            )
        );
    }
    Ok(())
}

#[test]
fn php_pair_rollback_preserves_a_pending_uninstall() -> Result<()> {
    let (_tempdir, paths, commands) = test_commands()?;
    let previous = commands.install_php_pair(
        TrackSelector::Latest,
        &php_client(&php_pair()?, None),
        &NoDownloadProgress,
    )?;
    let client = php_client(&php_artifacts("8.4.9-pv1", "8.4 update")?, None);
    let manifest = commands.manifest_snapshot(LatestOnly, &client, &NoDownloadProgress)?;
    let mut update = commands.update_php_pairs(&manifest, &client, &NoDownloadProgress)?;

    // An uninstall can record intent while the daemon is validating the new worker.
    commands.uninstall(
        previous.php.resource_name(),
        previous.php.track(),
        ManagedResourceUninstallOptions {
            prune: true,
            force: true,
        },
    )?;
    assert!(update.rollback_php_pair(&paths, "8.4", &manifest, TARGET)?);

    let database = Database::open(&paths)?;
    for install in [previous.php, previous.frankenphp] {
        let record = database.managed_resource_track(install.resource_name().as_str(), "8.4")?;
        assert_eq!(record.desired_state, ManagedResourceDesiredState::Removed);
        assert!(record.removal_prune && record.removal_force);
        assert_eq!(
            record.installed_version.as_deref(),
            Some(install.artifact_version().as_str())
        );
        assert_eq!(
            record.current_artifact_path.as_deref(),
            Some(install.current_artifact_path())
        );
    }
    Ok(())
}

#[test]
fn php_pair_removal_is_atomic_and_requires_force_when_in_use() -> Result<()> {
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let [php, frankenphp] = php_pair()?;
    let manifest = manifest_with_resources(&[
        single_track("php", "8.4", &[&php]),
        single_track("frankenphp", "8.4", &[&frankenphp]),
    ]);
    let client = ScriptedClient::default()
        .with_text(&manifest)
        .with_bytes(&php.bytes);
    let installed = commands.install(&php_adapter()?, TrackSelector::Latest, &client)?;
    let database = Database::open(&paths)?;
    let refused = || -> Result<_> {
        let before = database.managed_resource_tracks()?;
        let error = commands
            .uninstall(
                installed.resource_name(),
                installed.track(),
                ManagedResourceUninstallOptions::default(),
            )
            .unwrap_err();
        assert_eq!(database.managed_resource_tracks()?, before);
        Ok((error, before))
    };
    let missing_worker = refused()?;

    let client = client.with_text(&manifest).with_bytes(&frankenphp.bytes);
    commands.install_php_pair(TrackSelector::Latest, &client, &NoDownloadProgress)?;
    set_usage_count(&paths, "frankenphp", "8.4", 2)?;
    let busy_worker = refused()?;

    commands.uninstall(
        installed.resource_name(),
        installed.track(),
        ManagedResourceUninstallOptions {
            prune: true,
            force: true,
        },
    )?;
    assert_debug_snapshot!((
        missing_worker,
        busy_worker,
        database.managed_resource_tracks()?
    ));
    Ok(())
}

#[test]
fn managed_resource_commands_install_update_and_uninstall_composer_track_two() -> Result<()> {
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let composer = composer_adapter()?;
    let first_v1_artifact = composer_fixture_artifact("1.0.0-pv1", "v1 first")?;
    let second_v1_artifact = composer_fixture_artifact("1.0.1-pv1", "v1 second")?;
    let first_v2_artifact = composer_fixture_artifact("2.8.0-pv1", "v2 first")?;
    let second_v2_artifact = composer_fixture_artifact("2.8.1-pv1", "v2 second")?;
    let initial_manifest = manifest_with_resources(&[manifest_resource(
        "composer",
        "2",
        vec![
            manifest_track("1", &[&first_v1_artifact]),
            manifest_track("2", &[&first_v2_artifact]),
        ],
    )]);
    let updated_manifest = manifest_with_resources(&[manifest_resource(
        "composer",
        "2",
        vec![
            manifest_track("1", &[&first_v1_artifact, &second_v1_artifact]),
            manifest_track("2", &[&first_v2_artifact, &second_v2_artifact]),
        ],
    )]);
    let client = ScriptedClient::default()
        .with_text(&initial_manifest)
        .with_bytes(&first_v1_artifact.bytes)
        .with_text(&initial_manifest)
        .with_bytes(&first_v2_artifact.bytes)
        .with_text(&updated_manifest)
        .with_bytes(&second_v2_artifact.bytes);

    let install = |track: &str| {
        commands.install(
            &composer,
            TrackSelector::Track(TrackName::new(track)?),
            &client,
        )
    };
    install("1")?;
    let database = Database::open(&paths)?;
    let original_v1 = database.managed_resource_track("composer", "1")?;
    let installed = install(COMPOSER_TRACK)?;
    let byte_downloads_before_update = client.byte_request_count();
    let updated = commands.update(&composer, &client, &NoDownloadProgress)?;
    let listed_after_update = commands.list(Some(composer.resource_name()))?;
    let byte_downloads_during_update = client.byte_request_count() - byte_downloads_before_update;

    commands.uninstall(
        composer.resource_name(),
        &TrackName::new(COMPOSER_TRACK)?,
        ManagedResourceUninstallOptions {
            prune: true,
            ..Default::default()
        },
    )?;
    let records = database.managed_resource_tracks()?;
    let (unchanged, state_after_uninstall) = records.split_first().unwrap();
    assert_eq!(unchanged, &original_v1);
    assert_debug_snapshot!((
        installed,
        updated,
        listed_after_update,
        byte_downloads_during_update,
        state_after_uninstall
    ));

    Ok(())
}

#[test]
fn switching_to_stable_waits_for_a_newer_build_and_never_uses_betas_cache() -> Result<()> {
    let (_tempdir, paths, _) = test_commands()?;
    let redis = ResourceAdapter::for_target("redis", TARGET)?;
    let old = fixture_artifact("7.2.5-pv1", "stable")?;
    let beta = fixture_artifact("7.2.6-pv1", "beta")?;
    let next = fixture_artifact("7.2.7-pv1", "next")?;
    let mut beta_manifest = manifest_document(&[single_track("redis", "7.2", &[&beta])]);
    beta_manifest["channel"] = json!("beta");
    let stable_manifest = manifest_with_artifacts(&[&old]);
    let client = ScriptedClient::default()
        .with_text(&beta_manifest.to_string())
        .with_bytes(&beta.bytes)
        .with_text_error(ResourcesError::HttpStatusFailed {
            url: MANIFEST_URL.to_owned(),
            status_code: 503,
        })
        .with_text(&beta_manifest.to_string())
        .with_text(&stable_manifest)
        .with_text(&stable_manifest)
        .with_text(&stable_manifest)
        .with_text(&manifest_with_artifacts(&[&next]))
        .with_bytes(&next.bytes);
    ReleaseChannel::Beta.save(&paths)?;
    let commands = ManagedResourceCommands::for_machine(paths.clone(), TARGET)?;
    commands.install(&redis, TrackSelector::Latest, &client)?;
    ReleaseChannel::Stable.save(&paths)?;
    let commands = ManagedResourceCommands::for_machine(paths, TARGET)?;
    assert!(matches!(
        commands.manifest_snapshot(AllowCached, &client, &NoDownloadProgress),
        Err(ResourcesError::ManifestUnavailable { .. })
    ));
    assert!(matches!(
        commands.manifest_snapshot(LatestOnly, &client, &NoDownloadProgress),
        Err(ResourcesError::InvalidManifest { .. })
    ));
    assert_eq!(
        commands.check_updates(&client)?.tracks[0].status,
        ManagedResourceUpdateStatus::Current
    );
    assert!(
        commands
            .update(&redis, &client, &NoDownloadProgress)?
            .installs
            .is_empty()
    );
    assert!(matches!(
        commands.install(&redis, TrackSelector::Latest, &client),
        Err(ManagedResourceCommandError::Resources(
            ResourcesError::Downgrade { .. }
        ))
    ));
    assert_eq!(
        commands.list(None)?[0].installed_version.as_str(),
        beta.version
    );
    assert_eq!(client.byte_request_count(), 1);
    commands.update(&redis, &client, &NoDownloadProgress)?;
    assert_eq!(
        commands.list(None)?[0].installed_version.as_str(),
        next.version
    );
    assert_eq!(client.byte_request_count(), 2);
    Ok(())
}

#[test]
fn php_dependencies_keep_a_newer_pair_when_the_other_channel_has_mixed_revisions() -> Result<()> {
    let (_tempdir, _paths, commands) = test_commands()?;
    let [php, frankenphp] = php_pair()?;
    let mut rebuilt_php = runtime_artifact("php", "8.4.8-pv2", "new php")?;
    let mut rebuilt_frankenphp = runtime_artifact("frankenphp", "8.4.8-pv2", "new frankenphp")?;
    for artifact in [&mut rebuilt_php, &mut rebuilt_frankenphp] {
        artifact.entry["upstream_version"] = json!("8.4.8");
        artifact.entry["pv_build_revision"] = json!("2");
    }
    let installed = commands.install_php_pair(
        TrackSelector::Latest,
        &php_client(&[php, rebuilt_frankenphp], None),
        &NoDownloadProgress,
    )?;
    let composer = composer_fixture_artifact("2.8.1-pv1", "composer")?;
    let manifest = manifest_with_resources(&[
        single_track("php", "8.4", &[&rebuilt_php]),
        single_track("frankenphp", "8.4", &[&frankenphp]),
        single_track("composer", "2", &[&composer]),
    ]);
    let client = ScriptedClient::default()
        .with_text(&manifest)
        .with_text(&manifest)
        .with_text(&manifest)
        .with_bytes(&composer.bytes);
    let checked = commands.check_updates(&client)?;
    assert!(
        checked
            .tracks
            .iter()
            .all(|track| track.status == ManagedResourceUpdateStatus::Current)
    );
    let (selected, jobs_lock) =
        commands.use_php_pair(TrackSelector::Latest, &client, &NoDownloadProgress)?;
    drop(jobs_lock);
    assert_eq!(
        selected.php.artifact_version(),
        installed.php.artifact_version()
    );
    let result = commands.install_composer_with_php_pair(
        TrackSelector::Latest,
        &client,
        &NoDownloadProgress,
    )?;
    assert_eq!(
        result.php_pair.php.artifact_version(),
        installed.php.artifact_version()
    );
    assert_eq!(
        result.php_pair.frankenphp.artifact_version(),
        installed.frankenphp.artifact_version()
    );
    assert_eq!(client.byte_request_count(), 1);
    Ok(())
}

#[test]
fn only_installs_can_use_the_cached_manifest() -> Result<()> {
    let (tempdir, _paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let unavailable = ResourcesError::HttpStatusFailed {
        url: MANIFEST_URL.to_owned(),
        status_code: 503,
    };
    let offline = ResourcesError::HttpRequestFailed {
        url: MANIFEST_URL.to_owned(),
        reason: "offline".to_owned(),
    };
    let client = redis_client(&fixture_artifact("7.2.5-pv1", "first")?)
        .with_text_error(unavailable.clone())
        .with_text_error(offline.clone())
        .with_text_error(offline)
        .with_text_error(unavailable);
    let progress = RecordingDownloadProgress::default();
    commands.manifest_snapshot(AllowCached, &client, &progress)?;

    let install =
        || commands.install_with_progress(&adapter, TrackSelector::Latest, &client, &progress);
    let installed = install()?;
    let reinstalled = install()?;
    let update = commands.update(&adapter, &client, &NoDownloadProgress);
    let check = commands.check_updates(&client);
    assert_eq!(client.byte_request_count(), 1);
    assert_eq!(client.text_request_count(), 5);
    assert_debug_snapshot!((installed, reinstalled, progress.events(), update, check));
    Ok(())
}

#[test]
fn managed_resource_commands_uninstall_rejects_in_use_tracks_without_force() -> Result<()> {
    let (tempdir, paths, commands) = test_commands()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let adapter = ResourceAdapter::for_target("redis", TARGET)?;
    let artifact = fixture_artifact("7.2.5-pv1", "first")?;
    let client = redis_client(&artifact);
    let resource_name = ResourceName::new("redis")?;
    let track = TrackName::new("7.2")?;

    commands.install(&adapter, TrackSelector::Latest, &client)?;
    // Projects started using the track before the daemon got to an accepted uninstall.
    let unforced = ManagedResourceUninstallOptions::default();
    commands.uninstall(&resource_name, &track, unforced)?;
    set_usage_count(&paths, "redis", "7.2", 2)?;

    let rejected = commands.uninstall(&resource_name, &track, unforced);
    commands.uninstall(
        &resource_name,
        &track,
        ManagedResourceUninstallOptions {
            force: true,
            ..Default::default()
        },
    )?;

    assert_debug_snapshot!((rejected, Database::open(&paths)?.managed_resource_tracks()?));

    Ok(())
}

#[test]
fn managed_resource_commands_uninstall_rejects_tracks_that_are_not_installed() -> Result<()> {
    let (_tempdir, _paths, commands) = test_commands()?;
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

fn test_commands() -> Result<(Utf8TempDir, PvPaths, ManagedResourceCommands)> {
    let (directory, paths) = test_home()?;
    let commands = ManagedResourceCommands::new(paths.clone(), MANIFEST_URL, TARGET);
    Ok((directory, paths, commands))
}

fn snapshot_settings(root: &Utf8Path) -> Settings {
    let mut settings = Settings::clone_current();
    settings.add_filter(root.as_str(), "<tempdir>");
    // Keep single-string newtypes on one line without hiding their type or value.
    settings.add_filter(
        r#"(ResourceName|TrackName|ArtifactVersion|Some)\(\s+("[^"]*"),\s+\)"#,
        "$1($2)",
    );
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.add_filter(r#"updated_at: "[^"]+""#, r#"updated_at: "<timestamp>""#);
    settings
}

fn fixture_artifact(version: &str, marker: &str) -> Result<FixtureArtifact> {
    runtime_fixture_artifact(
        "redis",
        version,
        "bin/redis-server",
        &format!("fake resource {marker}"),
    )
}

fn unknown_php_extension(artifact: &mut FixtureArtifact) {
    artifact.entry["php_extensions"] = json!([{
        "name":"redis","load_kind":"future_extension","path":"lib/redis.so"
    }]);
}

fn runtime_artifact(name: &str, version: &str, marker: &str) -> Result<FixtureArtifact> {
    runtime_fixture_artifact(name, version, &format!("bin/{name}"), marker)
}

fn runtime_fixture_artifact(
    resource_name: &str,
    version: &str,
    executable_path: &str,
    marker: &str,
) -> Result<FixtureArtifact> {
    let platform = if resource_name == "composer" {
        "any"
    } else {
        "darwin-arm64"
    };
    let path = format!("{resource_name}-{version}-{platform}/{executable_path}");
    let bytes = archive_bytes([TarEntry::File(&path, 0o755, marker.as_bytes())])?;
    Ok(FixtureArtifact::new(resource_name, version, platform).with_archive(bytes))
}

fn composer_fixture_artifact(version: &str, marker: &str) -> Result<FixtureArtifact> {
    runtime_fixture_artifact(
        "composer",
        version,
        "composer.phar",
        &format!("composer {marker}"),
    )
}

fn redis_client(artifact: &FixtureArtifact) -> ScriptedClient {
    ScriptedClient::default()
        .with_text(&manifest_with_artifacts(&[artifact]))
        .with_bytes(&artifact.bytes)
}

fn php_pair() -> Result<[FixtureArtifact; 2]> {
    php_artifacts("8.4.8-pv1", "8.4")
}

fn php_artifacts(version: &str, marker: &str) -> Result<[FixtureArtifact; 2]> {
    Ok([
        runtime_artifact("php", version, &format!("php {marker}"))?,
        runtime_artifact("frankenphp", version, &format!("frankenphp {marker}"))?,
    ])
}

fn php_client(
    [php, frankenphp]: &[FixtureArtifact; 2],
    composer: Option<&FixtureArtifact>,
) -> ScriptedClient {
    let mut resources = vec![
        single_track("php", "8.4", &[php]),
        single_track("frankenphp", "8.4", &[frankenphp]),
    ];
    if let Some(composer) = composer {
        resources.push(single_track("composer", "2", &[composer]));
    }
    ScriptedClient::default()
        .with_text(&manifest_with_resources(&resources))
        .with_bytes(&php.bytes)
        .with_bytes(&frankenphp.bytes)
}

fn manifest_with_artifacts(artifacts: &[&FixtureArtifact]) -> String {
    manifest_with_tracks(&[("7.2", artifacts)])
}

fn manifest_with_tracks(tracks: &[(&str, &[&FixtureArtifact])]) -> String {
    let tracks = tracks
        .iter()
        .map(|(track, artifacts)| manifest_track(track, artifacts))
        .collect::<Vec<_>>();

    manifest_with_resources(&[manifest_resource("redis", "7.2", tracks)])
}

fn release_exists(paths: &PvPaths, track: &str, artifact: &FixtureArtifact) -> Result<bool> {
    let release = paths
        .resources()
        .join(&artifact.resource_name)
        .join(track)
        .join("releases")
        .join(&artifact.version);
    Ok(fs::path_entry_exists(&release)?)
}

fn current_path(paths: &PvPaths, resource_name: &str, track: &str) -> Utf8PathBuf {
    paths
        .resources()
        .join(resource_name)
        .join(track)
        .join("current")
}

fn symlink_target(path: &Utf8Path) -> Result<Option<String>> {
    match fs_err::read_link(path) {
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
    execute(
        &mut database,
        "UPDATE managed_resource_tracks
            SET usage_count = ?1
            WHERE resource_name = ?2 AND track = ?3",
        (usage_count, resource_name, track),
    )?;

    Ok(())
}
