use std::process::ExitCode;

use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use serde_json::json;
use state::{Database, PvPaths};
use support::resource_cli::{
    ResourceCliSpec, ScriptedClient, TestEnvironment, outside_project, prepare_existing_release,
    record_installed_artifact, resource_manifest, resource_records, seed_running_resource,
};

use crate::support;
use crate::support::{run_pv, tempdir_settings};

const RESOURCE: ResourceCliSpec = ResourceCliSpec {
    resource_name: "redis",
    executable_path: "bin/redis-server",
};
const DEFAULT_TRACK: &str = "7";
const OLD_VERSION: &str = "7.2.4-pv1";
const NEW_VERSION: &str = "7.2.5-pv1";

#[test]
fn redis_install_uses_manifest_default_and_installs_without_network_download() -> anyhow::Result<()>
{
    let (tempdir, home, current_dir) = outside_project()?;
    let artifact = RESOURCE.artifact(NEW_VERSION);
    prepare_existing_release(&home, DEFAULT_TRACK, &artifact)?;
    let mut unsupported = artifact.clone();
    unsupported.entry = json!({"platform": "windows-amd64"});
    let manifest = resource_manifest(DEFAULT_TRACK, &[&unsupported, &artifact], RESOURCE);
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&manifest),
    );

    let output = run_pv(&["redis:install"], &environment)?;
    let database = Database::open(&PvPaths::for_home(&home))?;
    let records = resource_records(&database, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((
        output,
        records,
        environment.text_request_count(),
        environment.byte_request_count(),
    ),);

    Ok(())
}

#[test]
fn redis_update_updates_installed_tracks() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    let old_artifact = RESOURCE.artifact(OLD_VERSION);
    let new_artifact = RESOURCE.artifact(NEW_VERSION);
    record_installed_artifact(&home, DEFAULT_TRACK, &old_artifact)?;
    prepare_existing_release(&home, DEFAULT_TRACK, &new_artifact)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&resource_manifest(
            DEFAULT_TRACK,
            &[&new_artifact],
            RESOURCE,
        )),
    );

    let output = run_pv(&["redis:update"], &environment)?;
    let database = Database::open(&PvPaths::for_home(&home))?;
    let records = resource_records(&database, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((
        output,
        records,
        environment.text_request_count(),
        environment.byte_request_count(),
    ),);

    Ok(())
}

#[test]
fn redis_list_reports_running_state_ports_and_usage() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(&home);
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifact = RESOURCE.artifact(NEW_VERSION);
    record_installed_artifact(&home, DEFAULT_TRACK, &artifact)?;
    seed_running_resource(&paths, DEFAULT_TRACK, "tcp", 6379, RESOURCE)?;
    let mut environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["redis:list"], &environment)?;
    environment.terminal_width = Some(200);
    let decorated = run_pv(&["redis:list", "--no-color"], &environment)?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(output,);
    assert_debug_snapshot!("redis_list_on_a_terminal", decorated);

    Ok(())
}

#[test]
fn redis_uninstall_force_prune_queues_removal_intent() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    let artifact = RESOURCE.artifact(NEW_VERSION);
    record_installed_artifact(&home, DEFAULT_TRACK, &artifact)?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(
        &["redis:uninstall", DEFAULT_TRACK, "--force", "--prune"],
        &environment,
    )?;
    let database = Database::open(&PvPaths::for_home(&home))?;
    let records = resource_records(&database, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, records),);

    let terminal_home = tempdir.path().join("terminal-home");
    record_installed_artifact(&terminal_home, DEFAULT_TRACK, &artifact)?;
    let mut environment =
        TestEnvironment::new(&terminal_home, &current_dir, ScriptedClient::default());
    environment.terminal_width = Some(120);
    let terminal = run_pv(
        &[
            "redis:uninstall",
            DEFAULT_TRACK,
            "--force",
            "--prune",
            "--no-color",
        ],
        &environment,
    )?;
    assert_debug_snapshot!("redis_uninstall_prune_on_a_terminal", terminal,);

    Ok(())
}

#[test]
fn redis_uninstall_reports_preserved_data_on_both_surfaces() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let terminal_home = tempdir.path().join("terminal-home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let paths = PvPaths::for_home(&home);
    record_installed_artifact(&home, DEFAULT_TRACK, &RESOURCE.artifact(NEW_VERSION))?;
    fs_err::create_dir_all(paths.resource_data_dir("redis", DEFAULT_TRACK))?;
    record_installed_artifact(
        &terminal_home,
        DEFAULT_TRACK,
        &RESOURCE.artifact(NEW_VERSION),
    )?;
    fs_err::create_dir_all(
        PvPaths::for_home(&terminal_home).resource_data_dir("redis", DEFAULT_TRACK),
    )?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let plain = run_pv(&["redis:uninstall", DEFAULT_TRACK, "--force"], &environment)?;
    let mut terminal_environment =
        TestEnvironment::new(&terminal_home, &current_dir, ScriptedClient::default());
    // Sixty columns wrap the data path however long the temporary directory's own path is.
    terminal_environment.terminal_width = Some(60);
    let terminal = run_pv(
        &["redis:uninstall", DEFAULT_TRACK, "--force", "--no-color"],
        &terminal_environment,
    )?;

    assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(
        "redis_uninstall_preserves_data_on_both_surfaces",
        (plain, terminal),
    );

    Ok(())
}
