use std::collections::BTreeMap;
use std::process::ExitCode;

use crate::support::resource_cli::{REPORT_TRACKS, seed_installed_tracks};
use crate::support::{RunOutput, TestEnvironment, cli_home, run_pv, tempdir_settings};
use camino::Utf8Path;
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_fake::{acme_project, write_fixture};
use state::testing::{project_input, resource_only_input, test_home};
use state::{
    Database, PortRequest, ProjectEnvObservedStatus, ProjectEnvWarning, ResourceTrack,
    RuntimeObservedStatus, RuntimeSubject,
};

#[test]
fn list_json_tracks_a_linked_project_when_its_directory_disappears() -> anyhow::Result<()> {
    let (tempdir, paths, project) = acme_project("mysql:\n  version: \"8.0\"\n")?;
    let environment = TestEnvironment::new(paths.home(), tempdir.path());
    let mut database = Database::open(&paths)?;
    let linked = database
        .link_project(project_input(&project, "acme.test", Some("8.4")))?
        .project;
    database
        .replace_project_managed_resources(&linked.id, &[ResourceTrack::new("mysql", "8.0")])?;
    drop(database);

    let list = || parse_json_output(run_pv(&["list", "--json"], &environment)?);
    assert_list_json_snapshot(
        "list_json_outputs_linked_projects",
        tempdir.path(),
        &list()?,
    );
    fs_err::rename(&project, tempdir.path().join("moved"))?;
    assert_list_json_snapshot(
        "list_reports_a_project_whose_directory_is_gone_as_missing",
        tempdir.path(),
        &list()?,
    );
    Ok(())
}

#[test]
fn list_keeps_live_configs_and_errors_with_their_sorted_projects() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = cli_home()?;
    let mut database = Database::open(&paths)?;
    // An uneven split across readers, with a broken config between two valid rows.
    for index in (0..37).rev() {
        let name = format!("shop-{index:02}");
        let project = tempdir.path().join(&name);
        write_fixture(&project.join("pv.yml"), &format!("env_file: .env.{name}\n"))?;
        database.link_project(project_input(&project, &format!("{name}.test"), None))?;
    }
    fs_err::write(tempdir.path().join("shop-09/pv.yml"), "unexpected: true\n")?;
    fs_err::rename(tempdir.path().join("shop-20"), tempdir.path().join("moved"))?;

    let list = parse_json_output(run_pv(&["list", "--json"], &environment)?)?;
    let projects = list["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 37);
    for (index, project) in projects.iter().enumerate() {
        let name = format!("shop-{index:02}");
        assert_eq!(project["hostname"], format!("{name}.test"));
        match index {
            9 => assert_eq!(project["status"], "config-invalid"),
            20 => assert_eq!(project["status"], "missing"),
            _ => assert_eq!(project["env_file"], format!(".env.{name}")),
        }
    }
    Ok(())
}

#[test]
fn list_reports_a_recorded_env_failure_without_mappings() -> anyhow::Result<()> {
    let (tempdir, paths, project) =
        acme_project("env_file: development.env\nenv:\n  APP_URL: \"${url}\"\n")?;
    let environment = TestEnvironment::new(paths.home(), &project);
    let mut database = Database::open(&paths)?;
    let project = database
        .link_project(project_input(&project, "acme.test", None))?
        .project;
    database.record_project_env_observed_snapshot(
        &project.id,
        ProjectEnvObservedStatus::Failed,
        Some("Project config error: missing Project env context"),
        &[],
    )?;
    fs_err::write(project.path.join("pv.yml"), "env_file: development.env\n")?;
    fs_err::write(
        project.path.join("development.env"),
        "# >>> PV MANAGED\nAPP_URL=https://old.test\n",
    )?;
    let before_reconciliation = parse_json_output(run_pv(&["list", "--json"], &environment)?)?;
    assert_eq!(before_reconciliation["projects"][0]["status"], "unknown");
    assert_eq!(before_reconciliation["projects"][0]["env"], "none");
    assert!(before_reconciliation["projects"][0]["env_detail"].is_null());

    database.record_project_env_observed_snapshot(
        &project.id,
        ProjectEnvObservedStatus::Failed,
        Some("Project config error: malformed PV-managed .env block: start marker without end marker"),
        &[],
    )?;
    drop(database);

    let json = parse_json_output(run_pv(&["list", "--json"], &environment)?)?;
    let terminal = render_list_on_terminal(&environment, 60)?;

    assert_list_json_snapshot(
        "list_reports_a_recorded_env_failure_without_mappings_json",
        tempdir.path(),
        &json,
    );
    tempdir_settings(tempdir.path()).bind(|| {
        assert_snapshot!("list_reports_a_recorded_env_failure_terminal", terminal);
    });

    Ok(())
}

#[test]
fn list_on_a_terminal_aligns_columns_or_stacks_records_by_width() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let served = tempdir.path().join("acme");
    let resource_only = tempdir.path().join("Billing Worker");
    write_fixture(
        &served.join("pv.yml"),
        "env:\n  APP_URL: \"${url}\"\nmysql:\n  version: \"8.0\"\nredis:\n  version: \"7.4\"\n",
    )?;
    fs_err::create_dir_all(resource_only.join("config"))?;
    fs_err::write(
        resource_only.join("pv.yml"),
        "serve: false\nenv_file: config/development.env\n",
    )?;
    let environment = TestEnvironment::new(paths.home(), &served);
    let empty = render_list_on_terminal(&environment, 80)?;
    let mut database = Database::open(&paths)?;
    database.link_project(resource_only_input(&resource_only, None))?;
    let output = run_pv(&["list", "--json"], &environment)?;
    assert!(!output.stdout.contains(".invalid"));
    let json = parse_json_output(output)?;
    assert_list_json_snapshot(
        "list_json_exposes_resource_only_mode_slug_and_env_file_without_sentinel",
        tempdir.path(),
        &json,
    );
    fs_err::write(resource_only.join("pv.yml"), "unexpected: true\n")?;

    let project = database
        .link_project(project_input(&served, "acme.test", Some("8.4")))?
        .project;
    database.record_project_env_observed_snapshot(
        &project.id,
        ProjectEnvObservedStatus::Warning,
        Some("rendered with warnings"),
        &[ProjectEnvWarning {
            kind: "duplicate_key".to_string(),
            message: "APP_URL already exists outside the PV block".to_string(),
        }],
    )?;
    drop(database);

    let plain = run_pv(&["list"], &environment)?;
    assert_eq!(plain.exit_code, ExitCode::SUCCESS);
    assert!(plain.stderr.is_empty());
    // Temp paths differ in length across machines; all three widths keep the
    // path whole while the narrowest switches to a compact header.
    let wide = render_list_on_terminal(&environment, 200)?;
    let narrow = render_list_on_terminal(&environment, 60)?;
    let compact = render_list_on_terminal(&environment, 40)?;
    fs_err::write(
        served.join("pv.yml"),
        "env:\n  APP_URL: \"${url}\"\nmysql:\n  version: \"8.0\"\n",
    )?;
    let edited = render_list_on_terminal(&environment, 60)?;

    tempdir_settings(tempdir.path()).bind(|| {
        assert_snapshot!("list_on_a_terminal_empty", empty);
        assert_snapshot!("list_plain_counts_unreconciled_resources", plain.stdout);
        assert_snapshot!("list_on_a_terminal_at_200_columns", wide);
        assert_snapshot!("list_on_a_terminal_at_60_columns", narrow);
        assert_snapshot!("list_on_a_terminal_at_40_columns", compact);
        assert_snapshot!("list_on_a_terminal_uses_edited_resource_count", edited);
    });

    Ok(())
}

#[test]
fn list_reports_global_php_default_on_both_surfaces() -> anyhow::Result<()> {
    let (tempdir, paths, project) = acme_project("")?;
    let environment = TestEnvironment::new(paths.home(), &project);
    let mut database = Database::open(&paths)?;
    database.link_project(project_input(&project, "acme.test", None))?;
    database.record_global_php_default_track("8.4")?;
    drop(database);

    let plain = run_pv(&["list"], &environment)?;
    let decorated = render_list_on_terminal(&environment, 120)?;

    assert_eq!(plain.exit_code, ExitCode::SUCCESS);
    tempdir_settings(tempdir.path()).bind(|| {
        assert_snapshot!("list_plain_global_php_default", plain.stdout);
        assert_snapshot!("list_terminal_global_php_default", decorated);
    });

    Ok(())
}

#[test]
fn resource_list_json_outputs_installed_tracks_and_aliases() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = cli_home()?;
    let tracks = REPORT_TRACKS.into_iter().chain([
        ("frankenphp", "8.4", "8.4.8-pv1"),
        ("composer", "2", "2.8.1-pv1"),
    ]);
    let mut database = seed_installed_tracks(&paths, tracks)?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("mysql", "8.0"),
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;
    database.assign_port(
        PortRequest::resource("mysql", "8.0", "tcp", 3306).with_fallback(45000..=48999),
        |_| true,
    )?;

    drop(database);
    let commands = [
        "php:list",
        "redis:list",
        "mysql:list",
        "postgres:list",
        "mailpit:list",
        "rustfs:list",
    ];
    let mut outputs = BTreeMap::new();

    for command in commands {
        let output = run_pv(&[command, "--json"], &environment)?;
        outputs.insert(command, parse_json_output(output)?);
    }
    for (alias, command) in [
        ("pg:list", "postgres:list"),
        ("mail:list", "mailpit:list"),
        ("s3:list", "rustfs:list"),
    ] {
        let output = run_pv(&[alias, "--json"], &environment)?;
        assert_eq!(parse_json_output(output)?, outputs[command], "{alias}");
    }

    assert_list_json_snapshot(
        "resource_list_json_outputs_installed_tracks_and_aliases",
        tempdir.path(),
        &outputs,
    );

    Ok(())
}

fn render_list_on_terminal(environment: &TestEnvironment, width: usize) -> anyhow::Result<String> {
    environment.terminal_width.set(Some(width));
    let output = run_pv(&["list", "--no-color"], environment);
    environment.terminal_width.set(None);
    let output = output?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());

    Ok(output.stdout)
}

fn parse_json_output(output: RunOutput) -> anyhow::Result<serde_json::Value> {
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());

    Ok(serde_json::from_str(&output.stdout)?)
}

fn assert_list_json_snapshot(
    name: &'static str,
    tempdir: &Utf8Path,
    snapshot: &impl std::fmt::Debug,
) {
    let mut settings = tempdir_settings(tempdir);
    settings.add_filter(r#"String\("[a-z0-9]{10}"\)"#, r#"String("<project-id>")"#);
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
    });
}
