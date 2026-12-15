use std::process::ExitCode;

use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_fake::write_fixture;
use state::{Database, ManagedResourceDesiredState, ManagedResourceTrackRecord};

use crate::support::php_cli::{
    ExecCall, FixtureArtifact, PhpPairArtifacts, TestEnvironment, composer_fixture_artifact,
    manifest_resource, manifest_track, manifest_with_resources, php_pair_artifacts,
    prepare_existing_php_pair_releases, prepare_existing_release, record_installed_artifact,
    record_installed_php, record_installed_php_with_extensions, register_project,
    with_tempdir_filters,
};
use crate::support::resource_cli::{ScriptedClient, pv_paths, resource_record_snapshots};
use crate::support::run_pv;

fn composer_exec_env(home: &Utf8Path, php_track: &str) -> anyhow::Result<Vec<(String, String)>> {
    let paths = pv_paths(home);
    let defaults = resources::php_track_defaults(&paths, php_track)?;

    Ok(vec![
        ("COMPOSER_HOME".to_string(), paths.composer().to_string()),
        (
            "COMPOSER_CACHE_DIR".to_string(),
            paths.composer().join("cache").to_string(),
        ),
        (
            "PATH".to_string(),
            format!("{}:{}", paths.bin(), paths.composer().join("vendor/bin")),
        ),
        ("PHPRC".to_string(), defaults.etc_dir().to_string()),
        (
            "PHP_INI_SCAN_DIR".to_string(),
            defaults.conf_dir().to_string(),
        ),
    ])
}

#[test]
fn composer_install_uses_manifest_default_php_track_without_cached_manifest() -> anyhow::Result<()>
{
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let terminal_home = tempdir.path().join("terminal-home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let php_artifacts = php_pair_artifacts("8.4.8-pv1");
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    let manifest = composer_manifest("8.4", &php_artifacts, &[&composer_artifact]);
    for home in [&home, &terminal_home] {
        prepare_existing_php_pair_releases(home, "8.4", &php_artifacts)?;
        prepare_existing_release(home, "2", &composer_artifact)?;
    }
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&manifest),
    );
    let terminal_environment = TestEnvironment::new(
        &terminal_home,
        &current_dir,
        ScriptedClient::default().with_text(&manifest),
    )
    .with_terminal();

    let output = run_pv(&["composer:install"], &environment)?;
    let terminal = run_pv(&["composer:install", "--no-color"], &terminal_environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert!(!terminal.stderr.contains("error:"));
    assert_eq!(environment.byte_request_count(), 0);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ));
        assert_snapshot!(
            "composer_install_on_a_terminal_reports_the_php_pair",
            terminal.stdout
        );
        Ok(())
    })?;

    Ok(())
}

#[test]
fn composer_install_prefers_global_php_default_track() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let php83_artifacts = php_pair_artifacts("8.3.24-pv1");
    let php84_artifacts = php_pair_artifacts("8.4.8-pv1");
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    let manifest = composer_manifest_with_php_tracks(
        &[("8.3", &php83_artifacts), ("8.4", &php84_artifacts)],
        "8.4",
        &[&composer_artifact],
    );
    prepare_existing_php_pair_releases(&home, "8.3", &php83_artifacts)?;
    prepare_existing_release(&home, "2", &composer_artifact)?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.3")?;
    }
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&manifest),
    );

    let output = run_pv(&["composer:install"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn composer_uninstall_force_prune_queues_removal_intent() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    record_installed_artifact(&home, "2", &composer_artifact)?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["composer:uninstall", "--force", "--prune"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert!(records.iter().all(|record| {
        record.desired_state == ManagedResourceDesiredState::Removed
            && record.removal_force
            && record.removal_prune
    }));
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((output, resource_record_snapshots(&records, tempdir.path())?,));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn composer_uninstall_reports_preserved_home_on_both_surfaces() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let terminal_home = tempdir.path().join("terminal-home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    record_installed_artifact(&home, "2", &composer_fixture_artifact("2.8.1-pv1"))?;
    record_installed_artifact(&terminal_home, "2", &composer_fixture_artifact("2.8.1-pv1"))?;
    let plain_environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());
    let terminal_environment =
        TestEnvironment::new(&terminal_home, &current_dir, ScriptedClient::default())
            .with_terminal();

    let plain = run_pv(&["composer:uninstall", "--force"], &plain_environment)?;
    let terminal = run_pv(
        &["composer:uninstall", "--force", "--no-color"],
        &terminal_environment,
    )?;

    assert_eq!(plain.exit_code, ExitCode::SUCCESS);
    assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((plain, terminal));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn composer_shim_fails_clearly_when_composer_is_missing() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["shim:composer", "--version"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stdout.is_empty());
    assert!(environment.exec_calls().is_empty());
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn composer_shim_execs_installed_phar_through_php_shim() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let php_release = record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    let composer_release = record_installed_artifact(&home, "2", &composer_artifact)?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.4")?;
    }
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["shim:composer", "install", "--dry-run"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    assert_eq!(
        exec_calls,
        vec![ExecCall {
            program: php_release.join("bin/php").as_std_path().to_path_buf(),
            args: vec![
                composer_release.join("composer.phar").to_string(),
                "install".to_string(),
                "--dry-run".to_string(),
            ],
            env: composer_exec_env(&home, "8.4")?,
        }]
    );
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((output, exec_calls));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn composer_shim_inherits_project_php_extension_runtime_overlay() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(
        &project.join("pv.yml"),
        "php:\n  version: 8.4\n  extensions: [redis]\n",
    )?;
    let project_record = register_project(&home, &project, "acme.test")?;
    record_installed_php_with_extensions(&home, "8.4", "8.4.8-pv1", &["redis"])?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    let composer_release = record_installed_artifact(&home, "2", &composer_artifact)?;
    let composer_phar = composer_release.join("composer.phar");
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.replace_project_php_runtime(
            &project_record.id,
            Some(&state::ProjectPhpRuntimeInput {
                track: "8.4".to_string(),
                requested_extensions: vec!["redis".to_string()],
                loaded_extensions: vec!["redis".to_string()],
                ignored_extensions: Vec::new(),
            }),
        )?;
    }
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["shim:composer", "about"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(exec_calls[0].args[0], composer_phar.to_string());
    assert!(exec_calls[0].env.iter().any(|(key, value)| {
        key == "PHP_INI_SCAN_DIR"
            && value.contains("php-runtimes/8.4+redis/")
            && value.ends_with("/conf.d")
    }));

    Ok(())
}

#[test]
fn composer_shim_sets_pv_owned_env_overlay() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let php_release = record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    let composer_release = record_installed_artifact(&home, "2", &composer_artifact)?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.4")?;
    }
    let pv_bin = pv_paths(&home).bin().to_string();
    let composer_bin = pv_paths(&home).composer().join("vendor/bin").to_string();
    let defaults = resources::php_track_defaults(&pv_paths(&home), "8.4")?;
    let existing_path = format!("/usr/bin:{pv_bin}:/bin:{composer_bin}");
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default())
        .with_var("PATH", existing_path);

    let output = run_pv(&["shim:composer", "about"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        exec_calls,
        vec![ExecCall {
            program: php_release.join("bin/php").as_std_path().to_path_buf(),
            args: vec![
                composer_release.join("composer.phar").to_string(),
                "about".to_string()
            ],
            env: vec![
                (
                    "COMPOSER_HOME".to_string(),
                    pv_paths(&home).composer().to_string()
                ),
                (
                    "COMPOSER_CACHE_DIR".to_string(),
                    pv_paths(&home).composer().join("cache").to_string(),
                ),
                (
                    "PATH".to_string(),
                    format!("{pv_bin}:{composer_bin}:/usr/bin:/bin"),
                ),
                ("PHPRC".to_string(), defaults.etc_dir().to_string()),
                (
                    "PHP_INI_SCAN_DIR".to_string(),
                    defaults.conf_dir().to_string(),
                ),
            ],
        }]
    );

    Ok(())
}

fn managed_resource_records(
    database: &Database,
) -> anyhow::Result<Vec<ManagedResourceTrackRecord>> {
    Ok(database
        .managed_resource_tracks()?
        .into_iter()
        .filter(|record| {
            record.resource_name == "composer"
                || record.resource_name == "php"
                || record.resource_name == "frankenphp"
        })
        .collect())
}

fn composer_manifest(
    default_php_track: &str,
    php_artifacts: &PhpPairArtifacts,
    composer_artifacts: &[&FixtureArtifact],
) -> String {
    composer_manifest_with_php_tracks(
        &[(default_php_track, php_artifacts)],
        default_php_track,
        composer_artifacts,
    )
}

fn composer_manifest_with_php_tracks(
    php_tracks: &[(&str, &PhpPairArtifacts)],
    default_php_track: &str,
    composer_artifacts: &[&FixtureArtifact],
) -> String {
    let mut php_track_fixtures = Vec::new();
    let mut frankenphp_track_fixtures = Vec::new();
    for (track, artifacts) in php_tracks {
        php_track_fixtures.push(manifest_track(track, &[&artifacts.php]));
        frankenphp_track_fixtures.push(manifest_track(track, &[&artifacts.frankenphp]));
    }

    manifest_with_resources(&[
        manifest_resource("php", default_php_track, php_track_fixtures),
        manifest_resource("frankenphp", default_php_track, frankenphp_track_fixtures),
        manifest_resource(
            "composer",
            "2",
            vec![manifest_track("2", composer_artifacts)],
        ),
    ])
}
