use crate::support::resource_cli::{
    cli_artifact, outside_project, prepare_existing_release, record_installed_artifact,
    resource_environment, resource_records,
};
use camino::Utf8Path;
use insta::assert_debug_snapshot;
use serde_json::json;
use state::{
    Database, ManagedResourceDesiredState, PortRequest, PvPaths, RuntimeObservedStatus,
    RuntimeSubject,
};

use crate::support::{TestEnvironment, run_pv, tempdir_settings};

const DEFAULT_TRACK: &str = "7";
const OLD_VERSION: &str = "7.2.4-pv1";
const NEW_VERSION: &str = "7.2.5-pv1";

#[test]
fn redis_install_then_update_uses_cached_releases() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    let old = cli_artifact("redis", OLD_VERSION);
    let new = cli_artifact("redis", NEW_VERSION);
    let mut unsupported = old.clone();
    unsupported.entry = json!({"platform": "windows-amd64"});

    prepare_existing_release(&home, DEFAULT_TRACK, &old)?;
    let install = resource_environment(&home, &current_dir, DEFAULT_TRACK, &[&unsupported, &old]);
    assert_debug_snapshot!(
        "redis_install_uses_manifest_default_and_installs_without_network_download",
        install.run_resource(&["redis:install"], tempdir.path())?
    );

    prepare_existing_release(&home, DEFAULT_TRACK, &new)?;
    let update = resource_environment(&home, &current_dir, DEFAULT_TRACK, &[&new]);
    assert_debug_snapshot!(
        "redis_update_updates_installed_tracks",
        update.run_resource(&["redis:update"], tempdir.path())?
    );
    Ok(())
}

#[test]
fn redis_list_reports_running_state_ports_and_usage() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    let paths = PvPaths::for_home(&home);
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
    let environment = TestEnvironment::offline(paths.home(), &current_dir);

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
        let (tempdir, home, current_dir) = outside_project()?;
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        let run = |home: &Utf8Path, width: Option<usize>| -> anyhow::Result<_> {
            let paths = PvPaths::for_home(home);
            record_installed_artifact(home, DEFAULT_TRACK, &cli_artifact("redis", NEW_VERSION))?;
            let data = paths
                .resource_data_dir("redis", DEFAULT_TRACK)
                .join("dump.rdb");
            pv_fake::write_fixture(&data, "saved")?;
            let environment = TestEnvironment::offline(home, &current_dir);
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

        let (output, records) = run(&home, None)?;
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
