use std::process::ExitCode;

use camino_tempfile::tempdir;
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_fake::write_fixture;
use state::{Database, PvPaths};

use crate::support::php_cli::{
    ExecCall, FixtureArtifact, PhpPairArtifacts, TestEnvironment, composer_fixture_artifact,
    manifest_resource, manifest_track, manifest_with_resources, php_pair_artifacts,
    prepare_existing_php_pair_releases, prepare_existing_release, record_installed_artifact,
    record_installed_php, record_installed_php_with_extensions, register_project, single_track,
};
use crate::support::resource_cli::{ScriptedClient, outside_project, resource_records};
use crate::support::{run_pv, tempdir_settings};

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
    .with_terminal(100);

    let output = run_pv(&["composer:install"], &environment)?;
    let terminal = run_pv(&["composer:install", "--no-color"], &terminal_environment)?;
    let database = Database::open(&PvPaths::for_home(&home))?;
    let records = resource_records(&database, tempdir.path())?;

    assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
    assert!(!terminal.stderr.contains("error:"));
    assert_eq!(environment.byte_request_count(), 0);
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((
        output,
        records,
        environment.text_request_count(),
        environment.byte_request_count(),
    ));
    assert_snapshot!(
        "composer_install_on_a_terminal_reports_the_php_pair",
        terminal.stdout
    );

    Ok(())
}

#[test]
fn composer_install_prefers_global_php_default_track() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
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
        let mut database = Database::open(&PvPaths::for_home(&home))?;
        database.record_global_php_default_track("8.3")?;
    }
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&manifest),
    );

    let output = run_pv(&["composer:install"], &environment)?;
    let database = Database::open(&PvPaths::for_home(&home))?;
    let records = resource_records(&database, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((
        output,
        records,
        environment.text_request_count(),
        environment.byte_request_count(),
    ));

    Ok(())
}

#[test]
fn composer_uninstall_force_prune_queues_removal_intent() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    record_installed_artifact(&home, "2", &composer_artifact)?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["composer:uninstall", "--force", "--prune"], &environment)?;
    let database = Database::open(&PvPaths::for_home(&home))?;
    let records = resource_records(&database, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, records,));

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
            .with_terminal(100);

    let plain = run_pv(&["composer:uninstall", "--force"], &plain_environment)?;
    let terminal = run_pv(
        &["composer:uninstall", "--force", "--no-color"],
        &terminal_environment,
    )?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((plain, terminal));

    Ok(())
}

#[test]
fn composer_shim_fails_clearly_when_composer_is_missing() -> anyhow::Result<()> {
    let (_tempdir, home, current_dir) = outside_project()?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["shim:composer", "--version"], &environment)?;

    assert!(environment.exec_calls().is_empty());
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn composer_shim_execs_installed_phar_through_php_shim() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    record_installed_artifact(&home, "2", &composer_artifact)?;
    {
        let mut database = Database::open(&PvPaths::for_home(&home))?;
        database.record_global_php_default_track("8.4")?;
    }
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["shim:composer", "install", "--dry-run"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, exec_calls));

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
        let mut database = Database::open(&PvPaths::for_home(&home))?;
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
    let (_tempdir, home, current_dir) = outside_project()?;
    let php_release = record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    let composer_release = record_installed_artifact(&home, "2", &composer_artifact)?;
    {
        let mut database = Database::open(&PvPaths::for_home(&home))?;
        database.record_global_php_default_track("8.4")?;
    }
    let pv_bin = PvPaths::for_home(&home).bin().to_string();
    let composer_bin = PvPaths::for_home(&home)
        .composer()
        .join("vendor/bin")
        .to_string();
    let defaults = resources::php_track_defaults(&PvPaths::for_home(&home), "8.4")?;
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
                    PvPaths::for_home(&home).composer().to_string()
                ),
                (
                    "COMPOSER_CACHE_DIR".to_string(),
                    PvPaths::for_home(&home)
                        .composer()
                        .join("cache")
                        .to_string(),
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
        single_track("composer", "2", composer_artifacts),
    ])
}
