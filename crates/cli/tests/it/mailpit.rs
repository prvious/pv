use std::collections::BTreeMap;
use std::process::ExitCode;

use crate::support::{TestEnvironment, run_pv};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use state::testing::project_input;
use state::{
    Database, ProjectManagedResourceInput, PvPaths, RuntimeObservedStatus, RuntimeSubject,
};

#[test]
fn mailpit_open_opens_running_dashboard_without_mutating_state() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    fs_err::write(project.join("pv.yml"), "mailpit:\n  version: \"1.0\"\n")?;
    let paths = PvPaths::for_home(home.clone());
    let project = record_linked_mailpit_project(&paths, &project)?;
    let environment = TestEnvironment::new(&home, &project.path);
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

    database.replace_project_managed_resources(
        &project.id,
        &[ProjectManagedResourceInput {
            resource_name: "mailpit".to_string(),
            track: "1.0".to_string(),
        }],
    )?;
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
        RuntimeSubject::Resource {
            name: "mailpit".to_string(),
            track: "1.0".to_string(),
        },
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
