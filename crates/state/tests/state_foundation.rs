#![cfg(test)]

use std::assert_matches;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anyhow::{Context, Result};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::{Settings, assert_debug_snapshot};
use rusqlite::{Connection, params};
use state::JobDiagnosticSubject::{
    GatewayRuntime, Project, Resource, SystemReconciliation, UpdateAssessment,
};
use state::LinkProjectStatus::{Created, Unchanged, Updated};
use state::ProjectMode::{ResourceOnly, Served};
use state::ResourceAllocationStatus::{Desired, Inactive, Ready};
use state::RuntimeObservedStatus::{Degraded, Failed, Pending, Running};
use state::RuntimeSubject::Gateway;
use state::testing::{
    DEFAULT_MIGRATIONS, Migration, env_context, execute, execute_batch, initialized_home,
    open_with_migrations, project_input, query_i64, relink_input, rendered_project,
    resource_only_input, test_database, test_home, worktree_input,
};
use state::{
    CleanupDelay, CleanupReason, Database, HelperLifecycleLock, JobDiagnosticSubject, JobStatus,
    JobsLock, LinkProjectInput, ManagedResourceDesiredState, ManagedResourceTrackInstallInput,
    ManagedResourceTrackRecord, MonitorReservation, PortOwner, PortRequest,
    ProjectEnvObservedStatus, ProjectEnvWarning, ProjectPhpRuntimeInput,
    ProjectReconciliationStateInput, ProjectRecord, PvPaths, RUNTIME_PORTS,
    ResourceAllocationRecord, ResourceTrack, RestoredData, RuntimeLifecycleLock, RuntimeSubject,
    StateError, UNLINKED_CLEANUP_DELAY, UnlinkedProject, UpdateLock, app_release,
    php_runtime_input,
};
use time::{Duration, OffsetDateTime};

#[test]
fn first_discovered_apply_and_setup_admission_commit_atomically() -> Result<()> {
    let (directory, paths, mut database) = test_database()?;
    let source = link_test_project(&mut database, directory.path(), "source")?;
    let project = database.link_discovered_project(worktree_input(
        &source,
        "atomicid",
        &directory.path().join("worktrees/atomic"),
        ResourceOnly,
    ))?;
    let input = ProjectReconciliationStateInput {
        setup_hook_log: Some(paths.project_hook_log(&project.id)),
        env_message: Some("ready".to_owned()),
        ..rendered_project(&project, ResourceOnly)
    };
    execute_batch(
        &mut database,
        "CREATE TRIGGER reject_setup BEFORE INSERT ON jobs WHEN NEW.kind = 'hooks' BEGIN SELECT RAISE(FAIL, 'fixture setup admission failed'); END;",
    )?;
    assert!(matches!(
        database.finalize_project_reconciliation(input.clone()),
        Err(StateError::Sqlite(_))
    ));
    assert!(database.require_project(&project.id)?.is_held());
    assert!(database.project_env_observed_state(&project.id)?.is_none());
    assert!(database.recent_jobs()?.is_empty());
    assert_eq!(database.project_by_id(&project.id)?, Some(project.clone()));
    execute_batch(&mut database, "DROP TRIGGER reject_setup")?;
    let (_project, queued) = database.finalize_project_reconciliation(input.clone())?;
    let queued = queued.context("first apply did not admit setup")?;
    assert_eq!(queued, "job_000001");
    assert!(!database.require_project(&project.id)?.is_held());
    assert_eq!(
        database
            .project_env_observed_state(&project.id)?
            .map(|state| state.status),
        Some(ProjectEnvObservedStatus::Rendered)
    );
    assert_eq!(
        database
            .active_hook_job(&format!("project:{}", project.id))?
            .map(|job| job.id),
        Some(queued.clone())
    );
    let (_project, repeated) = database.finalize_project_reconciliation(input)?;
    assert!(repeated.is_none());
    assert_eq!(database.recent_jobs()?.len(), 1);
    // A crash before handoff leaves the atomic row for normal startup failure recovery.
    database.fail_running_jobs("fixture daemon restarted before handoff")?;
    let interrupted = database.job(&queued)?.context("setup row disappeared")?;
    assert_eq!(interrupted.status, JobStatus::Failed);
    assert!(
        interrupted
            .error
            .as_deref()
            .is_some_and(|error| error.contains(paths.project_hook_log(&project.id).as_str()))
    );
    // The same flag on an ordinary Project never admits daemon setup.
    let (_source, ordinary) =
        database.finalize_project_reconciliation(ProjectReconciliationStateInput {
            setup_hook_log: Some(paths.project_hook_log(&source.id)),
            ..rendered_project(&source, source.mode)
        })?;
    assert!(ordinary.is_none());
    assert_eq!(database.recent_jobs()?.len(), 1);
    Ok(())
}

#[test]
fn finished_foreground_jobs_are_atomic_with_their_diagnostic_outcomes() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;
    execute_batch(
        &mut database,
        "CREATE TRIGGER reject_outcome BEFORE INSERT ON job_diagnostic_outcomes
             BEGIN SELECT RAISE(ABORT, 'fixture outcome recording failure'); END;",
    )?;
    for (outcome, verified) in [(Ok("completed"), true), (Err("setup failed"), false)] {
        let error = database.record_hook_run("project:fixture", outcome, verified);
        assert!(
            matches!(error, Err(StateError::Sqlite(error)) if error.to_string() == "fixture outcome recording failure")
        );
        assert!(database.recent_jobs()?.is_empty());
        assert!(database.active_hook_job("project:fixture")?.is_none());
    }
    execute_batch(&mut database, "DROP TRIGGER reject_outcome")?;
    let failed_id = database.record_hook_run("project:fixture", Err("setup failed"), true)?;
    let succeeded_id = database.record_hook_run("project:fixture", Ok("completed"), true)?;
    assert!(database.active_hook_job("project:fixture")?.is_none());
    assert!(database.unresolved_job_failures()?.is_empty());
    let failed = database.job(&failed_id)?.unwrap();
    let succeeded = database.job(&succeeded_id)?.unwrap();
    assert_eq!(failed.status, JobStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("setup failed"));
    assert_eq!(succeeded.status, JobStatus::Succeeded);
    assert_eq!(succeeded.summary.as_deref(), Some("completed"));
    Ok(())
}

#[test]
fn worktree_prepare_failures_stop_counting_once_the_worktree_is_linked() -> Result<()> {
    let (temporary, _, mut database) = test_database()?;
    let source = link_test_project(&mut database, temporary.path(), "source")?;
    let scope = format!("worktree:{}:tree", source.id);
    let prepare = database.start_job("hooks", &scope)?;
    database.fail_job(&prepare.id, "prepare: `exit 1` exited with status 1")?;
    assert_eq!(database.unresolved_job_failures()?.len(), 1);
    database.link_discovered_project(worktree_input(
        &source,
        "tree",
        &temporary.path().join("worktrees/tree"),
        ResourceOnly,
    ))?;
    assert!(database.unresolved_job_failures()?.is_empty());
    Ok(())
}

#[test]
fn hook_approvals_match_exact_commands_per_folder() -> Result<()> {
    let (temporary, _, mut database) = test_database()?;
    let acme = temporary.path().join("acme");
    let other = temporary.path().join("other");
    let commands = [
        "composer install".to_string(),
        "pnpm build".to_string(),
        "composer install".to_string(),
    ];
    assert_eq!(
        database.unapproved_hook_commands(&acme, &commands)?,
        ["composer install", "pnpm build"]
    );
    database.approve_hook_commands(&acme, &commands[..1])?;
    assert_eq!(
        database.unapproved_hook_commands(&acme, &commands)?,
        ["pnpm build"]
    );
    // A changed command and another folder each need their own approval.
    assert_eq!(
        database.unapproved_hook_commands(&acme, &["composer install --no-dev".to_string()])?,
        ["composer install --no-dev"]
    );
    assert_eq!(
        database.unapproved_hook_commands(&other, &commands)?,
        ["composer install", "pnpm build"]
    );
    Ok(())
}

#[test]
fn hook_approvals_expire_after_their_last_project_is_unlinked() -> Result<()> {
    let (temporary, paths, mut database) = test_database()?;
    let connection = Connection::open(paths.db())?;
    let acme = temporary.path().join("acme");
    let unrelated = temporary.path().join("unrelated");
    let commands = ["composer install".to_owned()];
    // `pv hooks:trust` approves folders without a linked Project too.
    for folder in [&acme, &unrelated] {
        database.approve_hook_commands(folder, &commands)?;
    }
    let approved = |database: &Database, folder: &Utf8Path| -> Result<bool> {
        Ok(database
            .unapproved_hook_commands(folder, &commands)?
            .is_empty())
    };
    let wait = |minutes: i64| -> Result<()> {
        connection.execute(
            "UPDATE hook_approvals
            SET unlinked_at = strftime('%Y-%m-%dT%H:%M:%SZ', unlinked_at, ?1)",
            [format!("-{minutes} minutes")],
        )?;
        Ok(())
    };

    let project = link_test_project(&mut database, temporary.path(), "acme")?;
    database.unlink_project(&project.id)?;
    wait(29)?;
    assert!(approved(&database, &acme)?);
    // Linking in time keeps the approval for good, and the next unlink starts a new period.
    let project = link_test_project(&mut database, temporary.path(), "acme")?;
    wait(29)?;
    assert!(approved(&database, &acme)?);
    database.unlink_project(&project.id)?;
    wait(29)?;
    assert!(approved(&database, &acme)?);
    wait(1)?;
    assert!(!approved(&database, &acme)?);
    // Linking a repository there later asks again, and approving again counts.
    link_test_project(&mut database, temporary.path(), "acme")?;
    assert!(!approved(&database, &acme)?);
    database.approve_hook_commands(&acme, &commands)?;
    assert!(approved(&database, &acme)?);
    assert!(approved(&database, &unrelated)?);
    Ok(())
}

#[test]
fn hook_failures_keep_queued_log_paths_and_ignore_unlinked_subjects() -> Result<()> {
    let (temporary, _, mut database) = test_database()?;
    let source = link_test_project(&mut database, temporary.path(), "source")?;
    let project_scope = format!("project:{}", source.id);
    let worktree_scope = format!("worktree:{}:tree", source.id);
    let project = database.start_job_with_summary(
        "hooks",
        &project_scope,
        Some("setup hooks queued (log: <project-log>)"),
    )?;
    let worktree = database.start_job_with_summary(
        "hooks",
        &worktree_scope,
        Some("prepare hooks queued (log: <worktree-log>)"),
    )?;
    let absent = database.start_job("hooks", "project:absent")?;
    database.fail_running_jobs("daemon interrupted")?;
    assert_eq!(
        database.job(&absent.id)?.map(|job| job.status),
        Some(JobStatus::Failed)
    );
    let before = database
        .unresolved_job_failures()?
        .into_iter()
        .map(|failure| (failure.job.kind, failure.job.error))
        .collect::<Vec<_>>();
    let success = database.start_job("hooks", &project_scope)?;
    database.finish_job(
        &success.id,
        Ok("hooks completed"),
        &[JobDiagnosticSubject::hooks(&project_scope)],
    )?;
    let reconcile = database.start_job("reconcile", &project_scope)?;
    database.fail_job(&reconcile.id, "folder is missing")?;
    assert_eq!(database.unresolved_job_failures()?.len(), 2);
    database.unlink_project(&source.id)?;
    assert!(database.unresolved_job_failures()?.is_empty());
    assert!(database.job(&project.id)?.is_some());
    assert!(database.job(&worktree.id)?.is_some());
    assert_debug_snapshot!(before, @r#"
    [
        (
            "hooks",
            Some(
                "daemon interrupted; prepare hooks queued (log: <worktree-log>)",
            ),
        ),
        (
            "hooks",
            Some(
                "daemon interrupted; setup hooks queued (log: <project-log>)",
            ),
        ),
    ]
    "#);
    Ok(())
}

#[test]
fn starting_and_finishing_jobs_wait_for_a_competing_writer() -> Result<()> {
    // SQLite's busy handler takes a function pointer. Commit the other connection's
    // changes only when this connection actually tries to acquire the writer lock.
    thread_local! { static WRITER: Cell<Option<Connection>> = const { Cell::new(None) }; }
    let (_temporary, paths, mut database) = test_database()?;
    state::testing::transaction(&mut database, |transaction| {
        transaction.busy_handler(Some(|_| {
            WRITER
                .take()
                .is_some_and(|writer| writer.execute_batch("COMMIT").is_ok())
        }))
    })?;

    let hold_writer = |id: &str| -> Result<()> {
        let writer = Connection::open(paths.db())?;
        writer.execute_batch("BEGIN IMMEDIATE")?;
        writer.execute(
            "INSERT INTO jobs (id, kind, scope, status, started_at)
             VALUES (?1, 'reconcile', 'system', 'running', '2026-05-23T00:00:00Z')",
            [id],
        )?;
        WRITER.set(Some(writer));
        Ok(())
    };

    hold_writer("job_000001")?;
    let job = database.start_job("reconcile", "system")?;
    assert_eq!(job.id, "job_000002");
    assert_eq!(job.status, JobStatus::Running);

    hold_writer("job_000003")?;
    let hook = database.record_hook_run("project:fixture", Ok("finished"), false)?;
    assert_eq!(hook, "job_000004");
    assert_eq!(database.job(&hook)?.unwrap().status, JobStatus::Succeeded);

    hold_writer("job_000005")?;
    database.fail_job(&job.id, "failed")?;
    let failures = database.unresolved_job_failures()?;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].job.id, job.id);
    assert_eq!(failures[0].job.status, JobStatus::Failed);
    assert_eq!(
        failures[0].subject,
        JobDiagnosticSubject::SystemReconciliation
    );

    let writer = Connection::open(paths.db())?;
    writer.execute_batch(
        "BEGIN IMMEDIATE; UPDATE jobs SET status = 'succeeded' WHERE id = 'job_000001'",
    )?;
    WRITER.set(Some(writer));
    assert_eq!(database.fail_running_jobs("interrupted")?, 2);
    assert_eq!(
        database.job("job_000001")?.unwrap().status,
        JobStatus::Succeeded
    );
    assert_eq!(database.unresolved_job_failures()?[0].job.id, "job_000005");
    Ok(())
}

#[test]
fn sockets_and_logs_of_different_tracks_never_share_a_path() {
    let paths = PvPaths::for_home(Utf8Path::new("/tmp/pv-test-home"));

    assert_ne!(
        paths.worker_admin_socket("8.4+redis+xdebug"),
        paths.worker_admin_socket("8.4+redis")
    );
    assert_ne!(
        paths.resource_log("a-b", "c"),
        paths.resource_log("a", "b-c")
    );
}

#[test]
fn layout_creates_expected_directories_with_user_only_modes() -> Result<()> {
    let (_tempdir, paths) = test_home()?;

    state::fs::ensure_layout(&paths)?;

    let layout = state::fs::inspect_layout(&paths)?;
    assert!(
        layout
            .iter()
            .all(|entry| entry.mode == "700" && entry.owned_by_current_user),
        "{layout:?}"
    );
    let directories = layout.iter().map(|entry| entry.path.as_str());
    assert_eq!(
        directories.collect::<Vec<_>>(),
        [
            "~/.pv",
            "bin",
            "run",
            "logs",
            "downloads",
            "config",
            "certificates",
            "composer",
            "resources"
        ]
    );

    Ok(())
}

#[test]
fn only_matching_private_files_can_be_reused() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    let path = paths.config().join("generated");
    let alias = paths.config().join("alias");
    state::fs::write_sensitive_file(&path, "one")?;
    assert!(state::fs::sensitive_file_matches(&path, "one"));
    assert!(!state::fs::sensitive_file_matches(&path, "two"));

    state::fs::symlink_file(&path, &alias)?;
    assert!(!state::fs::sensitive_file_matches(&alias, "one"));
    state::fs::remove_file(&alias)?;
    fs_err::hard_link(&path, &alias)?;
    assert!(!state::fs::sensitive_file_matches(&path, "one"));
    state::fs::remove_file(&alias)?;

    pv_fs::set_mode(&path, 0o644)?;
    assert!(!state::fs::sensitive_file_matches(&path, "one"));
    pv_fs::set_mode(&path, 0o600)?;
    pv_fs::set_mode(paths.config(), 0o755)?;
    assert!(!state::fs::sensitive_file_matches(&path, "one"));
    Ok(())
}

#[test]
fn app_release_layout_activates_binaries_and_prunes_only_obsolete_releases() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let releases = || -> Result<Vec<String>> {
        let mut entries = state::fs::read_dir_paths(&paths.app_releases_dir())?
            .into_iter()
            .map(|path| path.file_name().unwrap().to_string())
            .collect::<Vec<_>>();
        entries.sort();
        Ok(entries)
    };

    for version in ["0.1.0", "0.2.0", "0.3.0"] {
        let source = tempdir.path().join(format!("pv-{version}"));
        let content = format!("pv {version}\n");
        state::fs::write_sensitive_file(&source, &content)?;
        app_release::install_binary(&paths, version, &source)?;
        app_release::activate(&paths, version)?;
        assert_eq!(
            app_release::active_version(&paths)?.as_deref(),
            Some(version)
        );
        let binary = paths.app_release_binary(version);
        assert_eq!(state::fs::read_to_string(&binary)?, content);
        assert_eq!(file_mode(&binary)?, "700");
    }
    assert_eq!(releases()?, ["0.1.0", "0.2.0", "0.3.0"]);

    app_release::prune(&paths, "0.2.0")?;
    assert_eq!(
        app_release::active_version(&paths)?.as_deref(),
        Some("0.3.0")
    );
    assert_eq!(releases()?, ["0.2.0", "0.3.0"]);
    assert_eq!(
        state::fs::read_to_string(&paths.app_release_binary("0.2.0"))?,
        "pv 0.2.0\n"
    );
    assert!(!state::fs::path_entry_exists(
        &paths.app_release_binary("0.1.0")
    )?);

    Ok(())
}

fn file_mode(path: &Utf8Path) -> Result<String> {
    let mode = fs_err::metadata(path)?.permissions().mode() & 0o777;

    Ok(format!("{mode:o}"))
}

#[test]
fn app_release_layout_rejects_unsafe_versions() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let source = tempdir.path().join("pv");
    state::fs::write_sensitive_file(&source, "pv\n")?;

    for version in ["", ".", "..", "../0.2.0", "0.2.0/pv", "0.2.0\\pv"] {
        assert!(matches!(
            app_release::install_binary(&paths, version, &source),
            Err(StateError::InvalidAppReleaseVersion { .. })
        ));
    }

    Ok(())
}

#[test]
fn update_and_jobs_locks_ignore_stale_files_and_exclude_only_their_own_holders() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    state::fs::write_sensitive_file(&paths.update_lock(), "leftover lock file\n")?;

    state::fs::write_sensitive_file(&paths.jobs_lock(), "leftover lock file\n")?;
    let update = UpdateLock::acquire(&paths)?;
    let jobs = JobsLock::acquire(&paths)?;
    assert!(matches!(
        UpdateLock::acquire(&paths),
        Err(StateError::CoordinationLockHeld { path }) if path == paths.update_lock()
    ));
    assert!(matches!(
        JobsLock::acquire(&paths),
        Err(StateError::CoordinationLockHeld { path }) if path == paths.jobs_lock()
    ));
    drop((update, jobs));
    let _update = UpdateLock::acquire(&paths)?;
    let _jobs = JobsLock::acquire(&paths)?;
    Ok(())
}

#[test]
fn a_concurrent_spawn_cannot_extend_a_monitor_check_but_can_hold_a_handoff() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let subject = "resources/redis/8.8";
    let check = MonitorReservation::acquire(&paths, subject)?;
    // A concurrent spawn can hold a copy until exec closes its inherited descriptors.
    let bystander = check.child_stdio()?;
    check.finish_check()?;
    let controller = MonitorReservation::acquire(&paths, subject)?;
    drop(bystander);

    let monitor = controller.child_stdio()?;
    drop(controller);
    assert!(matches!(
        MonitorReservation::acquire(&paths, subject),
        Err(StateError::CoordinationLockHeld { path }) if path == paths.monitor_lock(subject)
    ));
    drop(monitor);
    let _replacement = MonitorReservation::acquire(&paths, subject)?;
    Ok(())
}

#[test]
fn lifecycle_admission_allows_bootstrap_during_update_but_excludes_state_removal() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path());
    let mutation = RuntimeLifecycleLock::acquire_shared(&paths)?;
    let bootstrap = RuntimeLifecycleLock::acquire_shared(&paths)?;
    assert!(matches!(
        RuntimeLifecycleLock::acquire_exclusive(&paths),
        Err(StateError::CoordinationLockHeld { path }) if path == paths.runtime_lifecycle_lock()
    ));
    drop(bootstrap);
    drop(mutation);
    let removal = RuntimeLifecycleLock::acquire_exclusive(&paths)?;
    assert!(matches!(
        RuntimeLifecycleLock::acquire_shared(&paths),
        Err(StateError::CoordinationLockHeld { path }) if path == paths.runtime_lifecycle_lock()
    ));
    assert!(!paths.root().exists());
    drop(removal);
    let _admitted = RuntimeLifecycleLock::acquire_shared(&paths)?;
    Ok(())
}

#[test]
fn helper_lifecycle_lock_is_exclusive_and_preserves_home_permissions() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    state::fs::ensure_user_dir(paths.home())?;
    fs_err::set_permissions(paths.home(), std::fs::Permissions::from_mode(0o755))?;
    fs_err::write(paths.helper_lifecycle_lock(), "leftover lock file\n")?;
    let lock = HelperLifecycleLock::acquire(&paths)?;
    assert_eq!(file_mode(paths.home())?, "755");
    assert!(matches!(
        HelperLifecycleLock::acquire(&paths),
        Err(StateError::HelperLifecycleLockHeld { path }) if path == paths.helper_lifecycle_lock()
    ));
    drop(lock);
    let _lock = HelperLifecycleLock::acquire(&paths)?;
    Ok(())
}

/// macOS shares the vnode behind `/dev/fd/<n>` between all processes and threads. Every test
/// process's monitors and fakes look up the same lifeline number at once, and that must not make
/// the pipe fail its check.
#[test]
fn inherited_pipe_opens_while_its_descriptor_path_is_looked_up_elsewhere() -> Result<()> {
    let (reader, _writer) = io::pipe()?;
    let fd = reader.as_raw_fd();
    let path = format!("/dev/fd/{fd}");
    let looking_up = AtomicBool::new(true);

    let opened = thread::scope(|scope| {
        for _thread in 0..4 {
            scope.spawn(|| {
                while looking_up.load(Ordering::Relaxed) {
                    let _stat_result = rustix::fs::stat(path.as_str());
                }
            });
        }
        let opened =
            (0..10_000).try_for_each(|_attempt| state::fs::open_inherited_pipe(fd).map(drop));
        looking_up.store(false, Ordering::Relaxed);

        opened
    });

    opened?;
    let not_a_pipe = fs_err::File::open("/dev/null")?;
    assert!(state::fs::open_inherited_pipe(not_a_pipe.as_raw_fd()).is_err());

    Ok(())
}

#[test]
fn admin_port_migration_removes_current_and_legacy_rows() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let mut database = open_with_migrations(&paths, &DEFAULT_MIGRATIONS[..10])?;
    execute_batch(
        &mut database,
        "INSERT INTO resource_ports
                (resource_name, track, port_name, port, updated_at)
             VALUES
                ('caddy', '2', 'admin', 2019, '2026-08-27T00:00:00Z'),
                ('php', '8.4', 'admin', 45000, '2026-08-27T00:00:00Z'),
                ('php', '8.4', 'admin.redis', 45001, '2026-08-27T00:00:00Z'),
                ('redis', '7.2', 'service', 45002, '2026-08-27T00:00:00Z');

             INSERT INTO ports
                (owner_kind, owner_id, owner_track, port, updated_at)
             VALUES
                ('gateway', 'admin', '', 45003, '2026-08-27T00:00:00Z'),
                ('php_worker_admin', 'php', '8.3', 45004, '2026-08-27T00:00:00Z'),
                ('gateway', 'http', '', 48080, '2026-08-27T00:00:00Z');",
    )?;
    drop(database);

    let database = Database::open(&paths)?;

    let query = |sql| query_i64(&database, sql);
    assert_eq!(
        query(
            "SELECT COUNT(*) FROM pv_migrations WHERE version = 11 AND name = 'remove_admin_ports'"
        )?,
        1
    );
    assert_eq!(query("SELECT COUNT(*) FROM resource_ports")?, 1);
    assert_eq!(
        query(
            "SELECT port FROM resource_ports WHERE resource_name = 'redis' AND track = '7.2' AND port_name = 'service'"
        )?,
        45002
    );
    // The Gateway's remaining ports go with migration 18.
    assert_eq!(query("SELECT COUNT(*) FROM ports")?, 0);
    Ok(())
}

#[test]
fn database_files_are_restricted_to_the_current_user() -> Result<()> {
    let (_tempdir, paths, _database) = test_database()?;

    for name in ["pv.db", "pv.db-wal", "pv.db-shm"] {
        let metadata = fs_err::metadata(paths.root().join(name))?;
        assert_eq!(metadata.mode() & 0o777, 0o600, "{name}");
        assert_eq!(metadata.uid(), rustix::process::getuid().as_raw(), "{name}");
    }

    Ok(())
}

const FIRST: Migration = Migration::new(
    1,
    "first",
    "CREATE TABLE first_table (id TEXT PRIMARY KEY, value TEXT NOT NULL);",
);
const SECOND: Migration = Migration::new(
    2,
    "second",
    "CREATE TABLE second_table (id TEXT PRIMARY KEY);",
);

#[test]
fn migration_backup_includes_committed_wal_pages_only_when_migrations_are_pending() -> Result<()> {
    let (_tempdir, paths) = test_home()?;

    let mut database = open_with_migrations(&paths, &[FIRST])?;
    assert!(state::fs::migration_backups(&paths)?.is_empty());
    // Keep the writer open so the committed row is still in the WAL at backup time.
    execute_batch(
        &mut database,
        "INSERT INTO first_table (id, value) VALUES ('row_1','from_wal')",
    )?;
    open_with_migrations(&paths, &[FIRST, SECOND])?;
    let existing = state::fs::migration_backups(&paths)?;
    assert_eq!(existing.len(), 1);
    let backup = Connection::open(paths.root().join(&existing[0]))?;
    let backed_up_rows = backup.query_row(
        "SELECT COUNT(*) FROM first_table WHERE value = 'from_wal'",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    assert_eq!(backed_up_rows, 1);

    drop(database);
    open_with_migrations(&paths, &[FIRST, SECOND])?;
    assert_eq!(state::fs::migration_backups(&paths)?, existing);
    Ok(())
}

#[test]
fn migration_backup_retention_keeps_the_latest_five_backups() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    let manual_backup_names = [
        "pv.db.manual.bak",
        "pv.db.00000000-manual.bak",
        "pv.db.not-a-timestamp.bak",
        "pv.db.20000101-120000-0.bak",
        "pv.db.20000101-120000-01.bak",
        "pv.db.20000101-120000-+1.bak",
    ];
    let same_second =
        ["", "-1", "-2", "-3", "-10"].map(|suffix| format!("pv.db.20000101-120000{suffix}.bak"));
    for name in same_second
        .iter()
        .rev()
        .map(String::as_str)
        .chain(manual_backup_names)
    {
        Connection::open(paths.root().join(name))?;
    }
    assert_eq!(state::fs::migration_backups(&paths)?, same_second);

    let migrations = [
        Migration::new(1, "m1", "CREATE TABLE m1 (id TEXT PRIMARY KEY);"),
        Migration::new(2, "m2", "CREATE TABLE m2 (id TEXT PRIMARY KEY);"),
        Migration::new(3, "m3", "CREATE TABLE m3 (id TEXT PRIMARY KEY);"),
        Migration::new(4, "m4", "CREATE TABLE m4 (id TEXT PRIMARY KEY);"),
        Migration::new(5, "m5", "CREATE TABLE m5 (id TEXT PRIMARY KEY);"),
        Migration::new(6, "m6", "CREATE TABLE m6 (id TEXT PRIMARY KEY);"),
        Migration::new(7, "m7", "CREATE TABLE m7 (id TEXT PRIMARY KEY);"),
        Migration::new(8, "m8", "CREATE TABLE m8 (id TEXT PRIMARY KEY);"),
    ];

    for migration_count in 1..=migrations.len() {
        open_with_migrations(&paths, &migrations[..migration_count])?;
    }

    let backup_table_counts = migration_backup_table_counts(&paths)?;
    let backups = state::fs::migration_backups(&paths)?;

    for manual_backup_name in manual_backup_names {
        assert!(paths.root().join(manual_backup_name).exists());
        assert!(!backups.contains(&manual_backup_name.to_string()));
    }
    assert_eq!(backup_table_counts, [3, 4, 5, 6, 7]);

    Ok(())
}

fn state_snapshot_settings() -> Settings {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.add_filter(r#"id: "[a-z0-9]{10}""#, r#"id: "<project_id>""#);
    settings.add_filter(
        r#"project_id: "[a-z0-9]{10}""#,
        r#"project_id: "<project_id>""#,
    );

    settings
}

#[test]
fn pending_migrations_roll_back_as_one_batch_when_later_migration_fails() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    open_with_migrations(&paths, &[FIRST])?;

    let failing_migrations = [
        FIRST,
        SECOND,
        Migration::new(3, "third", "CREATE TABLE broken_sql ("),
    ];
    let result = open_with_migrations(&paths, &failing_migrations);

    assert!(matches!(
        result,
        Err(StateError::MigrationFailed {
            version: 3,
            name: "third",
            ..
        })
    ));

    let connection = Connection::open(paths.db())?;
    let state = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'second_table'),
                (SELECT COUNT(*) FROM pv_migrations)",
        [],
        |row| Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?)),
    )?;
    assert_eq!(state, (false, 1));
    Ok(())
}

#[test]
fn managed_resource_install_and_removal_batches_are_atomic() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;
    let pair = [
        (
            "php",
            "/Users/example/.pv/resources/php/8.4/releases/8.4.8-pv1",
        ),
        (
            "frankenphp",
            "/Users/example/.pv/resources/frankenphp/8.4/releases/8.4.8-pv1",
        ),
    ]
    .map(|(resource_name, path)| ManagedResourceTrackInstallInput {
        resource_name,
        track: "8.4",
        installed_version: "8.4.8-pv1",
        current_artifact_path: Utf8Path::new(path),
    });
    database.record_managed_resource_tracks_desired_and_installed(&pair)?;
    let installed = database.managed_resource_tracks()?;

    let install = database.record_managed_resource_tracks_desired_and_installed(&[
        ManagedResourceTrackInstallInput {
            resource_name: "redis",
            track: "7.2",
            installed_version: "7.2.5-pv1",
            current_artifact_path: Utf8Path::new(
                "/Users/example/.pv/resources/redis/7.2/releases/7.2.5-pv1",
            ),
        },
        ManagedResourceTrackInstallInput {
            resource_name: "mysql",
            track: "latest",
            installed_version: "8.4.0-pv1",
            current_artifact_path: Utf8Path::new(
                "/Users/example/.pv/resources/mysql/latest/releases/8.4.0-pv1",
            ),
        },
    ]);
    assert!(
        matches!(install, Err(StateError::ReservedConcreteTrack { track }) if track == "latest")
    );
    assert_eq!(database.managed_resource_tracks()?, installed);

    let php = ResourceTrack::new("php", "8.4");
    let removal = database.record_managed_resource_tracks_removal_intent(
        &[php.clone(), ResourceTrack::new("frankenphp", "latest")],
        true,
        true,
    );
    assert!(
        matches!(removal, Err(StateError::ReservedConcreteTrack { track }) if track == "latest")
    );
    assert_eq!(database.managed_resource_tracks()?, installed);

    database.record_managed_resource_tracks_removal_intent(&[php], true, true)?;
    let removed = database.managed_resource_tracks()?;
    database.request_managed_resource_install("php", "8.4")?;
    let reinstalled = database.managed_resource_tracks()?;
    let [frankenphp, php]: [_; 2] = installed.try_into().unwrap();
    assert_eq!(
        removed,
        [
            frankenphp.clone(),
            ManagedResourceTrackRecord {
                desired_state: ManagedResourceDesiredState::Removed,
                removal_prune: true,
                removal_force: true,
                updated_at: removed[1].updated_at.clone(),
                ..php.clone()
            }
        ]
    );
    assert_eq!(
        reinstalled,
        [
            frankenphp,
            ManagedResourceTrackRecord {
                updated_at: reinstalled[1].updated_at.clone(),
                ..php
            }
        ]
    );
    Ok(())
}

#[test]
fn project_demand_and_artifact_rollback_preserve_an_explicit_removal() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;
    let tracks = [ResourceTrack::new("redis", "7.2")];
    let previous = ManagedResourceTrackInstallInput {
        resource_name: "redis",
        track: "7.2",
        installed_version: "7.2.5-pv1",
        current_artifact_path: Utf8Path::new(
            "/Users/example/.pv/resources/redis/7.2/releases/7.2.5-pv1",
        ),
    };
    database.record_managed_resource_tracks_removal_intent(&tracks, true, true)?;
    let demand = database.record_managed_resource_tracks_desired(&tracks)?;
    let active = database.record_managed_resource_track_installed(
        "redis",
        "7.2",
        previous.installed_version,
        previous.current_artifact_path,
    )?;
    for track in [&demand[0], &active] {
        assert_eq!(track.desired_state, ManagedResourceDesiredState::Removed);
        assert!(track.removal_prune && track.removal_force);
    }
    assert_eq!(
        active.installed_version.as_deref(),
        Some(previous.installed_version)
    );
    let reinstalled = database.record_managed_resource_tracks_desired_and_installed(&[previous])?;
    assert_eq!(
        reinstalled[0].desired_state,
        ManagedResourceDesiredState::Installed
    );
    assert!(!reinstalled[0].removal_prune && !reinstalled[0].removal_force);
    Ok(())
}

#[test]
fn global_php_default_track_round_trips_and_rejects_invalid_tracks() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;

    assert!(matches!(
        database.record_global_php_default_track("../8.4"),
        Err(StateError::InvalidManagedResourceIdentity { kind: "track", value })
            if value == "../8.4"
    ));
    assert_eq!(database.global_php_default_track()?, None);

    database.initialize_global_php_default_track("8.3")?;
    assert_eq!(database.global_php_default_track()?.as_deref(), Some("8.3"));

    database.record_global_php_default_track("8.4")?;
    database.initialize_global_php_default_track("8.5")?;
    assert_eq!(database.global_php_default_track()?.as_deref(), Some("8.4"));

    Ok(())
}

fn migrate_legacy_project(
    paths: &PvPaths,
    project: &Utf8Path,
    project_id: &str,
) -> Result<Database> {
    let mut old_database = open_with_migrations(paths, &DEFAULT_MIGRATIONS[..1])?;
    state::testing::transaction(&mut old_database, |transaction| {
        transaction.execute(
            "INSERT INTO projects (id, path, primary_hostname, config_path, desired_php_track, created_at, updated_at)
             VALUES (?1, ?2, 'acme.test', ?3, '8.4', ?4, ?4)",
            params![project_id, project.as_str(), project.join("pv.yml").as_str(), "2026-05-23T00:00:00Z"],
        )?;
        transaction.execute(
            "INSERT INTO project_hostnames (hostname, project_id, is_primary, created_at)
             VALUES ('acme.test', ?1, 1, ?2), ('api.acme.test', ?1, 0, ?2)",
            params![project_id, "2026-05-23T00:00:00Z"],
        )?;
        transaction.execute_batch(
            "INSERT INTO managed_resource_tracks
                (resource_name, track, desired_state, installed_version, current_artifact_path, usage_count, updated_at)
             VALUES ('mysql', '8.0', 'installed', '8.0.36-pv1',
                     '/Users/example/.pv/resources/mysql/8.0/releases/8.0.36-pv1', 0, '2026-05-23T00:00:00Z');",
        )
    })?;
    drop(old_database);
    Ok(Database::open(paths)?)
}

fn declare_app_database(
    database: &mut Database,
    project_id: &str,
) -> state::Result<Vec<ResourceAllocationRecord>> {
    database.record_managed_resource_track_env_context(
        "mysql",
        "8.0",
        &env_context(&[
            ("host", "127.0.0.1"),
            ("password", "secret"),
            ("port", "3306"),
            ("username", "root"),
        ]),
    )?;
    database.replace_project_resource_allocations(
        project_id,
        "mysql",
        "8.0",
        &[("app-db", "acme_test_app_db")],
    )?;
    database.resource_allocations(project_id, "mysql")
}

fn mark_app_database_ready(
    database: &mut Database,
    allocation: &ResourceAllocationRecord,
) -> state::Result<ResourceAllocationRecord> {
    database.mark_resource_allocation_ready(
        allocation,
        &env_context(&[("database", "acme_test_app_db")]),
    )
}

#[test]
fn migrated_project_resource_state_round_trips_through_public_apis() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let project_id = "project_1";
    let mut database = migrate_legacy_project(&paths, &tempdir.path().join("acme"), project_id)?;
    let (_fresh_home, _, fresh) = test_database()?;
    assert_eq!(database.inspect()?, fresh.inspect()?);

    // A last-valid fragment may still serve a legacy alias. It must stay reserved.
    let collision = database.link_project(project_input(
        &tempdir.path().join("api"),
        "api.acme.test",
        None,
    ));
    assert!(matches!(
        collision,
        Err(StateError::ProjectHostnameCollision { hostname, project_id }) if hostname == "api.acme.test" && project_id == "project_1"
    ));
    let before = (
        database.inspect()?,
        database.projects()?,
        database.managed_resource_tracks()?,
    );

    database.replace_project_managed_resources(
        project_id,
        &[
            ResourceTrack::new("mysql", "8.0"),
            ResourceTrack::new("redis", "7.2"),
        ],
    )?;
    let desired_allocations = declare_app_database(&mut database, project_id)?;
    database.record_managed_resource_track_env_context(
        "redis",
        "7.2",
        &env_context(&[("host", "127.0.0.1"), ("port", "6379")]),
    )?;
    let ready_allocation = mark_app_database_ready(&mut database, &desired_allocations[0])?;
    let env_state = database.project_env_context(project_id)?;
    let observed_state = database.record_project_env_observed_snapshot(
        project_id,
        ProjectEnvObservedStatus::Warning,
        Some("rendered with warnings after migration"),
        &[ProjectEnvWarning {
            kind: "duplicate_key".to_string(),
            message: "APP_URL already exists outside the PV block".to_string(),
        }],
    )?;
    drop(database);
    let database = Database::open(&paths)?;
    assert_eq!(
        database.project_env_observed_state(project_id)?.as_ref(),
        Some(&observed_state)
    );
    assert_eq!(
        database.resource_allocations(project_id, "mysql")?,
        [ready_allocation]
    );
    let after = (
        database.project_by_hostname("api.acme.test")?,
        database.project_managed_resources(project_id)?,
        database.managed_resource_tracks()?,
        env_state,
        observed_state,
    );

    let mut settings = state_snapshot_settings();
    settings.add_filter(tempdir.path().as_str(), "<tempdir>");
    let _settings = settings.bind_to_scope();
    assert_debug_snapshot!((before, after));

    Ok(())
}

#[test]
fn project_managed_resources_recalculate_usage_counts() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let acme = link_test_project(&mut database, tempdir.path(), "acme")?;
    let other = link_test_project(&mut database, tempdir.path(), "other")?;
    let usage = |database: &Database| -> Result<Vec<String>> {
        let tracks = database.managed_resource_tracks()?.into_iter();
        Ok(tracks
            .map(|record| {
                let (name, track) = record.key();
                let (state, count) = (record.desired_state, record.usage_count);
                format!("{name} {track}: {state:?}, used by {count}")
            })
            .collect())
    };

    let declared = [
        ResourceTrack::new("mysql", "8.0"),
        ResourceTrack::new("redis", "7.2"),
    ];
    database.replace_project_managed_resources(&acme.id, &declared)?;
    database.replace_project_managed_resources(&other.id, &declared[..1])?;
    assert_eq!(database.project_managed_resources(&acme.id)?, declared);
    assert_eq!(
        usage(&database)?,
        [
            "mysql 8.0: Installed, used by 2",
            "redis 7.2: Installed, used by 1"
        ]
    );

    // Reordering declarations during a save doesn't change demand or usage counts.
    let changes = query_i64(&database, "SELECT total_changes()")?;
    let removed = database.replace_project_managed_resources(&acme.id, declared.iter().rev())?;
    assert!(removed.is_empty());
    assert_eq!(query_i64(&database, "SELECT total_changes()")?, changes);

    database.replace_project_managed_resources(&acme.id, &[ResourceTrack::new("mysql", "8.4")])?;
    database.unlink_project(&other.id)?;
    assert_eq!(
        database.project_managed_resources(&acme.id)?,
        [ResourceTrack::new("mysql", "8.4")]
    );
    assert_eq!(
        usage(&database)?,
        [
            "mysql 8.0: Installed, used by 0",
            "mysql 8.4: Installed, used by 1",
            "redis 7.2: Installed, used by 0"
        ]
    );
    assert!(
        database
            .projects_demanding_managed_resource_track("mysql", "8.0")?
            .is_empty()
    );

    // Match both the resource and its track, including a Project that switched onto it.
    let beta = link_test_project(&mut database, tempdir.path(), "beta")?;
    let other = link_test_project(&mut database, tempdir.path(), "other")?;

    database.replace_project_managed_resources(&beta.id, &[ResourceTrack::new("mysql", "8.4")])?;
    database.replace_project_managed_resources(
        &other.id,
        &[
            ResourceTrack::new("mysql", "8.0"),
            ResourceTrack::new("redis", "8.4"),
        ],
    )?;

    let projects = database.projects_demanding_managed_resource_track("mysql", "8.4")?;
    assert_eq!(projects, [acme, beta]);

    Ok(())
}

#[test]
fn php_runtime_demand_is_exact_and_excludes_resource_only_projects() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let acme = link_test_project(&mut database, tempdir.path(), "acme")?;
    let beta_path = tempdir.path().join("beta");
    let beta = database
        .link_project(resource_only_input(&beta_path, None))?
        .project;
    let other = link_test_project(&mut database, tempdir.path(), "other")?;

    database.replace_project_php_runtime(&acme.id, &php_runtime_input("8.4", &["redis"]))?;
    database.replace_project_php_runtime(&beta.id, &php_runtime_input("8.5", &["redis"]))?;
    database.replace_project_php_runtime(&other.id, &php_runtime_input("8.4", &[]))?;

    assert!(database.php_runtime_is_demanded("8.4+redis")?);
    assert!(database.php_runtime_is_demanded("8.4")?);
    assert!(!database.php_runtime_is_demanded("8.5+redis")?);
    assert!(!database.php_runtime_is_demanded("8.4+xdebug")?);

    Ok(())
}

#[test]
fn resource_allocations_preserve_generated_names_and_env_context() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let project = link_test_project(&mut database, tempdir.path(), "acme")?;

    database
        .replace_project_managed_resources(&project.id, &[ResourceTrack::new("mysql", "8.0")])?;
    let created = declare_app_database(&mut database, &project.id)?;
    let ready = mark_app_database_ready(&mut database, &created[0])?;
    let context = database.project_env_context(&project.id)?;

    database.replace_project_resource_allocations(&project.id, "mysql", "8.0", &[])?;
    let after_removal = database.resource_allocations(&project.id, "mysql")?;
    // Removing a declaration keeps its generated name reserved, even on this same Project.
    let collision = database.replace_project_resource_allocations(
        &project.id,
        "mysql",
        "8.0",
        &[("app_db", "acme_test_app_db")],
    );
    assert!(matches!(
        collision,
        Err(StateError::ResourceAllocationGeneratedNameCollision { resource, track, generated })
            if resource == "mysql" && track == "8.0" && generated == "acme_test_app_db"
    ));
    assert_eq!(
        database.resource_allocations(&project.id, "mysql")?,
        after_removal
    );

    database.replace_project_resource_allocations(
        &project.id,
        "mysql",
        "8.0",
        &[("app-db", "renamed_test_app_db")],
    )?;
    let readded = database.resource_allocations(&project.id, "mysql")?;

    let _settings = state_snapshot_settings().bind_to_scope();

    // A reactivated allocation contributes nothing until it is ready again.
    assert!(
        database.project_env_context(&project.id)?.resources["mysql"]
            .allocations
            .is_empty()
    );
    let restored = mark_app_database_ready(&mut database, &readded[0])?;
    assert_eq!(database.project_env_context(&project.id)?, context);
    assert_debug_snapshot!((created, ready, context, after_removal, readded));

    // A corrupt allocation blocks its own track, but must not block a different track.
    execute(
        &mut database,
        "UPDATE resource_allocations SET env_json = '{' WHERE id = ?1",
        [&restored.id],
    )?;
    assert!(matches!(
        database.project_env_context(&project.id),
        Err(StateError::InvalidEnvJson { .. })
    ));
    database
        .replace_project_managed_resources(&project.id, &[ResourceTrack::new("mysql", "8.4")])?;
    database.record_managed_resource_track_env_context(
        "mysql",
        "8.4",
        &env_context(&[("host", "127.0.0.1"), ("port", "3406")]),
    )?;
    let switched_track_context = database.project_env_context(&project.id)?;

    assert_debug_snapshot!(
        "project_env_context_uses_ready_allocations_from_required_track_only",
        switched_track_context
    );

    Ok(())
}

#[test]
fn resource_allocation_ready_requires_desired_track() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let project = link_test_project(&mut database, tempdir.path(), "acme")?;

    let allocation = [("app-db", "acme_test_app_db")];
    database.replace_project_resource_allocations(&project.id, "mysql", "8.0", &allocation)?;
    let desired = database.resource_allocations(&project.id, "mysql")?;
    let wrong = ResourceAllocationRecord {
        track: "8.4".to_owned(),
        ..desired[0].clone()
    };
    let wrong_track = mark_app_database_ready(&mut database, &wrong);
    let ready = mark_app_database_ready(&mut database, &desired[0])?;
    let already_ready = mark_app_database_ready(&mut database, &desired[0]);
    database.replace_project_resource_allocations(&project.id, "mysql", "8.4", &allocation)?;
    let switched = database.resource_allocations(&project.id, "mysql")?;
    assert_matches!(
        database.resource_allocation(&project.id, "mysql", "app-db", Some("8.0")),
        Err(StateError::ResourceAllocationNotFound { .. })
    );
    let stale_track = mark_app_database_ready(&mut database, &desired[0]);
    let stale_refresh =
        database.reconcile_allocation_env(&ready, &env_context(&[("port", "3307")]));
    database.replace_project_resource_allocations(&project.id, "mysql", "8.4", &[])?;
    let removed = database.resource_allocations(&project.id, "mysql")?;
    let inactive = mark_app_database_ready(&mut database, &switched[0]);

    for (error, expected_track) in [
        (wrong_track.unwrap_err(), "8.4"),
        (already_ready.unwrap_err(), "8.0"),
        (stale_track.unwrap_err(), "8.0"),
        (stale_refresh.unwrap_err(), "8.0"),
        (inactive.unwrap_err(), "8.4"),
    ] {
        assert_matches!(error, StateError::ResourceAllocationNotDesired { track, .. } if track == expected_track);
    }

    assert_eq!((ready.track.as_str(), ready.status), ("8.0", Ready));
    assert_eq!(
        switched,
        [ResourceAllocationRecord {
            track: "8.4".to_owned(),
            status: Desired,
            updated_at: switched[0].updated_at.clone(),
            ..ready
        }]
    );
    assert_eq!(
        removed,
        [ResourceAllocationRecord {
            status: Inactive,
            updated_at: removed[0].updated_at.clone(),
            ..switched[0].clone()
        }]
    );

    Ok(())
}

#[test]
fn resource_allocation_track_switches_retire_previous_track_objects() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let project = link_test_project(&mut database, tempdir.path(), "acme")?;
    let other = link_test_project(&mut database, tempdir.path(), "other")?;
    let app_db = [("app-db", "acme_test_app_db")];

    database.replace_project_resource_allocations(&project.id, "mysql", "8.0", &app_db)?;
    database.replace_project_resource_allocations(&project.id, "mysql", "8.4", &app_db)?;
    let claim = |database: &mut Database, track: &str| {
        database.replace_project_resource_allocations(&other.id, "mysql", track, &app_db)
    };
    let assert_reserved = |database: &mut Database, expected: &str| {
        assert!(matches!(
            claim(database, expected),
            Err(StateError::ResourceAllocationGeneratedNameCollision { resource, track, generated })
                if resource == "mysql" && track == expected && generated == "acme_test_app_db"
        ));
    };
    assert_reserved(&mut database, "8.0");
    claim(&mut database, "5.7")?;
    assert_reserved(&mut database, "8.0");
    database.replace_project_resource_allocations(&project.id, "mysql", "8.0", &app_db)?;
    assert_reserved(&mut database, "8.4");
    let [unchanged]: [_; 1] = database
        .resource_allocations(&other.id, "mysql")?
        .try_into()
        .unwrap();
    assert_eq!(unchanged.track, "5.7");

    // Unlinking keeps the names until PV deletes the objects.
    database.unlink_project(&project.id)?;
    assert_reserved(&mut database, "8.4");
    for cleanup in database.pending_cleanups()? {
        database.complete_cleanup(&cleanup)?;
    }
    for track in ["8.4", "8.0"] {
        claim(&mut database, track)?;
    }

    Ok(())
}

#[test]
fn allocation_readiness_invalidation_is_scoped_and_rolls_back_failed_writes() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let project = link_test_project(&mut database, tempdir.path(), "acme")?;
    let other = link_test_project(&mut database, tempdir.path(), "other")?;
    let allocations = [
        ("first", "acme_first"),
        ("second", "acme_second"),
        ("pending", "acme_pending"),
        ("retired", "acme_retired"),
    ];
    let control = [("app", "other_app")];
    for (id, resource, track, group) in [
        (&project.id, "mysql", "8.0", allocations.as_slice()),
        (&other.id, "mysql", "8.0", &control),
        (&project.id, "postgres", "16", &control),
    ] {
        database.replace_project_resource_allocations(id, resource, track, group)?;
        for allocation in database.resource_allocations(id, resource)? {
            database.mark_resource_allocation_ready(
                &allocation,
                &env_context(&[("database", &allocation.generated_name)]),
            )?;
        }
    }
    // Retire both, then request only the pending one again, retaining its old environment.
    for desired in [&allocations[..2], &allocations[..3]] {
        database.replace_project_resource_allocations(&project.id, "mysql", "8.0", desired)?;
    }
    let capture = |database: &Database| -> Result<_> {
        Ok((
            database.resource_allocations(&project.id, "mysql")?,
            database.resource_allocations(&other.id, "mysql")?,
            database.resource_allocations(&project.id, "postgres")?,
        ))
    };
    let before = capture(&database)?;
    let states = before
        .0
        .iter()
        .map(|entry| (entry.allocation_name.as_str(), entry.status))
        .collect::<Vec<_>>();
    assert_eq!(
        states,
        [
            ("first", Ready),
            ("pending", Desired),
            ("retired", Inactive),
            ("second", Ready)
        ]
    );
    assert!(before.0.iter().all(|allocation| !allocation.env.is_empty()));

    database.invalidate_project_resource_allocation_readiness(&project.id, "mysql", "8.4")?;
    assert_eq!(capture(&database)?, before);
    execute_batch(&mut database, "CREATE TRIGGER reject_readiness_invalidation AFTER UPDATE OF status ON resource_allocations
             WHEN OLD.status = 'ready' AND NEW.status = 'desired'
             BEGIN SELECT RAISE(FAIL, 'fixture rejected allocation readiness invalidation'); END;",)?;
    let error =
        database.invalidate_project_resource_allocation_readiness(&project.id, "mysql", "8.0");
    assert!(
        matches!(error, Err(StateError::Sqlite(error)) if error.to_string() == "fixture rejected allocation readiness invalidation")
    );
    assert_eq!(
        capture(&database)?,
        before,
        "AFTER UPDATE failure must roll back the changed row"
    );
    execute_batch(&mut database, "DROP TRIGGER reject_readiness_invalidation")?;
    database.invalidate_project_resource_allocation_readiness(&project.id, "mysql", "8.0")?;
    let after = capture(&database)?;
    let mut expected = before;
    for (expected, actual) in expected.0.iter_mut().zip(&after.0) {
        if expected.status == Ready {
            expected.status = Desired;
            expected.updated_at.clone_from(&actual.updated_at);
        }
    }
    assert_eq!(after, expected);
    database.invalidate_project_resource_allocation_readiness(&project.id, "mysql", "8.0")?;
    assert_eq!(
        capture(&database)?,
        after,
        "already invalidated groups are no-ops"
    );
    Ok(())
}

#[test]
fn resource_allocations_reject_invalid_allocation_names_at_state_boundary() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let project = link_test_project(&mut database, tempdir.path(), "acme")?;

    for name in ["App", "app.db", "1app", ""] {
        let allocation = [(name, "acme_test_db")];
        let result =
            database.replace_project_resource_allocations(&project.id, "mysql", "8.0", &allocation);
        assert!(
            matches!(result, Err(StateError::InvalidResourceAllocationIdentity {kind: "allocation", value}) if value == name)
        );
    }

    assert_eq!(
        query_i64(&database, "SELECT COUNT(*) FROM resource_allocations")?,
        0
    );

    Ok(())
}

#[test]
fn resource_state_apis_reject_latest_tracks() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let project = link_test_project(&mut database, tempdir.path(), "acme")?;

    let latest = ResourceTrack::new("mysql", "latest");
    for error in [
        database
            .request_managed_resource_install("mysql", "latest")
            .unwrap_err(),
        database
            .replace_project_managed_resources(&project.id, &[latest])
            .unwrap_err(),
        database
            .replace_project_resource_allocations(&project.id, "mysql", "latest", &[])
            .unwrap_err(),
        database
            .record_managed_resource_track_env_context("mysql", "latest", &BTreeMap::new())
            .unwrap_err(),
    ] {
        assert!(matches!(error, StateError::ReservedConcreteTrack { track } if track == "latest"));
    }

    Ok(())
}

#[test]
fn write_new_file_publishes_whole_files_and_never_replaces_one() -> Result<()> {
    let tempdir = tempdir()?;
    let path = tempdir.path().join("pv-id");

    state::fs::write_new_file(&path, "first\n")?;
    let again = state::fs::write_new_file(&path, "second\n");

    assert!(matches!(
        again,
        Err(StateError::Filesystem { source, .. }) if source.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert_eq!(state::fs::read_to_string(&path)?, "first\n");
    assert_eq!(file_mode(&path)?, "600");
    // The temporary file is gone in both cases.
    assert_eq!(state::fs::read_dir_paths(tempdir.path())?, [path]);

    Ok(())
}

#[test]
fn discovered_projects_take_source_names_and_follow_moves() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    // Another Project already has `acme-feat`'s hostname, so the slug moves on to a free pair.
    let other = tempdir.path().join("other");
    database.link_project(project_input(&other, "acme-feat.test", None))?;

    let worktree = |id, name, mode| {
        worktree_input(
            &source,
            id,
            &tempdir.path().join("worktrees").join(name),
            mode,
        )
    };
    let feat = database.link_discovered_project(worktree("w1", "Feat", Served))?;
    let otter = database.link_discovered_project(worktree("w2", "happy otter", ResourceOnly))?;
    let moved_path = tempdir.path().join("moved/feat");
    database.move_discovered_project(&feat.id, &moved_path, &moved_path.join("pv.yml"))?;
    let moved = database.require_project(&feat.id)?;
    let invalid_id = database.link_discovered_project(worktree("not-an-id", "bad", Served));

    let names = [&feat, &otter].map(|project| {
        (
            project.slug.as_str(),
            project.primary_hostname.as_deref(),
            project.mode,
        )
    });
    assert_debug_snapshot!(names, @r#"
    [
        (
            "acme-feat-1",
            Some(
                "acme-feat-1.test",
            ),
            Served,
        ),
        (
            "acme-happy-otter",
            None,
            ResourceOnly,
        ),
    ]
    "#);
    assert_eq!(
        moved,
        ProjectRecord {
            config_path: moved_path.join("pv.yml"),
            path: moved_path.clone(),
            original_path: moved_path,
            updated_at: moved.updated_at.clone(),
            ..feat
        }
    );
    for (project, id) in [(&moved, "w1"), (&otter, "w2")] {
        let worktree = project.worktree.as_ref().unwrap();
        assert_eq!(worktree.source_project_id, source.id);
        assert_eq!(worktree.worktree_id, id);
    }
    assert_eq!(database.discovered_projects(&source.id)?, [moved, otter]);
    assert!(matches!(
        invalid_id,
        Err(StateError::InvalidWorktreeId { worktree_id }) if worktree_id == "not-an-id"
    ));

    Ok(())
}

#[test]
fn discovered_projects_of_a_source_linked_before_slugs_take_its_directory_name() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let id = "o0lfh43raq";
    let mut database = migrate_legacy_project(&paths, &tempdir.path().join("Collective"), id)?;
    let source = database.require_project(id)?;
    // Migration 009 used the existing Project ID as the slug.
    assert_eq!(source.slug, id);
    let feat = database.link_discovered_project(worktree_input(
        &source,
        "w1",
        &tempdir.path().join("worktrees/feat"),
        Served,
    ))?;
    assert_eq!(feat.slug, "collective-feat");
    assert_eq!(
        feat.primary_hostname.as_deref(),
        Some("collective-feat.test")
    );
    Ok(())
}

#[test]
fn removing_a_discovered_worktree_lists_its_objects_and_keeps_their_names() -> Result<()> {
    let (tempdir, paths, mut database) = test_database()?;
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    let feature = |id| worktree_input(&source, id, &tempdir.path().join("worktrees/feat"), Served);
    let feat = database.link_discovered_project(feature("w1"))?;
    let app_db = [("app", "acme_feat_app")];
    let cache = [("cache", "acme-feat.cache.")];
    // An old-track database, a current one, and an allocation removed from config.
    database.replace_project_resource_allocations(&feat.id, "mysql", "8.0", &app_db)?;
    database.replace_project_resource_allocations(&feat.id, "mysql", "8.4", &app_db)?;
    database.replace_project_resource_allocations(&feat.id, "redis", "8.8", &cache)?;
    database.replace_project_resource_allocations(&feat.id, "redis", "8.8", &[])?;

    database.remove_discovered_project(&feat.id)?;
    let listed = database.pending_cleanups()?;
    let mut settings = Settings::clone_current();
    settings.add_filter(r"queued_at: .*", "queued_at: <timestamp>,");
    let _settings = settings.bind_to_scope();
    assert_debug_snapshot!(listed);
    let recreated = database.link_discovered_project(feature("w3"))?;
    assert_eq!(recreated.slug, "acme-feat-1");
    let other = link_test_project(&mut database, tempdir.path(), "other")?;
    assert!(matches!(
        database.replace_project_resource_allocations(&other.id, "mysql", "8.4", &app_db),
        Err(StateError::ResourceAllocationGeneratedNameCollision { track, .. }) if track == "8.4"
    ));

    let failed_at = Some(OffsetDateTime::UNIX_EPOCH);
    database.record_cleanup_failure(&listed[0], "mysql 8.0 is locked", failed_at)?;
    let connection = Connection::open(paths.db())?;
    connection.execute_batch("CREATE TEMP TABLE saved AS SELECT * FROM pending_cleanups;")?;
    database.complete_cleanup(&listed[1])?;
    let after_progress = database.pending_cleanups()?;
    assert_debug_snapshot!(
        "removing_a_discovered_worktree_after_progress",
        after_progress
    );

    // An older PV ignores the cleanup list. Restore the saved list after that version
    // gives another Project one current name and one it later retires.
    connection.execute_batch("DELETE FROM pending_cleanups;")?;
    database.replace_project_resource_allocations(&other.id, "redis", "8.8", &cache)?;
    database.replace_project_resource_allocations(&other.id, "mysql", "8.4", &app_db)?;
    database.replace_project_resource_allocations(&other.id, "mysql", "9.0", &app_db)?;
    connection.execute_batch("INSERT INTO pending_cleanups SELECT * FROM saved;")?;
    database.forget_reclaimed_cleanups()?;
    assert_eq!(database.pending_cleanups()?, after_progress[1..]);

    Ok(())
}

#[test]
fn a_cleanup_sees_the_other_names_recorded_on_its_track() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    let other = link_test_project(&mut database, tempdir.path(), "other")?;
    let feat = database.link_discovered_project(worktree_input(
        &source,
        "w1",
        &tempdir.path().join("worktrees/feat"),
        Served,
    ))?;
    let mut record = |project: &ProjectRecord, resource, track, name| {
        database.replace_project_resource_allocations(&project.id, resource, track, name)
    };
    // `acme_app` stays on 8.4 as a retired allocation, and `other_app` is current there.
    record(&source, "mysql", "8.4", &[("app", "acme_app")])?;
    record(&source, "mysql", "9.0", &[("app", "acme_app")])?;
    record(&other, "mysql", "8.4", &[("app", "other_app")])?;
    record(&other, "postgres", "8.4", &[("app", "other_postgres")])?;
    let queued = [("app", "acme_feat_app"), ("jobs", "acme_feat_jobs")];
    record(&feat, "mysql", "8.4", &queued)?;
    database.remove_discovered_project(&feat.id)?;

    let [app, jobs] = database.pending_cleanups()?.try_into().unwrap();
    assert_eq!(
        database.other_recorded_names(&app)?,
        ["acme_app", "acme_feat_jobs", "other_app"]
    );
    database.complete_cleanup(&app)?;
    assert_eq!(
        database.other_recorded_names(&jobs)?,
        ["acme_app", "other_app"]
    );

    Ok(())
}

#[test]
fn cleanups_come_due_by_reason_and_period() -> Result<()> {
    let (tempdir, paths, mut database) = test_database()?;
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    let path = tempdir.path().join("worktrees/feat");
    let feat = database.link_discovered_project(worktree_input(&source, "w1", &path, Served))?;
    let caches = [("cache", "acme-feat.cache."), ("queue", "acme-feat.queue.")];
    database.replace_project_resource_allocations(&feat.id, "redis", "8.8", &caches)?;
    database.remove_discovered_project(&feat.id)?;
    Connection::open(paths.db())?.execute(
        "UPDATE pending_cleanups SET reason = 'unlinked' WHERE allocation_name = 'queue'",
        [],
    )?;

    // Whether the removed worktree's and the unlinked Project's objects are due.
    let due = |database: &Database, waited: Duration| -> Result<[bool; 2]> {
        let delay = database.cleanup_delay()?;
        let [removed, unlinked] = database
            .pending_cleanups()?
            .try_into()
            .expect("two cleanups");
        assert_eq!(removed.reason, CleanupReason::WorktreeRemoved);
        assert_eq!(unlinked.reason, CleanupReason::Unlinked);
        Ok([removed, unlinked].map(|cleanup| cleanup.is_due(delay, cleanup.queued_at + waited)))
    };
    let second = Duration::SECOND;
    for (delay, waited, expected) in [
        (None, Duration::minutes(5) - second, [false, false]),
        (None, Duration::minutes(5), [true, false]),
        (None, Duration::minutes(30) - second, [true, false]),
        (None, Duration::minutes(30), [true, true]),
        (Some("1h"), Duration::minutes(30), [false, true]),
        (Some("0"), Duration::ZERO, [true, false]),
        (Some("never"), Duration::days(3650), [false, false]),
    ] {
        if let Some(delay) = delay {
            database.record_cleanup_delay(delay.parse().map_err(anyhow::Error::msg)?)?;
        }
        assert_eq!(
            due(&database, waited)?,
            expected,
            "{delay:?} after {waited}"
        );
    }

    // `pv cleanup:run` applies even while automatic deletion is off, but only to what it listed: one
    // entry was queued again while the user was asked.
    let listed = database.pending_cleanups()?;
    let failed_at = listed[0].queued_at;
    database.record_cleanup_failure(&listed[0], "redis stopped", Some(failed_at))?;
    // What failed is tried last, and not right away. A clock that went back doesn't extend that.
    let failed = database.pending_cleanups()?[1].clone();
    assert_eq!(failed.generated_name, listed[0].generated_name);
    for (waited, paused) in [
        (-second, false),
        (Duration::ZERO, true),
        (Duration::minutes(5) - second, true),
        (Duration::minutes(5), false),
    ] {
        assert_eq!(
            failed.failed_recently(failed_at + waited),
            paused,
            "{waited}"
        );
    }
    let mut requeued = listed.clone();
    requeued[1].queued_at += second;
    assert_eq!(database.request_cleanups(&requeued)?, 1);
    assert_eq!(due(&database, Duration::ZERO)?, [true, false]);
    let requested = &database.pending_cleanups()?[0];
    assert_eq!(requested.last_error, None);
    assert!(!requested.failed_recently(failed_at));
    assert_eq!(database.request_cleanups(&listed)?, 2);
    assert_eq!(due(&database, Duration::ZERO)?, [true, true]);
    Ok(())
}

#[test]
fn a_failed_deletion_cannot_cancel_a_newer_manual_retry() -> Result<()> {
    let (tempdir, paths, mut daemon) = test_database()?;
    let project = link_test_project(&mut daemon, tempdir.path(), "acme")?;
    daemon.replace_project_resource_allocations(
        &project.id,
        "redis",
        "8.8",
        &[("cache", "acme.cache.")],
    )?;
    daemon.unlink_project(&project.id)?;
    daemon.record_cleanup_delay(CleanupDelay::Never)?;
    let mut cli = Database::open(&paths)?;
    let listed = cli.pending_cleanups()?;
    let now = listed[0].queued_at;
    cli.request_cleanups(&listed)?;
    let attempt = daemon
        .begin_cleanup(&listed[0], now)?
        .expect("requested cleanup");

    // The user requests cleanup again while the first deletion is blocked.
    cli.request_cleanups(&listed)?;
    daemon.record_cleanup_failure(&attempt, "blocked", Some(now))?;
    let retry = daemon.pending_cleanups()?.remove(0);
    assert_eq!(retry.last_error, None);
    assert!(!retry.failed_recently(now));
    assert!(retry.is_due(CleanupDelay::Never, now));

    // Claiming from an older list still covers the request that arrived before this claim.
    let claimed = daemon.begin_cleanup(&attempt, now)?.expect("manual retry");
    daemon.record_cleanup_failure(&claimed, "still blocked", Some(now))?;
    assert!(daemon.pending_cleanups()?[0].failed_recently(now));
    Ok(())
}

#[test]
fn a_cleanup_is_claimed_only_while_it_is_still_due() -> Result<()> {
    let (tempdir, paths, mut database) = test_database()?;
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    let path = tempdir.path().join("worktrees/feat");
    let feat = database.link_discovered_project(worktree_input(&source, "w1", &path, Served))?;
    let cache = [("cache", "acme-feat.cache.")];
    database.replace_project_resource_allocations(&feat.id, "redis", "8.8", &cache)?;
    database.remove_discovered_project(&feat.id)?;
    let [read] = database
        .pending_cleanups()?
        .try_into()
        .expect("one cleanup");
    let due = read.queued_at + Duration::minutes(5);
    assert!(database.begin_cleanup(&read, due)?.is_some());
    // A failed deletion is claimed again by the next attempt.
    assert!(database.begin_cleanup(&read, due)?.is_some());

    // What was read is still due by the period it was read with.
    database.record_cleanup_delay(CleanupDelay::Never)?;
    assert!(database.begin_cleanup(&read, due)?.is_none());
    database.record_cleanup_delay(CleanupDelay::default())?;
    // A new entry with the same name may itself be due by the time the old list is used.
    Connection::open(paths.db())?.execute(
        "UPDATE pending_cleanups SET created_at = '2099-01-01T00:00:00Z'",
        [],
    )?;
    let requeued = database.pending_cleanups()?.remove(0);
    let due = requeued.queued_at + Duration::minutes(5);
    assert!(database.begin_cleanup(&read, due)?.is_none());
    database.complete_cleanup(&requeued)?;
    assert!(database.begin_cleanup(&requeued, due)?.is_none());
    Ok(())
}

#[test]
fn cleanup_delays_parse_and_print_in_their_largest_unit() {
    for (typed, printed) in [
        ("30m", Some("30m")),
        ("90m", Some("90m")),
        ("120m", Some("2h")),
        ("12h", Some("12h")),
        ("24h", Some("1d")),
        ("7d", Some("7d")),
        ("0", Some("0")),
        ("0h", Some("0")),
        ("never", Some("never")),
        ("12", None),
        ("h", None),
        ("-1h", None),
        ("1.5h", None),
        ("1w", None),
        ("4294967295d", None),
        ("", None),
    ] {
        let parsed = typed
            .parse::<CleanupDelay>()
            .map(|delay| delay.to_string())
            .ok();
        assert_eq!(parsed.as_deref(), printed, "{typed:?}");
    }
}

#[test]
fn unlinking_discovered_projects_opts_out_and_unlinking_a_source_unlinks_them() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    let input = |worktree_id: &str| {
        worktree_input(
            &source,
            worktree_id,
            &tempdir.path().join("worktrees").join(worktree_id),
            Served,
        )
    };
    // The user unlinks one worktree, and Git removes another.
    let unlinked = database.link_discovered_project(input("w1"))?;
    let removed = database.link_discovered_project(input("w2"))?;
    let cache = [("cache", "acme-w1.cache.")];
    database.replace_project_resource_allocations(&unlinked.id, "redis", "8.8", &cache)?;
    database.unlink_project(&unlinked.id)?;
    database.remove_discovered_project(&removed.id)?;
    assert_eq!(waiting_names(&database)?, ["acme-w1.cache."]);
    let after_unlinks = database.worktree_opt_outs()?;
    database.forget_worktree_opt_out(&source.id, "w1")?;
    let after_forget = database.worktree_opt_outs()?;

    // Unlinking the source unlinks its remaining worktree and drops the opt-outs.
    let kept = database.link_discovered_project(input("w3"))?;
    let gone = database.link_discovered_project(input("w4"))?;
    let kept_cache = [("cache", "acme-w3.cache.")];
    database.replace_project_resource_allocations(&kept.id, "redis", "8.8", &kept_cache)?;
    database.unlink_project(&gone.id)?;
    database.record_project_env_observed_snapshot(
        &kept.id,
        ProjectEnvObservedStatus::Rendered,
        None,
        &[],
    )?;
    database.unlink_project(&source.id)?;

    assert_eq!(
        after_unlinks,
        [(source.id.clone(), ["w1".to_owned()].into())].into()
    );
    assert!(after_forget.is_empty());
    assert_eq!(
        waiting_names(&database)?,
        ["acme-w1.cache.", "acme-w3.cache."]
    );
    assert!(database.project_by_id(&kept.id)?.is_none());
    assert!(database.project_env_observed_state(&kept.id)?.is_none());
    assert!(database.discovered_projects(&source.id)?.is_empty());
    assert!(database.worktree_opt_outs()?.is_empty());

    Ok(())
}

#[test]
fn linking_an_unlinked_project_again_takes_back_its_slug_and_data() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    // The first Project keeps `acme`, so only a kept slug explains `acme-1` after the relink.
    let first = link_test_project(&mut database, &tempdir.path().join("first"), "acme")?;
    let path = tempdir.path().join("second/acme");
    let input = project_input(&path, "second.test", None);
    let project = database.link_project(input.clone())?.project;
    let app = [("app", "acme_1_app")];
    // An old-track database, a current one, and an allocation removed from config.
    database.replace_project_resource_allocations(&project.id, "mysql", "8.0", &app)?;
    database.replace_project_resource_allocations(&project.id, "mysql", "8.4", &app)?;
    let cache = [("cache", "acme-1.cache.")];
    database.replace_project_resource_allocations(&project.id, "redis", "8.8", &cache)?;
    database.replace_project_resource_allocations(&project.id, "redis", "8.8", &[])?;
    let mysql = ResourceTrack::new("mysql", "8.4");
    database.replace_project_managed_resources(&project.id, [&mysql])?;

    let unlinked = database.unlink_project(&project.id)?;
    // Waiting data never keeps a track in use, so the user can still uninstall it.
    assert_eq!(
        database.managed_resource_track("mysql", "8.4")?.usage_count,
        0
    );
    assert_eq!(
        unlinked,
        [UnlinkedProject {
            project: project.clone(),
            objects: 3
        }]
    );
    assert!(
        database
            .pending_cleanups()?
            .iter()
            .all(|cleanup| cleanup.reason == CleanupReason::Unlinked)
    );
    database.unlink_project(&first.id)?;

    let relinked = database.link_project(input.clone())?;
    assert_eq!(relinked.status, Created);
    assert_eq!(relinked.project.slug, "acme-1");
    assert_eq!(
        relinked.restored,
        Some(RestoredData {
            path: path.clone(),
            objects: 3
        })
    );
    assert!(database.pending_cleanups()?.is_empty());
    let id = relinked.project.id;
    let owned = |database: &Database, resource: &str| -> Result<Vec<_>> {
        Ok(database
            .resource_allocations(&id, resource)?
            .into_iter()
            .map(|allocation| {
                (
                    allocation.track,
                    allocation.allocation_name,
                    allocation.generated_name,
                    allocation.status,
                )
            })
            .collect())
    };
    let allocation = |track: &str, name: &str, generated: &str, status| {
        vec![(track.into(), name.into(), generated.into(), status)]
    };
    assert_eq!(
        owned(&database, "mysql")?,
        allocation("8.4", "app", "acme_1_app", Inactive)
    );
    assert_eq!(
        owned(&database, "redis")?,
        allocation("8.8", "cache", "acme-1.cache.", Inactive)
    );

    // Going back to the previous track also finds the object left there.
    database.replace_project_resource_allocations(&id, "mysql", "8.0", &app)?;
    assert_eq!(
        owned(&database, "mysql")?,
        allocation("8.0", "app", "acme_1_app", Desired)
    );
    assert_eq!(database.link_project(input.clone())?.restored, None);
    assert_eq!(database.unlink_project(&id)?[0].objects, 3);

    // The object left on a previous track comes back even when the current one is deleted already.
    let waiting = database.pending_cleanups()?;
    let current = waiting.iter().find(|cleanup| cleanup.track == "8.0");
    database.complete_cleanup(current.expect("the database on 8.0 waits"))?;
    let relinked = database.link_project(input)?.project;
    database.replace_project_resource_allocations(&relinked.id, "mysql", "8.4", &app)?;
    assert_eq!(database.unlink_project(&relinked.id)?[0].objects, 2);
    Ok(())
}

#[test]
fn an_object_whose_deletion_began_never_comes_back() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let path = tempdir.path().join("acme");
    let input = project_input(&path, "acme.test", None);
    let project = database.link_project(input.clone())?.project;
    let caches = [("cache", "acme.cache."), ("queue", "acme.queue.")];
    database.replace_project_resource_allocations(&project.id, "redis", "8.8", &caches)?;
    database.unlink_project(&project.id)?;
    let begun = database.pending_cleanups()?[0].clone();
    let due = begun.queued_at + UNLINKED_CLEANUP_DELAY;
    assert!(database.begin_cleanup(&begun, due)?.is_some());
    // An object that only waits for its deletion still comes back.
    database.request_cleanups(&database.pending_cleanups()?)?;

    let relinked = database.link_project(input)?;
    // The begun deletion still holds the old slug, so nothing new can take its generated name.
    assert_eq!(relinked.project.slug, "acme-1");
    assert_eq!(relinked.restored.map(|restored| restored.objects), Some(1));
    assert_eq!(waiting_names(&database)?, ["acme.cache."]);
    Ok(())
}

#[test]
fn a_linked_project_follows_its_folder_only_when_the_match_is_certain() -> Result<()> {
    type Doubt = fn(&Utf8Path, &mut Database) -> Result<()>;
    // Links another folder with the name while the first one is there, then deletes both.
    fn link_other(root: &Utf8Path, database: &mut Database) -> Result<ProjectRecord> {
        let folders = ["old/acme", "other/acme"].map(|folder| root.join(folder));
        for folder in &folders {
            state::fs::ensure_user_dir(folder)?;
        }
        let linked = database.link_project(resource_only_input(&folders[1], None))?;
        for folder in &folders {
            state::fs::delete_dir_all(folder)?;
        }
        Ok(linked.project)
    }
    let doubts: [(&str, Option<Doubt>); 6] = [
        ("moved", None),
        (
            "the old folder still exists",
            Some(|root, _| Ok(state::fs::ensure_user_dir(&root.join("old/acme"))?)),
        ),
        (
            "another branch may have the folder",
            Some(|root, _| Ok(state::fs::ensure_user_dir(&root.join("old/.git"))?)),
        ),
        (
            "the drive isn't mounted",
            Some(|root, database| {
                state::fs::ensure_user_dir(&root.join("old"))?;
                let update = format!("UPDATE projects SET mount_point = '{root}/old'");
                Ok(execute_batch(database, &update)?)
            }),
        ),
        (
            "another linked Project with the name is gone too",
            Some(|root, database| {
                link_other(root, database)?;
                Ok(())
            }),
        ),
        (
            "an unlinked Project with the name waits",
            Some(|root, database| {
                let project = link_other(root, database)?;
                let cache = [("cache", "other.")];
                database.replace_project_resource_allocations(
                    &project.id,
                    "redis",
                    "8.8",
                    &cache,
                )?;
                database.unlink_project(&project.id)?;
                Ok(())
            }),
        ),
    ];
    let commands = ["composer install".to_owned()];
    for (name, doubt) in doubts {
        let (tempdir, _, mut database) = test_database()?;
        let old = tempdir.path().join("old/acme");
        let new = tempdir.path().join("new/acme");
        for folder in [&old, &new] {
            state::fs::ensure_user_dir(folder)?;
        }
        let project = database
            .link_project(resource_only_input(&old, None))?
            .project;
        database.approve_hook_commands(&old, &commands)?;
        state::fs::delete_dir_all(&tempdir.path().join("old"))?;
        if let Some(doubt) = doubt {
            doubt(tempdir.path(), &mut database)?;
        }

        let store = tempdir.path().join("new/store");
        assert_eq!(database.moved_project(&store)?, None, "{name}");
        let moved_from = database
            .link_project(resource_only_input(&new, None))?
            .moved_from;

        assert_eq!(moved_from, doubt.is_none().then(|| old.clone()), "{name}");
        let path = database.require_project(&project.id)?.path;
        assert_eq!(
            path,
            if doubt.is_none() { new } else { old.clone() },
            "{name}"
        );
        // The approvals of the old folder end with the move.
        execute_batch(
            &mut database,
            "UPDATE hook_approvals SET unlinked_at = '2000-01-01T00:00:00Z'
            WHERE unlinked_at IS NOT NULL",
        )?;
        let expired = !database
            .unapproved_hook_commands(&old, &commands)?
            .is_empty();
        assert_eq!(expired, doubt.is_none(), "{name}");
    }
    Ok(())
}

#[test]
fn a_moved_project_takes_back_its_data_only_when_the_match_is_certain() -> Result<()> {
    struct Case {
        name: &'static str,
        unlinked: &'static [&'static str],
        still_on_disk: &'static [&'static str],
        linked: &'static str,
        restored_from: Option<&'static str>,
    }
    for case in [
        Case {
            name: "moved",
            unlinked: &["old/acme"],
            still_on_disk: &[],
            linked: "new/acme",
            restored_from: Some("old/acme"),
        },
        Case {
            name: "the old folder still exists",
            unlinked: &["old/acme"],
            still_on_disk: &["old/acme"],
            linked: "new/acme",
            restored_from: None,
        },
        Case {
            name: "two Projects with the name wait",
            unlinked: &["old/acme", "other/acme"],
            still_on_disk: &["other/acme"],
            linked: "new/acme",
            restored_from: None,
        },
        Case {
            name: "another folder name",
            unlinked: &["old/acme"],
            still_on_disk: &[],
            linked: "new/store",
            restored_from: None,
        },
        Case {
            name: "the linked path has its own data",
            unlinked: &["old/acme", "new/acme"],
            still_on_disk: &[],
            linked: "new/acme",
            restored_from: Some("new/acme"),
        },
    ] {
        let (tempdir, _, mut database) = test_database()?;
        for (index, folder) in case.unlinked.iter().enumerate() {
            let input = resource_only_input(&tempdir.path().join(folder), None);
            let project = database.link_project(input)?.project;
            let generated = format!("{}.cache{index}.", project.slug);
            let cache = [("cache", generated.as_str())];
            database.replace_project_resource_allocations(&project.id, "redis", "8.8", &cache)?;
            database.unlink_project(&project.id)?;
        }
        for folder in case.still_on_disk {
            state::fs::ensure_user_dir(&tempdir.path().join(folder))?;
        }
        // A removed worktree's folder name never makes the match uncertain.
        let repo = link_test_project(&mut database, tempdir.path(), "repo")?;
        let path = tempdir.path().join("worktrees/acme");
        let worktree =
            database.link_discovered_project(worktree_input(&repo, "w1", &path, Served))?;
        let cache = [("cache", "repo-acme.cache.")];
        database.replace_project_resource_allocations(&worktree.id, "redis", "8.8", &cache)?;
        database.remove_discovered_project(&worktree.id)?;

        let linked =
            database.link_project(resource_only_input(&tempdir.path().join(case.linked), None))?;
        assert_eq!(
            linked.restored.map(|restored| restored.path),
            case.restored_from.map(|folder| tempdir.path().join(folder)),
            "{}",
            case.name
        );
    }
    Ok(())
}

#[test]
fn worktree_projects_take_back_their_data_after_their_source_is_linked_again() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let worktrees = tempdir.path().join("worktrees");
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    for (id, folder) in [("w1", "feat"), ("w2", "fix"), ("w3", "gone")] {
        let input = worktree_input(&source, id, &worktrees.join(folder), Served);
        let project = database.link_discovered_project(input)?;
        let generated = format!("{}.cache.", project.slug);
        let cache = [("cache", generated.as_str())];
        database.replace_project_resource_allocations(&project.id, "redis", "8.8", &cache)?;
        if id == "w3" {
            database.remove_discovered_project(&project.id)?;
        }
    }
    let unlinked = database.unlink_project(&source.id)?;
    assert_eq!(
        unlinked
            .iter()
            .map(|unlinked| (unlinked.project.slug.as_str(), unlinked.objects))
            .collect::<Vec<_>>(),
        [("acme", 0), ("acme-feat", 1), ("acme-fix", 1)]
    );

    execute_batch(
        &mut database,
        "UPDATE pending_cleanups SET created_at = '2000-01-01T00:00:00Z'",
    )?;
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    // A worktree has as long as ever to come back, but not one that Git removed.
    let restarted = database.pending_cleanups()?.into_iter();
    assert_eq!(
        restarted
            .map(|cleanup| (cleanup.generated_name, cleanup.queued_at.year() > 2000))
            .collect::<Vec<_>>(),
        [
            ("acme-feat.cache.".to_owned(), true),
            ("acme-fix.cache.".to_owned(), true),
            ("acme-gone.cache.".to_owned(), false),
        ]
    );
    let other = link_test_project(&mut database, tempdir.path(), "other")?;
    // The user linked the worktree's folder by hand in the meantime.
    let by_hand = link_test_project(&mut database, &worktrees, "moved")?;
    let cache = [("cache", "moved.cache.")];
    database.replace_project_resource_allocations(&by_hand.id, "redis", "8.8", &cache)?;
    database.unlink_project(&by_hand.id)?;
    let mut discover = |source, id, folder: &str| -> Result<(String, Vec<String>)> {
        let input = worktree_input(source, id, &worktrees.join(folder), Served);
        let project = database.link_discovered_project(input)?;
        let owned = database.resource_allocations(&project.id, "redis")?;
        let names = owned.into_iter().map(|owned| owned.generated_name);
        Ok((project.slug, names.collect()))
    };
    // A Project in another folder of the repository shares the worktree, but not its data.
    assert_eq!(
        discover(&other, "w1", "feat/other")?,
        ("other-other".into(), vec![])
    );
    // Git's registration identifies a worktree, even one that moved while it was unlinked.
    assert_eq!(
        discover(&source, "w1", "moved")?,
        ("acme-feat".into(), vec!["acme-feat.cache.".into()])
    );
    // Another worktree at the same path gets nothing, whatever the reason the data waits.
    assert_eq!(
        discover(&source, "w4", "fix")?,
        ("acme-fix-1".into(), vec![])
    );
    assert_eq!(
        discover(&source, "w5", "gone")?,
        ("acme-gone-1".into(), vec![])
    );
    assert_eq!(
        waiting_names(&database)?,
        ["acme-fix.cache.", "acme-gone.cache.", "moved.cache."]
    );
    Ok(())
}

#[test]
fn a_removed_worktree_takes_back_its_data_only_by_its_id() -> Result<()> {
    let caches = [("cache", "acme-feat.cache."), ("queue", "acme-feat.queue.")];
    // What happens to the waiting data, the worktree ID discovery finds at the path, or `None` when
    // the user links the path by hand, and the Project that comes out of it.
    for (name, change, linked_as, slug, objects) in [
        ("the same worktree", "", Some("w1"), "acme-feat", 2),
        ("another worktree", "", Some("w2"), "acme-feat-1", 0),
        ("linked by hand", "", None, "feat", 0),
        (
            "one deletion began",
            "UPDATE pending_cleanups SET started = 1 WHERE allocation_name = 'cache'",
            Some("w1"),
            "acme-feat-1",
            1,
        ),
        (
            "listed before PV recorded the worktree",
            "UPDATE pending_cleanups SET worktree_id = NULL, project_path = NULL",
            Some("w1"),
            "acme-feat-1",
            0,
        ),
    ] {
        let (tempdir, _, mut database) = test_database()?;
        let source = link_test_project(&mut database, tempdir.path(), "acme")?;
        let path = tempdir.path().join("worktrees/feat");
        let feat =
            database.link_discovered_project(worktree_input(&source, "w1", &path, Served))?;
        database.replace_project_resource_allocations(&feat.id, "redis", "8.8", &caches)?;
        database.remove_discovered_project(&feat.id)?;
        execute_batch(&mut database, change)?;

        let project = match linked_as {
            Some(id) => {
                database.link_discovered_project(worktree_input(&source, id, &path, Served))?
            }
            None => {
                let linked = database.link_project(resource_only_input(&path, None))?;
                assert_eq!(linked.restored, None, "{name}");
                linked.project
            }
        };
        assert_eq!(project.slug, slug, "{name}");
        assert_eq!(
            database.resource_allocations(&project.id, "redis")?.len(),
            objects,
            "{name}"
        );
        assert_eq!(waiting_names(&database)?.len(), 2 - objects, "{name}");
    }
    Ok(())
}

#[test]
fn a_worktree_linked_by_hand_and_by_discovery_is_the_same_project() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let source = link_test_project(&mut database, tempdir.path(), "acme")?;
    let path = tempdir.path().join("worktrees/feat");
    let discovered =
        database.link_discovered_project(worktree_input(&source, "w1", &path, Served))?;
    let cache = [("cache", "acme-feat.cache.")];
    database.replace_project_resource_allocations(&discovered.id, "redis", "8.8", &cache)?;
    database.unlink_project(&discovered.id)?;

    let by_hand = database.link_project(resource_only_input(&path, None))?;
    assert_eq!(by_hand.project.slug, "acme-feat");
    assert_eq!(by_hand.restored.map(|restored| restored.objects), Some(1));
    database.unlink_project(&by_hand.project.id)?;

    let discovered =
        database.link_discovered_project(worktree_input(&source, "w1", &path, Served))?;
    assert_eq!(discovered.slug, "acme-feat");
    assert!(database.pending_cleanups()?.is_empty());
    Ok(())
}

#[test]
fn runtime_observed_state_round_trips_through_observed_states() -> Result<()> {
    let (_tempdir, paths, mut database) = test_database()?;
    let worker = RuntimeSubject::php_worker("8.4");
    let with_redis = RuntimeSubject::php_worker("8.4+redis");
    let mailpit = RuntimeSubject::resource("mailpit", "1.0");
    for (subject, status, message) in [
        (Gateway, Running, "gateway is ready"),
        (worker, Failed, "readiness timed out"),
        (with_redis, Running, "extension worker is ready"),
        (mailpit, Running, "mailpit is ready"),
        (Gateway, Degraded, "gateway config reload failed"),
    ] {
        database.record_runtime_observed_snapshot(subject, status, Some(message))?;
    }

    let invalid =
        database.record_runtime_observed_snapshot(RuntimeSubject::php_worker(""), Pending, None);

    assert!(matches!(
        invalid,
        Err(StateError::InvalidRuntimeSubject { kind: "php_runtime", value }) if value.is_empty()
    ));
    // A previous daemon must never parse an extension key as a plain PHP track.
    let connection = Connection::open(paths.db())?;
    for (kind, id, expected) in [
        ("php_runtime_worker", "8.4+redis", 1),
        ("runtime", "php_worker:8.4+redis", 0),
    ] {
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM observed_states WHERE subject_kind = ?1 AND subject_id = ?2",
            [kind, id],
            |row| row.get(0),
        )?;
        assert_eq!(count, expected, "{kind} {id}");
    }

    let _settings = state_snapshot_settings().bind_to_scope();
    assert_debug_snapshot!(database.runtime_observed_states()?);

    Ok(())
}

#[test]
fn managed_resource_track_writes_reject_invalid_identities() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;

    let release = Utf8Path::new("/Users/example/.pv/resources/redis/7.2/releases/7.2.5-pv1");
    let invalid = [
        database.request_managed_resource_install(".", "7.2"),
        database.request_managed_resource_install("redis", ".."),
        database.record_managed_resource_track_installed("redis", "7.2", "..", release),
    ];
    let errors = invalid
        .each_ref()
        .map(|result| match result.as_ref().unwrap_err() {
            StateError::InvalidManagedResourceIdentity { kind, value } => (*kind, value.as_str()),
            error => panic!("unexpected identity error: {error}"),
        });
    assert_eq!(
        errors,
        [("name", "."), ("track", ".."), ("artifact version", "..")]
    );
    Ok(())
}

#[test]
fn linked_projects_preserve_ids_and_refresh_hostnames() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let project_path = tempdir.path().join("acme");
    let original = tempdir.path().join("work/../linked-acme");
    let created = database.link_project(LinkProjectInput {
        original_path: original.clone(),
        ..project_input(&project_path, "acme.test", Some("8.4"))
    })?;
    assert_eq!(created.project.path, project_path);
    assert_eq!(created.project.original_path, original);
    assert_eq!(
        database.project_by_path(&project_path)?.as_ref(),
        Some(&created.project)
    );

    // Linking the canonical directory updates the same project, including its original path.
    let updated = database.link_project(project_input(&project_path, "store.test", Some("8.3")))?;

    assert_eq!(created.project.id, updated.project.id);
    let mut settings = state_snapshot_settings();
    settings.add_filter(tempdir.path().as_str(), "<tempdir>");
    let _settings = settings.bind_to_scope();
    assert_debug_snapshot!((created.status, updated.status, database.projects()?));

    Ok(())
}

#[test]
fn linked_projects_assign_immutable_slugs_and_persist_serving_mode() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let first_path = tempdir.path().join("first/Appointment");
    let second_path = tempdir.path().join("second/Appointment");

    let first = database
        .link_project(project_input(&first_path, "appointment.test", None))?
        .project;
    let second = database
        .link_project(resource_only_input(&second_path, None))?
        .project;
    assert_eq!(first.slug, "appointment");
    assert_eq!(first.mode, Served);
    assert_eq!(first.primary_hostname.as_deref(), Some("appointment.test"));
    assert_eq!(second.slug, "appointment-1");
    assert_eq!(second.mode, ResourceOnly);
    assert_eq!(second.primary_hostname, None);
    assert!(
        database
            .project_by_hostname(&format!("{}.invalid", second.id))?
            .is_none()
    );

    // A disabled project keeps any existing hostname reserved.
    for (project, serve_as, mode, status) in [
        (&second, None, ResourceOnly, Unchanged),
        (&first, None, ResourceOnly, Updated),
        (&first, Some("appointment.test"), Served, Updated),
        (&second, Some("appointment-1.test"), Served, Updated),
        (&second, Some("appointment-1.test"), Served, Unchanged),
    ] {
        let linked = database.link_project(relink_input(project, serve_as, None))?;
        assert_eq!(linked.status, status);
        let expected = ProjectRecord {
            mode,
            primary_hostname: serve_as
                .map(str::to_owned)
                .or_else(|| project.primary_hostname.clone()),
            updated_at: linked.project.updated_at.clone(),
            ..project.clone()
        };
        assert_eq!(linked.project, expected);
        assert_eq!(
            database.project_by_slug(&project.slug)?.as_ref(),
            Some(&expected)
        );
        let issue = database
            .project_env_issues()?
            .into_iter()
            .find(|issue| issue.slug == project.slug)
            .unwrap();
        assert_eq!(issue.primary_hostname, expected.primary_hostname);
        if let Some(hostname) = &expected.primary_hostname {
            assert_eq!(
                database.project_by_hostname(hostname)?.as_ref(),
                Some(&expected)
            );
        }
    }

    let maximum_length_name = "a".repeat(63);
    for (parent, expected) in [
        ("long-first", maximum_length_name.clone()),
        ("long-second", format!("{}-1", "a".repeat(61))),
    ] {
        let path = tempdir.path().join(parent).join(&maximum_length_name);
        let linked =
            database.link_project(project_input(&path, &format!("{parent}.test"), None))?;
        assert_eq!(linked.project.slug, expected);
    }
    for slug in [Some("changed"), None] {
        let update = execute(
            &mut database,
            "UPDATE projects SET project_slug = ?1 WHERE id = ?2",
            params![slug, first.id],
        );
        assert!(matches!(update, Err(StateError::Sqlite(_))));
        assert_eq!(database.require_project(&first.id)?.slug, "appointment");
    }

    Ok(())
}

#[test]
fn project_reconciliation_finalization_rolls_back_gateway_state_on_failure() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let project = link_test_project(&mut database, tempdir.path(), "acme")?;
    database.replace_project_php_runtime(&project.id, &php_runtime_input("8.4", &[]))?;
    execute_batch(
        &mut database,
        "CREATE TRIGGER fail_project_observed_state
            BEFORE INSERT ON observed_states
            BEGIN
                SELECT RAISE(ABORT, 'forced observed-state failure');
            END;",
    )?;

    let result = database.finalize_project_reconciliation(ProjectReconciliationStateInput {
        php_runtime: Some(php_runtime_input("8.3", &[])),
        env_message: Some("rendered Project env".to_owned()),
        ..rendered_project(&project, ResourceOnly)
    });
    let after_failure = database.require_project(&project.id)?;

    assert!(result.is_err());
    assert_eq!(after_failure.mode, Served);
    assert_eq!(after_failure.primary_hostname.as_deref(), Some("acme.test"));
    assert_eq!(after_failure.php_runtime.track.as_deref(), Some("8.4"));
    assert!(database.project_env_observed_state(&project.id)?.is_none());

    Ok(())
}

#[test]
fn project_php_extensions_round_trip_and_clear_on_scalar_track_change() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let path = tempdir.path().join("acme");
    let project = database
        .link_project(project_input(&path, "acme.test", Some("8.4")))?
        .project;

    let loaded = ProjectPhpRuntimeInput {
        requested_extensions: vec!["xdebug".to_owned(), "redis".to_owned()],
        ignored_extensions: vec!["missing".to_owned()],
        ..php_runtime_input("8.4", &["redis", "xdebug"])
    };
    let unsupported = vec!["not-supported-yet".to_owned()];
    let ignored = ProjectPhpRuntimeInput {
        requested_extensions: unsupported.clone(),
        ignored_extensions: unsupported.clone(),
        ..php_runtime_input("8.4", &[])
    };
    for (input, key) in [(&loaded, "8.4+redis+xdebug"), (&ignored, "8.4")] {
        let stored = database
            .replace_project_php_runtime(&project.id, input)?
            .php_runtime;
        let same_track = database.link_project(project_input(&path, "acme.test", Some("8.4")))?;
        assert_eq!(same_track.status, Unchanged);
        assert_eq!(same_track.project.php_runtime, stored);
        assert_eq!(stored.track.as_deref(), Some(input.track.as_str()));
        assert_eq!(stored.requested_extensions, input.requested_extensions);
        assert_eq!(stored.loaded_extensions, input.loaded_extensions);
        assert_eq!(stored.ignored_extensions, input.ignored_extensions);
        assert_eq!(
            state::php_runtime_key("8.4", &stored.loaded_extensions)?,
            key
        );
    }
    // Unsupported names are allowed in requests, never in the loaded runtime identity.
    let invalid = ProjectPhpRuntimeInput {
        loaded_extensions: unsupported,
        ..php_runtime_input("8.4", &[])
    };
    let before = database.require_project(&project.id)?;
    assert!(matches!(
        database.replace_project_php_runtime(&project.id, &invalid),
        Err(StateError::InvalidRuntimeSubject { kind: "php_extension", value })
            if value == "not-supported-yet"
    ));
    assert_eq!(database.require_project(&project.id)?, before);

    let duplicate = ["xdebug", "redis", "redis"].map(str::to_owned);
    assert_eq!(
        state::php_runtime_key("8.4", &duplicate)?,
        "8.4+redis+xdebug"
    );

    database.replace_project_php_runtime(&project.id, &loaded)?;
    let updated = database.link_project(project_input(&path, "acme.test", Some("8.3")))?;
    let runtime = updated.project.php_runtime;
    assert_eq!(runtime.track.as_deref(), Some("8.3"));
    assert!(runtime.requested_extensions.is_empty());
    assert!(runtime.loaded_extensions.is_empty());
    assert!(runtime.ignored_extensions.is_empty());
    Ok(())
}

#[test]
fn link_project_rejects_invalid_input_shapes() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;

    let valid = project_input(&tempdir.path().join("acme"), "acme.test", None);
    let invalid = [
        LinkProjectInput {
            path: "relative".into(),
            ..valid.clone()
        },
        LinkProjectInput {
            original_path: "relative".into(),
            ..valid.clone()
        },
        LinkProjectInput {
            serve_as: Some("Acme.test".to_owned()),
            ..valid.clone()
        },
        LinkProjectInput {
            desired_php_track: Some(String::new()),
            ..valid
        },
    ];
    assert_debug_snapshot!(invalid.map(|input| database.link_project(input).unwrap_err()));
    Ok(())
}

#[test]
fn nested_projects_can_use_subdomains_but_not_another_projects_hostname() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let root = tempdir.path();
    let first = link_test_project(&mut database, root, "acme")?;
    let other = link_test_project(&mut database, root, "other")?;
    database.validate_project_primary_hostname(&first.id, "acme.test")?;
    database.validate_project_primary_hostname(&other.id, "api.acme.test")?;
    let nested = first.path.join("packages/api");
    let subdomain = database.link_project(project_input(&nested, "api.acme.test", None))?;
    assert_eq!(subdomain.status, Created);
    assert_eq!(
        database.nearest_project_for_path(&nested.join("src"))?,
        Some(subdomain.project)
    );

    let duplicate = project_input(&root.join("duplicate"), "acme.test", None);
    for collision in [
        database
            .validate_project_primary_hostname(&other.id, "acme.test")
            .unwrap_err(),
        database.link_project(duplicate).unwrap_err(),
    ] {
        assert!(matches!(
            collision,
            StateError::ProjectHostnameCollision { hostname, project_id }
                if hostname == "acme.test" && project_id == first.id
        ));
    }
    Ok(())
}

#[test]
fn nearest_project_resolution_stops_at_the_git_checkout() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let main = tempdir.path().join("acme");
    let member = main.join("apps/api");
    let worktree = main.join(".claude/worktrees/happy-otter");
    let submodule = main.join("vendor/sdk");
    let nested_repository = main.join("packages/tools");
    let unversioned = tempdir.path().join("notes");
    state::fs::ensure_user_dir(&main.join(".git"))?;
    state::fs::write_sensitive_file(
        &worktree.join(".git"),
        "gitdir: ../../../.git/worktrees/happy-otter\n",
    )?;
    state::fs::write_sensitive_file(&submodule.join(".git"), "gitdir: ../../.git/modules/sdk\n")?;
    state::fs::ensure_user_dir(&nested_repository.join(".git"))?;
    for (path, hostname) in [
        (&main, "acme.test"),
        (&member, "api.acme.test"),
        (&unversioned, "notes.test"),
    ] {
        database.link_project(project_input(path, hostname, None))?;
    }
    for (path, hostname) in [
        (main.clone(), Some("acme.test")),
        (main.join("app/Models"), Some("acme.test")),
        (main.join("apps/apiary"), Some("acme.test")),
        (main.join("apps/./api/"), Some("api.acme.test")),
        (member.join("src"), Some("api.acme.test")),
        (worktree.join("apps/api/src"), None),
        (submodule.join("src"), None),
        (nested_repository, None),
        (unversioned.join("drafts"), Some("notes.test")),
    ] {
        let project = database.nearest_project_for_path(&path)?;
        assert_eq!(
            project
                .as_ref()
                .map(ProjectRecord::served_hostname)
                .transpose()?,
            hostname,
            "{path}"
        );
    }

    let linked = database.link_project(project_input(&worktree, "acme-happy-otter.test", None))?;
    assert_eq!(linked.project.served_hostname()?, "acme-happy-otter.test");
    assert_eq!(
        database.nearest_project_for_path(&worktree.join("apps/api/src"))?,
        Some(linked.project)
    );
    Ok(())
}

#[test]
fn recent_jobs_returns_the_latest_one_hundred_jobs() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;

    for job_number in 1..=105 {
        let job = database.start_job("test", &format!("scope_{job_number}"))?;
        database.complete_job(&job.id, "done")?;
    }

    let jobs = database.recent_jobs()?;
    let stored_job_count = query_i64(&database, "SELECT COUNT(*) FROM jobs")?;

    assert_eq!(jobs.len(), 100);
    assert_eq!(jobs[0].id, "job_000105");
    assert_eq!(jobs[99].id, "job_000006");
    assert_eq!(stored_job_count, 100);

    Ok(())
}

#[test]
fn port_allocator_persists_reuses_avoids_collisions_and_releases_assignments() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;
    let mysql = PortRequest::resource("mysql", "8.4", "default", 3306).with_fallback(45000..=45009);
    let redis =
        PortRequest::resource("redis", "8.6", "default", 45000).with_fallback(45000..=45009);

    let assigned_mysql = database.assign_port(mysql.clone(), |port| port != 3306)?;
    let reused_mysql = database.assign_port(mysql.clone(), |port| port == assigned_mysql.port)?;
    let assigned_redis = database.assign_port(redis, |_port| true)?;
    let released_mysql = database.release_port(assigned_mysql.owner.clone())?;
    let reassigned_mysql = database.assign_port(mysql, |port| port != 3306)?;
    let smtp = PortRequest::resource("mailpit", "1.0", "smtp", 1025).with_fallback(45000..=45009);
    let dashboard =
        PortRequest::resource("mailpit", "1.0", "dashboard", 8025).with_fallback(45000..=45009);

    let assigned_smtp = database.assign_port(smtp.clone(), |_port| true)?;
    assert!(matches!(
        database.assign_port(dashboard.clone(), |_| false),
        Err(StateError::NoAvailablePort { name, attempts: 11, .. })
            if name == r#"resource "mailpit" track "1.0" port "dashboard""#
    ));
    let assigned_dashboard = database.assign_port(dashboard, |_port| true)?;
    let reused_smtp = database.assign_port(smtp, |_port| true)?;
    let released_dashboard = database.release_port(assigned_dashboard.owner.clone())?;

    assert_eq!(reused_mysql, assigned_mysql);
    assert_eq!(reused_smtp, assigned_smtp);
    assert!(released_mysql && released_dashboard);
    assert_eq!(assigned_mysql.port, 45000);
    assert_eq!(assigned_redis.port, 45001);
    assert_eq!(reassigned_mysql.port, 45000);
    assert_eq!(assigned_smtp.port, 1025);
    assert_eq!(assigned_dashboard.port, 8025);
    assert_eq!(
        database.assigned_ports()?,
        [assigned_smtp, reassigned_mysql, assigned_redis]
    );

    Ok(())
}

#[test]
fn dns_port_allocator_persists_and_reuses_preferred_assignment() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;

    let assigned_dns = database.assign_port(PortRequest::pv_dns(), |_| true)?;
    assert_eq!(assigned_dns.port, 15353);
    let reused_dns = database.assign_port(PortRequest::pv_dns(), |_| false)?;
    assert_eq!(reused_dns, assigned_dns);

    database.release_port(PortOwner::Dns)?;
    let fallback_dns = database.assign_port(PortRequest::pv_dns(), |port| port != 15353)?;
    assert_eq!(fallback_dns.port, 15000);
    assert_eq!(database.assigned_ports()?, [fallback_dns]);

    database.release_port(PortOwner::Dns)?;
    let last_fallback_dns =
        database.assign_port(PortRequest::pv_dns(), |port| port == *RUNTIME_PORTS.end())?;
    assert_eq!(last_fallback_dns.port, *RUNTIME_PORTS.end());

    Ok(())
}

/// The daemon moves its DNS port when another program took it, but never onto a port another
/// owner holds, as a stopped worker's port looks free.
#[test]
fn dns_port_moves_unless_another_owner_holds_the_port() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;
    database.assign_port(PortRequest::pv_dns(), |port| port == 15353)?;
    let worker = database.assign_php_worker_port("8.4", |_port| true)?;

    assert!(matches!(
        database.move_dns_port(worker.port),
        Err(StateError::NoAvailablePort { attempts: 1, .. })
    ));
    assert_eq!(database.dns_port()?, Some(15353));
    let moved = database.move_dns_port(15400)?;
    assert_eq!(moved.owner, PortOwner::Dns);
    assert_eq!(moved.port, 15400);
    assert_eq!(
        worker.owner,
        PortOwner::PhpWorker {
            php_runtime_key: "8.4".to_owned()
        }
    );
    assert_eq!(database.assigned_ports()?, [moved, worker]);

    Ok(())
}

#[test]
fn php_worker_port_allocator_persists_one_port_per_track() -> Result<()> {
    let (_tempdir, paths, mut database) = test_database()?;
    let worker = |key: &str| PortRequest::php_worker(key, 45000).with_fallback(45000..=45009);
    let php84 = database.assign_port(worker("8.4"), |port| port == 45000)?;
    assert_eq!(database.assign_port(worker("8.4"), |_| false)?, php84);
    let php83 = database.assign_port(worker("8.3"), |_| true)?;
    assert!(matches!(
        database.assign_port(worker("../8.4"), |_| true),
        Err(StateError::InvalidRuntimeSubject { kind: "php_runtime", value }) if value == "../8.4"
    ));
    let php84_redis = database.assign_port(worker("8.4+redis"), |_| true)?;
    drop(database);
    let mut reopened = Database::open(&paths)?;
    assert_eq!(reopened.assign_php_worker_port("8.4", |_| false)?, php84);
    let exhausted = reopened.assign_php_worker_port("8.5", |_| false);
    assert!(matches!(
        exhausted,
        Err(StateError::NoAvailablePort { name, attempts: 4000, .. }) if name == r#"php worker "8.5""#
    ));

    assert_eq!(
        [php83.port, php84.port, php84_redis.port],
        [45001, 45000, 45002]
    );
    assert_eq!(reopened.assigned_ports()?, [php83, php84, php84_redis]);

    Ok(())
}

fn reconcile(
    database: &mut Database,
    scope: &str,
    subjects: &[JobDiagnosticSubject],
) -> Result<()> {
    let job = database.start_job("reconcile", scope)?;
    Ok(database.finish_job(&job.id, Ok("ready"), subjects)?)
}

#[test]
fn only_matching_coverage_resolves_failures_and_preserves_history() -> Result<()> {
    let resource = |name: &str| Resource(ResourceTrack::new(name, "8.4"));
    for (kind, scope, subject) in [
        ("reconcile", "resource:caddy:2", GatewayRuntime),
        ("reconcile", "resource:php:8.4", SystemReconciliation),
        ("reconcile", "resource:frankenphp:8.4", SystemReconciliation),
        ("reconcile", "resource:mysql:8.4", resource("mysql")),
        ("restart", "resource:php:8.4", resource("php")),
        ("update", "system", SystemReconciliation),
        ("update", "system", UpdateAssessment),
    ] {
        let (_tempdir, _, mut database) = test_database()?;
        let failure = database.start_job(kind, scope)?;
        if kind == "update" && subject == SystemReconciliation {
            database.finish_job(&failure.id, Err("failed"), std::slice::from_ref(&subject))?;
        } else {
            database.fail_job(&failure.id, "failed")?;
        }
        let unresolved = database.unresolved_job_failures()?;
        let [record] = unresolved.as_slice() else {
            panic!("{scope}: {unresolved:?}");
        };
        assert_eq!(record.job.id, failure.id);
        assert_eq!(record.job.scope, scope);
        assert_eq!(record.job.status, JobStatus::Failed);
        assert_eq!(record.subject, subject);

        if subject == SystemReconciliation {
            reconcile(&mut database, "resource:caddy:2", &[GatewayRuntime])?;
        } else {
            reconcile(&mut database, "system", &[SystemReconciliation])?;
        }
        assert_eq!(database.unresolved_job_failures()?, unresolved);
        let update = database.start_job("update", "system")?;
        database.finish_job(&update.id, Ok("current"), &[UpdateAssessment])?;
        if subject != UpdateAssessment {
            assert_eq!(database.unresolved_job_failures()?, unresolved);
            reconcile(&mut database, "system", &[subject])?;
        }
        assert!(database.unresolved_job_failures()?.is_empty());
        assert!(database.recent_jobs()?.contains(&record.job));
    }
    Ok(())
}

#[test]
fn project_failures_follow_completion_order_and_can_recur() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let id = link_test_project(&mut database, tempdir.path(), "acme")?.id;
    let scope = &format!("project:{id}");
    let project = Project(id);
    let failure = database.start_job("reconcile", scope)?;
    database.fail_job(&failure.id, "failed")?;
    reconcile(&mut database, scope, &[project.clone(), GatewayRuntime])?;
    assert!(database.unresolved_job_failures()?.is_empty());
    let jobs = database.recent_jobs()?;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].id, failure.id);
    assert_eq!(jobs[1].status, JobStatus::Failed);

    let recurring = database.start_job("reconcile", scope)?;
    reconcile(&mut database, scope, slice::from_ref(&project))?;
    database.fail_job(&recurring.id, "late failure")?;
    let unresolved = database.unresolved_job_failures()?;
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].job.id, recurring.id);
    assert_eq!(unresolved[0].subject, project);
    Ok(())
}

#[test]
fn a_late_success_outside_recent_jobs_resolves_only_its_own_subject() -> Result<()> {
    let (tempdir, _, mut database) = test_database()?;
    let slow = database.start_job("reconcile", "system")?;
    let failure = database.start_job("reconcile", "system")?;
    let project = Project(link_test_project(&mut database, tempdir.path(), "acme")?.id);
    database.finish_job(
        &failure.id,
        Err("failed"),
        &[project.clone(), GatewayRuntime],
    )?;
    for _ in 0..99 {
        database.start_job("reconcile", "system")?;
    }
    database.finish_job(&slow.id, Ok("ready"), &[GatewayRuntime])?;
    assert!(!database.recent_jobs()?.iter().any(|job| job.id == slow.id));
    let failures = database.unresolved_job_failures()?;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].subject, project);
    assert_eq!(failures[0].job.id, failure.id);
    Ok(())
}

#[test]
fn gateway_health_resolves_only_strictly_older_gateway_failures() -> Result<()> {
    for scope in ["system", "resource:php:8.4", "resource:frankenphp:8.4"] {
        let (_tempdir, _, mut database) = test_database()?;
        let system = database.start_job("reconcile", scope)?;
        database.fail_job(&system.id, "System config failed")?;
        let gateway = database.start_job("reconcile", "resource:caddy:2")?;
        database.fail_job(&gateway.id, "Gateway failed")?;
        database.record_runtime_observed_snapshot(Gateway, Running, Some("Gateway ready"))?;
        execute_batch(
            &mut database,
            "UPDATE jobs SET finished_at = '2026-01-01T00:00:00Z';
                 UPDATE observed_states SET observed_at = '2026-01-01T00:00:00Z';",
        )?;
        let unresolved = database.unresolved_job_failures()?;
        assert_eq!(unresolved.len(), 2);
        assert_eq!(unresolved[0].job.id, gateway.id);
        assert_eq!(unresolved[0].subject, GatewayRuntime);
        assert_eq!(unresolved[1].job.id, system.id);
        assert_eq!(unresolved[1].subject, SystemReconciliation);

        execute_batch(
            &mut database,
            "UPDATE observed_states SET observed_at = '2026-01-01T00:00:01Z';",
        )?;
        assert_eq!(database.unresolved_job_failures()?, unresolved[1..]);
    }
    Ok(())
}

#[test]
fn finishing_unknown_job_returns_typed_error() -> Result<()> {
    let (_tempdir, _, mut database) = test_database()?;
    for result in [
        database.complete_job("missing", "done"),
        database.fail_job("missing", "failed"),
    ] {
        assert!(matches!(result, Err(StateError::JobNotFound { id }) if id == "missing"));
    }
    Ok(())
}

fn link_test_project(
    database: &mut Database,
    root: &Utf8Path,
    name: &str,
) -> Result<ProjectRecord> {
    let input = project_input(&root.join(name), &format!("{name}.test"), None);
    Ok(database.link_project(input)?.project)
}

fn waiting_names(database: &Database) -> Result<Vec<String>> {
    Ok(database
        .pending_cleanups()?
        .into_iter()
        .map(|cleanup| cleanup.generated_name)
        .collect())
}

fn migration_backup_table_counts(paths: &PvPaths) -> Result<Vec<i64>> {
    let mut table_counts = Vec::new();

    for backup_name in state::fs::migration_backups(paths)? {
        let connection = Connection::open(paths.root().join(backup_name))?;
        table_counts.push(connection.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name GLOB 'm[0-9]*'",
            [],
            |row| row.get(0),
        )?);
    }

    Ok(table_counts)
}

#[test]
fn closing_the_last_connection_keeps_the_wal_files_and_empties_the_wal() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let wal = paths.root().join("pv.db-wal");
    let shared_memory = paths.root().join("pv.db-shm");

    let mut after_each_close = Vec::new();
    for track in ["8.4", "8.5", "8.4"] {
        let mut database = Database::open(&paths)?;
        database.record_global_php_default_track(track)?;
        drop(database);
        after_each_close.push((
            file_len(&wal)?,
            state::fs::path_entry_exists(&shared_memory)?,
        ));
    }
    // A reader, such as a shim, can outlive a writer and close last.
    for track in ["8.5", "8.4"] {
        let reader = Database::open_current_read_only(&paths)?
            .context("pv.db disappeared after the last close")?;
        reader.global_php_default_track()?;
        let mut writer = Database::open(&paths)?;
        writer.record_global_php_default_track(track)?;
        drop(writer);
        drop(reader);
        after_each_close.push((
            file_len(&wal)?,
            state::fs::path_entry_exists(&shared_memory)?,
        ));
    }
    let reader =
        Database::open_read_only(&paths)?.context("pv.db disappeared after the last close")?;

    assert_eq!(after_each_close, [(0, true); 5]);
    assert_eq!(reader.global_php_default_track()?, Some("8.4".to_string()));

    Ok(())
}

fn file_len(path: &Utf8Path) -> Result<u64> {
    Ok(fs_err::metadata(path)?.len())
}
