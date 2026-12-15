use std::process::ExitCode;

use crate::support::{TestEnvironment, run_pv};
use camino_tempfile::tempdir;
use insta::{Settings, assert_debug_snapshot, assert_snapshot};
use state::{Database, PvPaths};

#[test]
fn jobs_lists_empty_history() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::at(&home);

    let output = run_pv(&["jobs"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert!(!state::fs::path_exists(paths.root()));
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn jobs_lists_recent_history() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::at(&home);
    seed_jobs(&paths)?;

    let output = run_pv(&["jobs"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_jobs_snapshot("jobs_lists_recent_history", output);

    Ok(())
}

#[test]
fn jobs_on_a_terminal_render_a_report_table() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let empty = run_pv(
        &["jobs", "--no-color"],
        &TestEnvironment::at(&home).on_terminal(80),
    )?;
    seed_jobs(&paths)?;

    let wide = run_pv(
        &["jobs", "--no-color"],
        &TestEnvironment::at(&home).on_terminal(140),
    )?;
    let narrow = run_pv(
        &["jobs", "--no-color"],
        &TestEnvironment::at(&home).on_terminal(80),
    )?;

    for output in [&empty, &wide, &narrow] {
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(output.stderr.is_empty());
    }
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.bind(|| {
        assert_snapshot!("jobs_on_a_terminal_empty", empty.stdout);
        assert_snapshot!("jobs_on_a_terminal_at_140_columns", wide.stdout);
        assert_snapshot!("jobs_on_a_terminal_at_80_columns", narrow.stdout);
    });

    Ok(())
}

#[test]
fn jobs_json_lists_recent_history() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::at(&home);
    seed_jobs(&paths)?;

    let output = run_pv(&["jobs", "--json"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_jobs_snapshot("jobs_json_lists_recent_history", output);

    Ok(())
}

fn seed_jobs(paths: &PvPaths) -> anyhow::Result<()> {
    let mut database = Database::open(paths)?;
    let setup = database.start_job("setup", "system")?;
    database.complete_job(&setup.id, "Installed default resources")?;
    let project = database.start_job("reconcile", "project:acme")?;
    database.fail_job(&project.id, "Gateway failed to start")?;
    database.start_job("install", "resource:redis:7")?;

    Ok(())
}

fn assert_jobs_snapshot(name: &'static str, snapshot: impl std::fmt::Debug) {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
    });
}
