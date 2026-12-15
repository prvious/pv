#[cfg(target_os = "macos")]
use std::io::{BufRead, BufReader, Write, copy, sink};
#[cfg(target_os = "macos")]
use std::net::Shutdown;
#[cfg(target_os = "macos")]
use std::os::unix::net::UnixListener;
#[cfg(target_os = "macos")]
use std::thread;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use cli::run_with_environment;
use insta::assert_debug_snapshot;
use state::{Database, JobsLock, PvPaths};
#[cfg(target_os = "macos")]
use support::resource_cli::{
    ClosedStderr, ResourceCliSpec, prepare_existing_release, resource_manifest, resource_records,
};
use support::resource_cli::{ScriptedClient, TestEnvironment, outside_project};

use crate::support;
#[cfg(target_os = "macos")]
use crate::support::daemon_fixture::run_with_daemon_fixture;
use crate::support::run_pv;
#[cfg(target_os = "macos")]
use crate::support::tempdir_settings;

#[cfg(target_os = "macos")]
const RESOURCE: ResourceCliSpec = ResourceCliSpec {
    resource_name: "mysql",
    executable_path: "bin/mysqld",
};
#[cfg(target_os = "macos")]
const DEFAULT_TRACK: &str = "8.0";
#[cfg(target_os = "macos")]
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
        let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

        let output = run_pv(command, &environment)?;

        outputs.push((
            command.join(" "),
            format!("{output:?}").replace(tempdir.path().as_str(), "<tempdir>"),
        ));
        assert_eq!(environment.text_request_count(), 0, "{command:?}");
        assert_eq!(environment.byte_request_count(), 0, "{command:?}");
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

#[cfg(target_os = "macos")]
#[test]
fn artifact_mutation_releases_jobs_lock_before_daemon_submission() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    let paths = PvPaths::for_home(&home);
    let artifact = RESOURCE.artifact(NEW_VERSION);
    prepare_existing_release(&home, DEFAULT_TRACK, &artifact)?;
    state::fs::ensure_layout(&paths)?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&resource_manifest(
            DEFAULT_TRACK,
            &[&artifact],
            RESOURCE,
        )),
    );

    let (output, requests) = run_with_daemon_fixture(
        listener,
        1,
        || run_pv(&["mysql:install"], &environment),
        |request| {
            let _jobs_lock = JobsLock::acquire(&paths)?;
            let response = format!(
                r#"{{"type":"response","protocol_version":{},"status":"accepted","message":"job accepted","job_id":"job_lock_1"}}"#,
                daemon::PROTOCOL_VERSION
            );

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

#[cfg(target_os = "macos")]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "CLI test runs a bounded fake Unix socket daemon"
)]
fn artifact_mutation_retries_reconciliation_after_jobs_lock_handoff() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    let paths = PvPaths::for_home(&home);
    let artifact = RESOURCE.artifact(NEW_VERSION);
    prepare_existing_release(&home, DEFAULT_TRACK, &artifact)?;
    state::fs::ensure_layout(&paths)?;
    let listener = UnixListener::bind(paths.daemon_socket().as_std_path())?;
    listener.set_nonblocking(true)?;
    let daemon_paths = paths.clone();
    let daemon_thread = thread::spawn(move || -> anyhow::Result<Vec<serde_json::Value>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let accept = || -> anyhow::Result<std::os::unix::net::UnixStream> {
            loop {
                match listener.accept() {
                    Ok((stream, _address)) => return Ok(stream),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };
        let mut requests = Vec::new();

        let mut stream = accept()?;
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut request = String::new();
        BufReader::new(stream.try_clone()?).read_line(&mut request)?;
        requests.push(serde_json::from_str(request.trim_end())?);
        let jobs_lock = JobsLock::acquire(&daemon_paths)?;
        let mut response = format!(
            r#"{{"type":"response","protocol_version":{},"status":"error","message":"state error: PV self-update/daemon mutation coordination is active; the OS lock is held on {}"}}"#,
            daemon::PROTOCOL_VERSION,
            daemon_paths.jobs_lock()
        );
        response.push('\n');
        stream.write_all(response.as_bytes())?;
        stream.shutdown(Shutdown::Write)?;
        copy(&mut stream, &mut sink())?;
        drop(jobs_lock);

        let mut stream = accept()?;
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut request = String::new();
        BufReader::new(stream.try_clone()?).read_line(&mut request)?;
        requests.push(serde_json::from_str(request.trim_end())?);
        let mut response = format!(
            r#"{{"type":"response","protocol_version":{},"status":"accepted","message":"job accepted","job_id":"job_lock_2"}}"#,
            daemon::PROTOCOL_VERSION
        );
        response.push('\n');
        stream.write_all(response.as_bytes())?;
        stream.shutdown(Shutdown::Write)?;
        copy(&mut stream, &mut sink())?;

        Ok(requests)
    });
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&resource_manifest(
            DEFAULT_TRACK,
            &[&artifact],
            RESOURCE,
        )),
    );

    let mut stdout = Vec::new();
    let exit_code = run_with_environment(
        ["pv", "mysql:install"],
        &environment,
        &mut stdout,
        &mut ClosedStderr,
    )?;
    let requests = daemon_thread
        .join()
        .map_err(|_error| anyhow::anyhow!("fake daemon thread panicked"))??;
    let records = resource_records(&Database::open(&paths)?, tempdir.path())?;

    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((exit_code, String::from_utf8(stdout)?, requests, records,),);

    Ok(())
}
