use std::collections::BTreeMap;
use std::process::ExitCode;

use crate::support::{TestEnvironment, register_project, run_pv};
use pv_fake::acme_project;
use state::{Database, ResourceTrack, RuntimeObservedStatus, RuntimeSubject};

#[test]
fn mailpit_open_opens_running_dashboard_without_mutating_state() -> anyhow::Result<()> {
    let (_tempdir, paths, project) = acme_project("mailpit:\n  version: \"1.0\"\n")?;
    let project = register_project(paths.home(), &project, Some("acme.test"))?;
    let environment = TestEnvironment::new(paths.home(), &project.path);
    let mut database = Database::open(&paths)?;
    let track = ResourceTrack::new("mailpit", "1.0");
    let url = "http://127.0.0.1:8025";
    database.replace_project_managed_resources(&project.id, &[track])?;
    database.record_managed_resource_track_env_context(
        "mailpit",
        "1.0",
        &BTreeMap::from([
            ("smtp_host".into(), "127.0.0.1".into()),
            ("smtp_port".into(), "1025".into()),
            ("dashboard_url".into(), url.into()),
        ]),
    )?;
    let idle = run_pv(&["mail:open"], &environment)?;
    assert!(environment.opened_urls().is_empty());
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("mailpit", "1.0"),
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;
    let state = || -> anyhow::Result<_> {
        Ok((
            database.managed_resource_track("mailpit", "1.0")?,
            database.runtime_observed_states()?,
        ))
    };
    let before = state()?;
    let output = run_pv(&["mailpit:open"], &environment)?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        output.stdout,
        format!("Opened Mailpit dashboard at {url}\n")
    );
    assert!(output.stderr.is_empty());
    assert_eq!(run_pv(&["mail:open"], &environment)?, output);
    assert_eq!(environment.opened_urls(), [url, url]);
    assert_eq!(state()?, before);

    database.replace_project_managed_resources(&project.id, &[])?;
    assert_eq!(run_pv(&["mailpit:open"], &environment)?, idle);
    assert_eq!(environment.opened_urls(), [url, url]);
    Ok(())
}
