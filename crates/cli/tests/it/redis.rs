use crate::support::resource_cli::{
    cli_artifact, prepare_existing_release, record_installed_artifact, resource_environment,
    resource_records,
};
use camino::Utf8Path;
use cli::Answer;
use insta::assert_debug_snapshot;
use serde_json::json;
use state::testing::test_home;
use state::{
    Database, ManagedResourceDesiredState, PortRequest, PvPaths, ResourceTrack,
    RuntimeObservedStatus, RuntimeSubject,
};

use crate::support::prompts::Step;
use crate::support::{TestEnvironment, register_project, run_pv, tempdir_settings};

const DEFAULT_TRACK: &str = "7";
const OLD_VERSION: &str = "7.2.4-pv1";
const NEW_VERSION: &str = "7.2.5-pv1";

#[test]
fn redis_install_then_update_uses_cached_releases() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    let old = cli_artifact("redis", OLD_VERSION);
    let new = cli_artifact("redis", NEW_VERSION);
    let mut unsupported = old.clone();
    unsupported.entry = json!({"platform": "windows-amd64"});

    prepare_existing_release(paths.home(), DEFAULT_TRACK, &old)?;
    let install = resource_environment(
        paths.home(),
        tempdir.path(),
        DEFAULT_TRACK,
        &[&unsupported, &old],
    );
    assert_debug_snapshot!(
        "redis_install_uses_manifest_default_and_installs_without_network_download",
        install.run_resource(&["redis:install"], tempdir.path())?
    );

    prepare_existing_release(paths.home(), DEFAULT_TRACK, &new)?;
    let update = resource_environment(paths.home(), tempdir.path(), DEFAULT_TRACK, &[&new]);
    assert_debug_snapshot!(
        "redis_update_updates_installed_tracks",
        update.run_resource(&["redis:update"], tempdir.path())?
    );
    Ok(())
}

#[test]
fn redis_list_reports_running_state_ports_and_usage() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let artifact = cli_artifact("redis", NEW_VERSION);
    record_installed_artifact(paths.home(), DEFAULT_TRACK, &artifact)?;
    let mut database = Database::open(&paths)?;
    database.assign_port(
        PortRequest::resource("redis", DEFAULT_TRACK, "tcp", 6379),
        |_| true,
    )?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("redis", DEFAULT_TRACK),
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;
    let environment = TestEnvironment::offline(paths.home(), tempdir.path());

    let output = run_pv(&["redis:list"], &environment)?;
    environment.terminal_width.set(Some(200));
    let decorated = run_pv(&["redis:list", "--no-color"], &environment)?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(output,);
    assert_debug_snapshot!("redis_list_on_a_terminal", decorated);

    Ok(())
}

#[test]
fn redis_uninstall_queues_removal_and_leaves_data_for_reconciliation() -> anyhow::Result<()> {
    for prune in [false, true] {
        let (tempdir, paths) = test_home()?;
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        let run = |home: &Utf8Path, width: Option<usize>| -> anyhow::Result<_> {
            let paths = PvPaths::for_home(home);
            record_installed_artifact(home, DEFAULT_TRACK, &cli_artifact("redis", NEW_VERSION))?;
            let data = paths
                .resource_data_dir("redis", DEFAULT_TRACK)
                .join("dump.rdb");
            pv_fake::write_fixture(&data, "saved")?;
            let environment = TestEnvironment::offline(home, tempdir.path());
            environment.terminal_width.set(width);
            let mut args = vec!["redis:uninstall", DEFAULT_TRACK, "--force"];
            if prune {
                args.push("--prune");
            }
            if width.is_some() {
                args.push("--no-color");
            }
            let output = run_pv(&args, &environment)?;
            environment.assert_offline();
            assert_eq!(fs_err::read(&data)?, b"saved");
            let records = resource_records(&Database::open(&paths)?, tempdir.path())?;
            assert_eq!(
                records[0].desired_state,
                ManagedResourceDesiredState::Removed
            );
            assert!(records[0].removal_force);
            assert_eq!(records[0].removal_prune, prune);
            Ok((output, records))
        };

        let (output, records) = run(paths.home(), None)?;
        // At 60 columns the preserved path wraps even in a short temporary directory.
        let width = if prune { 120 } else { 60 };
        let (terminal, _) = run(&tempdir.path().join("terminal-home"), Some(width))?;
        if prune {
            assert_debug_snapshot!(
                "redis_uninstall_force_prune_queues_removal_intent",
                (output, records)
            );
            assert_debug_snapshot!("redis_uninstall_prune_on_a_terminal", terminal);
        } else {
            assert_debug_snapshot!(
                "redis_uninstall_preserves_data_on_both_surfaces",
                (output, terminal)
            );
        }
    }
    Ok(())
}

#[test]
fn redis_uninstall_prune_names_the_projects_still_using_the_track() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    record_installed_artifact(
        paths.home(),
        DEFAULT_TRACK,
        &cli_artifact("redis", NEW_VERSION),
    )?;
    let mut database = Database::open(&paths)?;
    for (name, hostname) in [("acme", Some("acme.test")), ("worker", None)] {
        let path = tempdir.path().join(name);
        pv_fake::write_fixture(&path.join("pv.yml"), "root: .\n")?;
        let project = register_project(paths.home(), &path, hostname)?;
        database.replace_project_managed_resources(
            &project.id,
            &[ResourceTrack::new("redis", DEFAULT_TRACK)],
        )?;
    }
    let before = resource_records(&database, tempdir.path())?;
    let command = [
        "redis:uninstall",
        DEFAULT_TRACK,
        "--force",
        "--prune",
        "--no-color",
    ];

    let refused = run_pv(
        &command,
        &TestEnvironment::offline(paths.home(), tempdir.path()),
    )?;
    let declining = TestEnvironment::offline(paths.home(), tempdir.path())
        .on_terminal(120)
        .interactive([Step::Accept]);
    let declined = run_pv(&command, &declining)?;
    assert_eq!(resource_records(&database, tempdir.path())?, before);
    let confirming = TestEnvironment::offline(paths.home(), tempdir.path())
        .on_terminal(120)
        .interactive([Step::Answer(Answer::Confirmed(true))]);
    let confirmed = run_pv(&command, &confirming)?;

    let records = resource_records(&database, tempdir.path())?;
    assert!(records[0].removal_prune && records[0].removal_force);
    assert_debug_snapshot!((refused, declining.prompts.transcript(), declined, confirmed));
    Ok(())
}
