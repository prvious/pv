use std::process::ExitCode;

use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_fake::write_fixture;
use state::testing::php_runtime_input;
use state::{Database, PvPaths};

use crate::support::php_cli::{
    TestEnvironment, composer_fixture_artifact, manifest_resource, manifest_track,
    manifest_with_resources, php_pair_artifacts, prepare_existing_php_pair_releases,
    prepare_existing_release, record_installed_artifact, record_installed_php,
    record_installed_php_with_extensions, single_track,
};
use crate::support::resource_cli::{ScriptedClient, outside_project, resource_records};
use crate::support::{register_project, run_pv, tempdir_settings};

#[test]
fn composer_install_uses_global_or_manifest_php_track() -> anyhow::Result<()> {
    let php83 = php_pair_artifacts("8.3.24-pv1");
    let php84 = php_pair_artifacts("8.4.8-pv1");
    let composer = composer_fixture_artifact("2.8.1-pv1");
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![
                manifest_track("8.3", &[&php83.php]),
                manifest_track("8.4", &[&php84.php]),
            ],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![
                manifest_track("8.3", &[&php83.frankenphp]),
                manifest_track("8.4", &[&php84.frankenphp]),
            ],
        ),
        single_track("composer", "2", &[&composer]),
    ]);

    for (name, global) in [
        (
            "composer_install_uses_manifest_default_php_track_without_cached_manifest",
            None,
        ),
        (
            "composer_install_prefers_global_php_default_track",
            Some("8.3"),
        ),
    ] {
        let (tempdir, home, current_dir) = outside_project()?;
        let prepare = |home: &Utf8Path| -> anyhow::Result<_> {
            if let Some(track) = global {
                Database::open(&PvPaths::for_home(home))?.record_global_php_default_track(track)?;
                prepare_existing_php_pair_releases(home, track, &php83)?;
            } else {
                prepare_existing_php_pair_releases(home, "8.4", &php84)?;
            }
            prepare_existing_release(home, "2", &composer)?;
            Ok(TestEnvironment::new(
                home,
                &current_dir,
                ScriptedClient::default().with_text(&manifest),
            ))
        };
        let environment = prepare(&home)?;
        let output = run_pv(&["composer:install"], &environment)?;
        let records =
            resource_records(&Database::open(&PvPaths::for_home(&home))?, tempdir.path())?;
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        assert_debug_snapshot!(
            name,
            (
                output,
                records,
                environment.text_request_count(),
                environment.byte_request_count(),
            )
        );
        if global.is_none() {
            let terminal = prepare(&tempdir.path().join("terminal-home"))?.with_terminal(100);
            let output = run_pv(&["composer:install", "--no-color"], &terminal)?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS);
            assert!(!output.stderr.contains("error:"));
            assert_snapshot!(
                "composer_install_on_a_terminal_reports_the_php_pair",
                output.stdout
            );
        }
    }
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
    let (tempdir, home, current_dir) = outside_project()?;
    let terminal_home = tempdir.path().join("terminal-home");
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
    environment.assert_offline();
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn composer_shim_execs_installed_phar_through_php_shim() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    record_installed_artifact(&home, "2", &composer_artifact)?;
    let paths = PvPaths::for_home(&home);
    Database::open(&paths)?.record_global_php_default_track("8.4")?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["shim:composer", "install", "--dry-run"], &environment)?;
    let exec_calls = environment.exec_calls();

    environment.assert_offline();
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, &exec_calls));

    // With a PATH already containing both PV directories, keep each once at the front.
    let existing_path = format!(
        "/usr/bin:{}:/bin:{}",
        paths.bin(),
        paths.composer().join("vendor/bin")
    );
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default())
        .with_var("PATH", existing_path);
    let output = run_pv(&["shim:composer", "install", "--dry-run"], &environment)?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    let mut expected = exec_calls;
    let (_, path) = expected[0]
        .env
        .iter_mut()
        .find(|(key, _)| key == "PATH")
        .unwrap();
    path.push_str(":/usr/bin:/bin");
    assert_eq!(environment.exec_calls(), expected);

    Ok(())
}

#[test]
fn composer_shim_inherits_project_php_extension_runtime_overlay() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    write_fixture(
        &project.join("pv.yml"),
        "php:\n  version: 8.4\n  extensions: [redis]\n",
    )?;
    let project_record = register_project(&home, &project, "acme.test")?;
    record_installed_php_with_extensions(&home, "8.4", "8.4.8-pv1", &["redis"])?;
    let composer_artifact = composer_fixture_artifact("2.8.1-pv1");
    let composer_release = record_installed_artifact(&home, "2", &composer_artifact)?;
    let composer_phar = composer_release.join("composer.phar");
    Database::open(&PvPaths::for_home(&home))?.replace_project_php_runtime(
        &project_record.id,
        Some(&php_runtime_input("8.4", &["redis"])),
    )?;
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
