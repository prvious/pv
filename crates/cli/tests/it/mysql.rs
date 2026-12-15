use crate::support::daemon_fixture;
use crate::support::resource_cli::{
    ClosedStderr, ResourceCliSpec, ScriptedClient, outside_project, prepare_existing_release,
    resource_manifest, resource_records,
};
use crate::support::{TestEnvironment, run_pv, tempdir_settings};
use camino_tempfile::Utf8TempDir;
use cli::run_with_environment;
use insta::assert_debug_snapshot;
use protocol::DaemonResponse;
use state::{Database, JobsLock, PvPaths};

const RESOURCE: ResourceCliSpec = ResourceCliSpec {
    resource_name: "mysql",
    executable_path: "bin/mysqld",
};
const DEFAULT_TRACK: &str = "8.0";
const NEW_VERSION: &str = "8.0.36-pv1";

const DIRECT_ARTIFACT_MUTATIONS: &[&[&str]] = &[
    &["mysql:install"],
    &["mysql:update"],
    &["composer:install"],
    &["composer:update"],
    &["php:install"],
    &["php:update"],
    &["php:use", "8.4", "--global"],
];

#[test]
fn direct_artifact_mutations_reject_active_daemon_jobs_lock() -> anyhow::Result<()> {
    let mut outputs = Vec::new();

    for command in DIRECT_ARTIFACT_MUTATIONS {
        let (tempdir, home, current_dir) = outside_project()?;
        let paths = PvPaths::for_home(&home);
        let _jobs_lock = JobsLock::acquire(&paths)?;
        let environment = TestEnvironment::offline(&home, &current_dir);

        let output = run_pv(command, &environment)?;

        outputs.push((
            command.join(" "),
            format!("{output:?}").replace(tempdir.path().as_str(), "<tempdir>"),
        ));
        assert_eq!(environment.client.text_request_count(), 0, "{command:?}");
        assert_eq!(environment.client.byte_request_count(), 0, "{command:?}");
        let database = Database::open(&paths)?;
        assert!(
            database.managed_resource_tracks()?.is_empty(),
            "{command:?}"
        );
        assert_eq!(database.global_php_default_track()?, None, "{command:?}");
    }

    assert_debug_snapshot!(outputs);

    Ok(())
}

fn mysql_fixture() -> anyhow::Result<(Utf8TempDir, PvPaths, TestEnvironment)> {
    let (tempdir, home, current_dir) = outside_project()?;
    let paths = PvPaths::for_home(&home);
    let artifact = RESOURCE.artifact(NEW_VERSION);
    prepare_existing_release(&home, DEFAULT_TRACK, &artifact)?;
    state::fs::ensure_layout(&paths)?;
    let environment = TestEnvironment::for_resources(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&resource_manifest(
            DEFAULT_TRACK,
            &[&artifact],
            RESOURCE,
        )),
    );

    Ok((tempdir, paths, environment))
}

#[test]
fn artifact_mutation_releases_jobs_lock_before_daemon_submission() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = mysql_fixture()?;
    let output = daemon_fixture::serve(
        &paths,
        1,
        || run_pv(&["mysql:install"], &environment),
        |_| {
            let _jobs_lock = JobsLock::acquire(&paths)?;
            let accepted = DaemonResponse::accepted("job accepted", "job_lock_1");
            Ok(daemon_fixture::reconcile(serde_json::to_string(&accepted)?))
        },
    )?;
    let records = resource_records(&Database::open(&paths)?, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, records));

    Ok(())
}

#[test]
fn artifact_mutation_retries_reconciliation_after_jobs_lock_handoff() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = mysql_fixture()?;
    let mut competing_lock = None;
    let (exit_code, stdout) = daemon_fixture::serve(
        &paths,
        2,
        || {
            let mut stdout = Vec::new();
            let exit_code = run_with_environment(
                ["pv", "mysql:install"],
                &environment,
                &mut stdout,
                &mut ClosedStderr,
            )?;
            Ok((exit_code, stdout))
        },
        |number| {
            let response = if number == 1 {
                // Keep the competing mutation live through the rejection.
                competing_lock = Some(JobsLock::acquire(&paths)?);
                let error = JobsLock::acquire(&paths).unwrap_err();
                DaemonResponse::error(daemon::DaemonError::from(error).to_string())
            } else {
                drop(competing_lock.take());
                DaemonResponse::accepted("job accepted", "job_lock_2")
            };
            Ok(daemon_fixture::reconcile(serde_json::to_string(&response)?))
        },
    )?;
    let records = resource_records(&Database::open(&paths)?, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((exit_code, String::from_utf8(stdout)?, records));

    Ok(())
}
