use std::process::ExitCode;

use crate::support::{cli_home, run_pv};
use insta::{Settings, assert_debug_snapshot, assert_snapshot};
use state::{Database, PvPaths};

#[test]
fn jobs_lists_empty_history() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let output = run_pv(&["jobs"], &environment)?;
    assert!(!state::fs::path_exists(paths.root()));
    assert_debug_snapshot!(output);
    Ok(())
}

#[test]
fn jobs_lists_recent_history() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    seed_jobs(&paths)?;
    let _settings = job_settings().bind_to_scope();
    for (name, args) in [
        ("jobs_lists_recent_history", &["jobs"][..]),
        ("jobs_json_lists_recent_history", &["jobs", "--json"][..]),
    ] {
        let output = run_pv(args, &environment)?;
        assert_debug_snapshot!(name, output);
    }
    Ok(())
}

#[test]
fn jobs_on_a_terminal_render_a_report_table() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let render = |width| -> anyhow::Result<String> {
        environment.terminal_width.set(Some(width));
        let output = run_pv(&["jobs", "--no-color"], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(output.stderr.is_empty());
        Ok(output.stdout)
    };
    let _settings = job_settings().bind_to_scope();
    assert_snapshot!("jobs_on_a_terminal_empty", render(80)?);
    seed_jobs(&paths)?;
    assert_snapshot!("jobs_on_a_terminal_at_140_columns", render(140)?);
    assert_snapshot!("jobs_on_a_terminal_at_80_columns", render(80)?);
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

fn job_settings() -> Settings {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings
}
