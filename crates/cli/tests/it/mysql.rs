use std::os::unix::net::UnixListener;

use crate::support::daemon_fixture::run_with_daemon_fixture;
use crate::support::resource_cli::{
    ClosedStderr, ResourceCliSpec, ScriptedClient, outside_project, prepare_existing_release,
    resource_manifest, resource_records,
};
use crate::support::{TestEnvironment, run_pv, tempdir_settings};
use camino_tempfile::Utf8TempDir;
use cli::run_with_environment;
use insta::assert_debug_snapshot;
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

fn mysql_fixture() -> anyhow::Result<(Utf8TempDir, PvPaths, UnixListener, TestEnvironment)> {
    let (tempdir, home, current_dir) = outside_project()?;
    let paths = PvPaths::for_home(&home);
    let artifact = RESOURCE.artifact(NEW_VERSION);
    prepare_existing_release(&home, DEFAULT_TRACK, &artifact)?;
    state::fs::ensure_layout(&paths)?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    let environment = TestEnvironment::for_resources(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&resource_manifest(
            DEFAULT_TRACK,
            &[&artifact],
            RESOURCE,
        )),
    );

    Ok((tempdir, paths, listener, environment))
}

fn accepted(id: &str) -> String {
    format!(
        r#"{{"type":"response","protocol_version":{},"status":"accepted","message":"job accepted","job_id":"{id}"}}"#,
        daemon::PROTOCOL_VERSION
    )
}

#[test]
fn artifact_mutation_releases_jobs_lock_before_daemon_submission() -> anyhow::Result<()> {
    let (tempdir, paths, listener, environment) = mysql_fixture()?;
    let (output, requests) = run_with_daemon_fixture(
        listener,
        1,
        || run_pv(&["mysql:install"], &environment),
        |request| {
            let _jobs_lock = JobsLock::acquire(&paths)?;
            let response = accepted("job_lock_1");
            Ok((
                serde_json::from_str::<serde_json::Value>(request)?,
                response,
            ))
        },
    )?;
    let [request] = requests.as_slice() else {
        anyhow::bail!("expected one MySQL daemon request, got {requests:?}");
    };
    let records = resource_records(&Database::open(&paths)?, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, request, records,),);

    Ok(())
}

#[test]
fn artifact_mutation_retries_reconciliation_after_jobs_lock_handoff() -> anyhow::Result<()> {
    let (tempdir, paths, listener, environment) = mysql_fixture()?;
    let mut competing_lock = None;
    let ((exit_code, stdout), requests) = run_with_daemon_fixture(
        listener,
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
        |request| {
            let response = if let Some(lock) = competing_lock.take() {
                drop(lock);
                accepted("job_lock_2")
            } else {
                // Keep the competing mutation live through the rejection.
                competing_lock = Some(JobsLock::acquire(&paths)?);
                format!(
                    r#"{{"type":"response","protocol_version":{},"status":"error","message":"state error: PV self-update/daemon mutation coordination is active; the OS lock is held on {}"}}"#,
                    daemon::PROTOCOL_VERSION,
                    paths.jobs_lock()
                )
            };
            Ok((
                serde_json::from_str::<serde_json::Value>(request)?,
                response,
            ))
        },
    )?;
    let records = resource_records(&Database::open(&paths)?, tempdir.path())?;

    assert_eq!(requests[0], requests[1]);
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((exit_code, String::from_utf8(stdout)?, requests, records,),);

    Ok(())
}
