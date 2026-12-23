use std::process::ExitCode;

use crate::support::daemon_fixture::{reconcile, run};
#[cfg(target_os = "macos")]
use crate::support::diagnostics::diagnostic_home;
use crate::support::prompts::Step;
use crate::support::{TestEnvironment, cli_home, run_pv};
use anyhow::Result;
use camino_tempfile::Utf8TempDir;
use cli::Answer;
use insta::assert_debug_snapshot;
#[cfg(target_os = "macos")]
use insta::assert_snapshot;
use protocol::DaemonResponse;
#[cfg(target_os = "macos")]
use state::testing::execute_batch;
use state::testing::{project_input, worktree_input};
use state::{CleanupDelay, Database, ProjectMode, PvPaths};

/// Lists the data of two removed worktrees for deletion.
fn seed_waiting(paths: &PvPaths) -> Result<()> {
    let mut database = Database::open(paths)?;
    let source = database
        .link_project(project_input(&paths.home().join("acme"), "acme.test", None))?
        .project;
    for (id, name) in [("w1", "feat"), ("w2", "fix")] {
        let path = paths.home().join("worktrees").join(name);
        let input = worktree_input(&source, id, &path, ProjectMode::Served);
        let worktree = database.link_discovered_project(input)?;
        for (resource, track, object) in [
            ("mysql", "8.0", format!("acme_{name}_app")),
            ("redis", "8.8", format!("acme-{name}.cache.")),
        ] {
            let allocations = [("app", object.as_str())];
            database.replace_project_resource_allocations(
                &worktree.id,
                resource,
                track,
                &allocations,
            )?;
        }
        database.remove_discovered_project(&worktree.id)?;
    }
    Ok(())
}

fn waiting_home() -> Result<(Utf8TempDir, PvPaths, TestEnvironment)> {
    let (tempdir, paths, environment) = cli_home()?;
    seed_waiting(&paths)?;
    Ok((tempdir, paths, environment))
}

fn requested(paths: &PvPaths) -> Result<Vec<bool>> {
    Ok(Database::open(paths)?
        .pending_cleanups()?
        .into_iter()
        .map(|cleanup| cleanup.requested)
        .collect())
}

#[test]
fn cleanup_delay_shows_and_sets_the_period() -> Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let mut outputs = Vec::new();
    for period in [
        None,
        Some("30m"),
        Some("0"),
        Some("never"),
        Some("soon"),
        None,
    ] {
        let args = ["cleanup:delay"]
            .into_iter()
            .chain(period)
            .collect::<Vec<_>>();
        outputs.push((args.join(" "), run_pv(&args, &environment)?));
    }

    assert_debug_snapshot!(outputs);
    assert_eq!(
        Database::open(&paths)?.cleanup_delay()?,
        CleanupDelay::Never
    );
    Ok(())
}

#[test]
fn cleanup_run_deletes_nothing_without_an_explicit_yes() -> Result<()> {
    let (_tempdir, paths, environment) = waiting_home()?;

    let refused = run_pv(&["cleanup:run"], &environment)?;
    let environment = environment.interactive([Step::Accept]);
    let declined = run_pv(&["cleanup:run"], &environment)?;

    assert_debug_snapshot!((refused, declined, environment.prompts.transcript()));
    assert_eq!(requested(&paths)?, [false; 4]);
    Ok(())
}

#[test]
fn cleanup_run_requests_everything_that_waits() -> Result<()> {
    let accepted = serde_json::to_string(&DaemonResponse::accepted("job accepted", "job_1"))?;
    let run_confirmed = |args: &[&str], steps: Option<Step>| -> Result<_> {
        let (_tempdir, paths, mut environment) = waiting_home()?;
        // The user turned automatic deletion off and deletes by hand.
        Database::open(&paths)?.record_cleanup_delay(CleanupDelay::Never)?;
        if let Some(step) = steps {
            environment = environment.interactive([step]);
        }
        let output = run(&paths, &environment, args, [reconcile(accepted.clone())])?;
        assert_eq!(requested(&paths)?, [true; 4], "{args:?}");
        Ok(output)
    };

    let forced = run_confirmed(&["cleanup:run", "--force"], None)?;
    let confirmed = run_confirmed(
        &["cleanup:run"],
        Some(Step::Answer(Answer::Confirmed(true))),
    )?;

    assert_eq!(confirmed, forced);
    assert_debug_snapshot!(forced);
    Ok(())
}

#[test]
fn cleanup_run_with_nothing_waiting_asks_nothing() -> Result<()> {
    let (_tempdir, _paths, environment) = cli_home()?;

    let output = run_pv(&["cleanup:run"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_debug_snapshot!(output);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn status_groups_waiting_data_by_project_and_deletion_time() -> Result<()> {
    let (_tempdir, paths, environment) = diagnostic_home()?;
    seed_waiting(&paths)?;
    let mut database = Database::open(&paths)?;
    execute_batch(
        &mut database,
        "UPDATE pending_cleanups SET created_at = '2099-01-01T00:00:00Z';
        UPDATE pending_cleanups SET reason = 'unlinked' WHERE project_slug = 'acme-fix';
        UPDATE pending_cleanups SET created_at = '2020-01-01T00:00:00Z', last_error = 'locked'
        WHERE generated_name = 'acme_feat_app';",
    )?;

    for (name, delay) in [
        ("status_with_a_cleanup_period", CleanupDelay::default()),
        ("status_without_automatic_cleanup", CleanupDelay::Never),
    ] {
        database.record_cleanup_delay(delay)?;
        let text = environment.run_read_only(&["status"])?.stdout;
        let (_, section) = text.split_once("Waiting for deletion:\n").unwrap();
        let (section, _) = section.split_once("Recent errors:").unwrap();
        let json = environment.run_read_only(&["status", "--json"])?.stdout;
        let json: serde_json::Value = serde_json::from_str(&json)?;
        assert_snapshot!(name, format!("{section}\n{:#}", json["pending_cleanups"]));
    }
    Ok(())
}
