use std::process::ExitCode;

use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::{Settings, assert_debug_snapshot};
use state::Database;
use support::resource_cli::{
    ResourceCliSpec, ScriptedClient, TestEnvironment, fixture_artifact, managed_resource_records,
    prepare_existing_release, pv_paths, record_installed_resource, resource_manifest,
    resource_record_snapshots, seed_running_resource,
};

use crate::support;
use crate::support::run_pv;

const RESOURCE: ResourceCliSpec = ResourceCliSpec {
    resource_name: "redis",
    executable_path: "bin/redis-server",
    support_files: &[],
};
const DEFAULT_TRACK: &str = "7";
const OLD_VERSION: &str = "7.2.4-pv1";
const NEW_VERSION: &str = "7.2.5-pv1";

#[test]
fn redis_install_uses_manifest_default_and_installs_without_network_download() -> anyhow::Result<()>
{
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifact = fixture_artifact(NEW_VERSION);
    prepare_existing_release(&home, DEFAULT_TRACK, &artifact, RESOURCE)?;
    let manifest = resource_manifest(DEFAULT_TRACK, &[&artifact], RESOURCE).replacen(
        r#""artifacts": ["#,
        r#""artifacts": [{"platform": "windows-amd64"},"#,
        1,
    );
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::new().with_text(&manifest),
    );

    let output = run_pv(&["redis:install"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database, RESOURCE)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_resource_snapshot(
        "redis_install_uses_manifest_default_and_installs_without_network_download",
        tempdir.path(),
        &(
            output,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ),
    );

    Ok(())
}

#[test]
fn redis_update_updates_installed_tracks() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let old_artifact = fixture_artifact(OLD_VERSION);
    let new_artifact = fixture_artifact(NEW_VERSION);
    record_installed_resource(&home, DEFAULT_TRACK, &old_artifact, RESOURCE)?;
    prepare_existing_release(&home, DEFAULT_TRACK, &new_artifact, RESOURCE)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::new().with_text(&resource_manifest(
            DEFAULT_TRACK,
            &[&new_artifact],
            RESOURCE,
        )),
    );

    let output = run_pv(&["redis:update"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database, RESOURCE)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_resource_snapshot(
        "redis_update_updates_installed_tracks",
        tempdir.path(),
        &(
            output,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ),
    );

    Ok(())
}

#[test]
fn redis_list_reports_running_state_ports_and_usage() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = pv_paths(&home);
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifact = fixture_artifact(NEW_VERSION);
    record_installed_resource(&home, DEFAULT_TRACK, &artifact, RESOURCE)?;
    seed_running_resource(&paths, DEFAULT_TRACK, "tcp", 6379, RESOURCE)?;
    let mut environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::new());

    let output = run_pv(&["redis:list"], &environment)?;
    environment.terminal_width = Some(200);
    let decorated = run_pv(&["redis:list", "--no-color"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_eq!(decorated.exit_code, ExitCode::SUCCESS);
    assert_resource_snapshot(
        "redis_list_reports_running_state_ports_and_usage",
        tempdir.path(),
        &output,
    );
    assert_resource_snapshot("redis_list_on_a_terminal", tempdir.path(), &decorated);

    Ok(())
}

#[test]
fn redis_uninstall_force_prune_queues_removal_intent() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifact = fixture_artifact(NEW_VERSION);
    record_installed_resource(&home, DEFAULT_TRACK, &artifact, RESOURCE)?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::new());

    let output = run_pv(
        &["redis:uninstall", DEFAULT_TRACK, "--force", "--prune"],
        &environment,
    )?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database, RESOURCE)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_resource_snapshot(
        "redis_uninstall_force_prune_queues_removal_intent",
        tempdir.path(),
        &(output, resource_record_snapshots(&records, tempdir.path())?),
    );

    let terminal_home = tempdir.path().join("terminal-home");
    record_installed_resource(&terminal_home, DEFAULT_TRACK, &artifact, RESOURCE)?;
    let mut environment = TestEnvironment::new(&terminal_home, &current_dir, ScriptedClient::new());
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
    assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
    assert_resource_snapshot(
        "redis_uninstall_prune_on_a_terminal",
        tempdir.path(),
        &terminal,
    );

    Ok(())
}

#[test]
fn redis_uninstall_reports_preserved_data_on_both_surfaces() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let terminal_home = tempdir.path().join("terminal-home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let paths = pv_paths(&home);
    record_installed_resource(
        &home,
        DEFAULT_TRACK,
        &fixture_artifact(NEW_VERSION),
        RESOURCE,
    )?;
    fs_err::create_dir_all(paths.resource_data_dir("redis", DEFAULT_TRACK))?;
    record_installed_resource(
        &terminal_home,
        DEFAULT_TRACK,
        &fixture_artifact(NEW_VERSION),
        RESOURCE,
    )?;
    fs_err::create_dir_all(pv_paths(&terminal_home).resource_data_dir("redis", DEFAULT_TRACK))?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::new());

    let plain = run_pv(&["redis:uninstall", DEFAULT_TRACK, "--force"], &environment)?;
    let mut terminal_environment =
        TestEnvironment::new(&terminal_home, &current_dir, ScriptedClient::new());
    // Sixty columns wrap the data path however long the temporary directory's own path is.
    terminal_environment.terminal_width = Some(60);
    let terminal = run_pv(
        &["redis:uninstall", DEFAULT_TRACK, "--force", "--no-color"],
        &terminal_environment,
    )?;

    assert_eq!(plain.exit_code, ExitCode::SUCCESS);
    assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
    assert_resource_snapshot(
        "redis_uninstall_preserves_data_on_both_surfaces",
        tempdir.path(),
        &(plain, terminal),
    );

    Ok(())
}

fn assert_resource_snapshot(
    name: &'static str,
    tempdir: &Utf8Path,
    snapshot: &impl std::fmt::Debug,
) {
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
    });
}
