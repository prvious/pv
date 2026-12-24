#[cfg(target_os = "macos")]
use std::process::Command;

use crate::support::daemon_fixture;
use crate::support::resource_cli::{
    ClosedStderr, cli_artifact, prepare_existing_release, resource_environment, resource_records,
};
use crate::support::{TestEnvironment, register_project, run_pv, tempdir_settings};
use camino_tempfile::Utf8TempDir;
use cli::run_with_environment;
use insta::assert_debug_snapshot;
use protocol::DaemonResponse;
use pv_fake::{acme_project, write_fixture};
use state::fs::MYSQL_IMPORT_DIR;
use state::testing::{env_context, test_home};
use state::{Database, JobsLock, PortRequest, PvPaths, ResourceTrack};

const DEFAULT_TRACK: &str = "8.0";
const NEW_VERSION: &str = "8.0.36-pv1";

const DIRECT_ARTIFACT_MUTATIONS: &[&[&str]] = &[
    &["mysql:install"],
    &["mysql:update"],
    &["composer:install"],
    &["composer:update"],
    &["php:install"],
    &["php:use", "8.4", "--global"],
];

#[test]
fn direct_artifact_mutations_reject_active_daemon_jobs_lock() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let _jobs_lock = JobsLock::acquire(&paths)?;
    let environment = TestEnvironment::offline(paths.home(), tempdir.path());
    let mut outputs = Vec::new();
    for command in DIRECT_ARTIFACT_MUTATIONS {
        let output = run_pv(command, &environment)?;

        outputs.push((
            command.join(" "),
            format!("{output:?}").replace(tempdir.path().as_str(), "<tempdir>"),
        ));
        environment.assert_offline();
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
    let (tempdir, paths) = test_home()?;
    let artifact = cli_artifact("mysql", NEW_VERSION);
    prepare_existing_release(paths.home(), DEFAULT_TRACK, &artifact)?;
    state::fs::ensure_layout(&paths)?;
    let environment =
        resource_environment(paths.home(), tempdir.path(), DEFAULT_TRACK, &[&artifact]);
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

#[test]
fn mysql_import_refuses_unsafe_or_ambiguous_dumps_before_running_sql() -> anyhow::Result<()> {
    let (tempdir, paths, project) =
        acme_project("mysql:\n  version: \"8.4\"\n  allocations:\n    app: {}\n    reports: {}\n")?;
    let record = register_project(paths.home(), &project, None)?;
    let artifact = tempdir.path().join("mysql-artifact");
    write_fixture(&artifact.join("bin/mysql"), "")?;
    let mut database = Database::open(&paths)?;
    database
        .replace_project_managed_resources(&record.id, &[ResourceTrack::new("mysql", "8.4")])?;
    database.record_managed_resource_track_installed("mysql", "8.4", "8.4.9-pv1", &artifact)?;
    database.record_managed_resource_track_env_context(
        "mysql",
        "8.4",
        &env_context(&[("username", "root"), ("password", "password")]),
    )?;
    // Nothing listens on the port, so a row that reached MySQL would fail differently.
    database.assign_port(
        PortRequest::resource("mysql", "8.4", "mysql", pv_fake::port()?),
        |_| true,
    )?;
    // PV recorded `app` on this track. Only the config mentions `reports`.
    database.replace_project_resource_allocations(
        &record.id,
        "mysql",
        "8.4",
        &[("app", "acme_app")],
    )?;
    let environment = TestEnvironment::new(paths.home(), &record.path);
    let mut outputs = Vec::new();
    #[cfg(target_os = "macos")]
    {
        // Finder's Locked flag must not survive on PV's private snapshot.
        let dump = project.join("locked.sql");
        fs_err::write(&dump, "USE app; LOCK TABLES t WRITE;")?;
        let command = ["mysql:import", "locked.sql", "--yes"];
        let original = run_pv(&command, &environment)?;
        let flags = |value: &str| {
            Command::new("/usr/bin/chflags")
                .arg(value)
                .arg(&dump)
                .status()
        };
        assert!(flags("uchg")?.success());
        let locked = run_pv(&command, &environment);
        assert!(flags("nouchg")?.success());
        assert_eq!(locked?, original);
        assert!(!paths.run().join(MYSQL_IMPORT_DIR).exists());
    }
    for (case, dump, options) in [
        (
            "SQL only a newer server would run",
            &b"-- Database: app\nUPDATE t SET a = 1 /*!90700 , b = LOAD_FILE('/etc/passwd') */;\n"[..],
            &["--yes"][..],
        ),
        (
            "server-scoped SQL",
            b"-- Database: app\nSET GLOBAL general_log = ON;\n",
            &["--yes"],
        ),
        (
            "databases without a recorded allocation",
            b"USE app;\nCREATE TABLE a (id INT);\nUSE orders;\nCREATE TABLE o (id INT);\nUSE `Mixed-Name`;\nCREATE TABLE m (id INT);\nUSE reports;\nCREATE TABLE r (id INT);\n",
            &["--yes"],
        ),
        (
            "statement before any database",
            b"CREATE TABLE t (id INT);\n",
            &["--yes"],
        ),
        (
            "mapping the dump does not use",
            b"-- Database: app\nCREATE TABLE t (id INT);\n",
            &["--map", "shpo=store", "--yes"],
        ),
        (
            "explicit mapping to a pending allocation overrides the default",
            b"USE app; CREATE TABLE t (id INT);\n",
            &["--map", "app=reports", "--yes"],
        ),
        (
            "explicit mapping to an undeclared allocation overrides the default",
            b"-- Database: app\nCREATE TABLE t (id INT);\n",
            &["--map", "app=backpu", "--yes"],
        ),
        (
            "two sources use one allocation",
            b"USE app; CREATE TABLE t (id INT); USE copy; CREATE TABLE u (id INT);\n",
            &["--map", "copy=app", "--yes"],
        ),
        (
            "dump ends before the transaction commits",
            b"USE app;\nCREATE TABLE draft (id INT);\nSTART TRANSACTION;\nINSERT INTO draft VALUES (1);\n",
            &["--yes"],
        ),
        (
            "dump interrupted after a complete insert",
            b"USE app;\nLOCK TABLES draft WRITE;\nINSERT INTO draft VALUES (1);\n",
            &["--yes", "--force"],
        ),
        (
            "user table references a system schema",
            b"USE app;\nCREATE VIEW v AS SELECT id FROM mysql.accounts;\n",
            &["--yes"],
        ),
        (
            "server-scoped SQL after a byte order mark",
            b"\xef\xbb\xbf-- Database: app\nSET GLOBAL general_log = ON;\n",
            &["--yes"],
        ),
        (
            "compressed dump",
            b"\x1f\x8b\x08\x00gzip bytes",
            &["--yes"],
        ),
        (
            "no terminal to confirm",
            b"-- Database: app\nCREATE TABLE t (id INT);\n",
            &[],
        ),
    ] {
        fs_err::write(project.join("dump.sql"), dump)?;
        let mut command = vec!["mysql:import", "dump.sql"];
        command.extend_from_slice(options);
        outputs.push((case, run_pv(&command, &environment)?));
    }

    // A second import must leave the running import's private files alone.
    let _jobs_lock = JobsLock::acquire(&paths)?;
    let active = paths.run().join(MYSQL_IMPORT_DIR).join("active.sql");
    write_fixture(&active, "SELECT 1;")?;
    outputs.push((
        "another import is active",
        run_pv(&["mysql:import", "dump.sql", "--yes"], &environment)?,
    ));
    assert!(active.is_file());

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(outputs);

    Ok(())
}
