use std::collections::BTreeMap;
use std::process::ExitCode;

use crate::support::{TestEnvironment, acme_project, run_pv};
use camino::Utf8Path;
use state::testing::project_input;
use state::{Database, PvPaths, ResourceTrack, RuntimeObservedStatus, RuntimeSubject};

#[test]
fn mailpit_open_opens_running_dashboard_without_mutating_state() -> anyhow::Result<()> {
    let (_tempdir, paths, project) = acme_project("mailpit:\n  version: \"1.0\"\n")?;
    let project = record_linked_mailpit_project(&paths, &project)?;
    let environment = TestEnvironment::new(paths.home(), &project.path);
    let before = observed_mailpit_state(&paths)?;

    let output = run_pv(&["mailpit:open"], &environment)?;
    let after = observed_mailpit_state(&paths)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        output.stdout,
        "Opened Mailpit dashboard at http://127.0.0.1:8025\n"
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        environment.opened_urls(),
        vec!["http://127.0.0.1:8025".to_string()]
    );
    assert_eq!(after, before);

    Ok(())
}

fn record_linked_mailpit_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
) -> anyhow::Result<state::ProjectRecord> {
    let mut database = Database::open(paths)?;
    let project = database
        .link_project(project_input(project_path, "acme.test", None))?
        .project;

    database
        .replace_project_managed_resources(&project.id, &[ResourceTrack::new("mailpit", "1.0")])?;
    database.record_managed_resource_track_env_context(
        "mailpit",
        "1.0",
        &BTreeMap::from([
            ("smtp_host".to_string(), "127.0.0.1".to_string()),
            ("smtp_port".to_string(), "1025".to_string()),
            (
                "dashboard_url".to_string(),
                "http://127.0.0.1:8025".to_string(),
            ),
        ]),
    )?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("mailpit", "1.0"),
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;

    Ok(project)
}

fn observed_mailpit_state(
    paths: &PvPaths,
) -> anyhow::Result<(
    state::ManagedResourceTrackRecord,
    Vec<state::RuntimeObservedStateRecord>,
)> {
    let database = Database::open(paths)?;

    Ok((
        database.managed_resource_track("mailpit", "1.0")?,
        database.runtime_observed_states()?,
    ))
}
