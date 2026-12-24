use std::time::Duration;

use anyhow::{Context, Result};
use platform::clock::{self, FakeClock, Limit};
use pv_fake::{FakeSettings, Persona, register_worktree};
use state::testing::{test_home, worktree_input};
use state::{
    CleanupDelay, CleanupReason, Database, JobStatus, ProjectEnvObservedStatus, ProjectMode,
    ProjectRecord, PvPaths,
};

use crate::daemon_fixture::{
    eventually, seed_foundation_caddy, seed_foundation_caddy_with, shutdown_after, start_daemon,
    wait_for_health_scan, with_daemon,
};
use crate::host::{install_postgres_fakes, link_project, write_project_config};

const PERIOD: Limit = Limit::new("cleanup period", Duration::from_secs(12 * 60 * 60));
const MISSING_PERIOD: Limit = Limit::new(
    "missing checkout period",
    Duration::from_secs(7 * 24 * 60 * 60),
);

/// Lists allocations of a worktree that Git removed, on a track that has a data directory.
fn seed_cleanups(
    paths: &PvPaths,
    source: &ProjectRecord,
    resource: &str,
    track: &str,
    count: usize,
) -> Result<()> {
    let mut database = Database::open(paths)?;
    let path = paths.home().join(format!("worktrees/{resource}"));
    let input = worktree_input(source, resource, &path, ProjectMode::ResourceOnly);
    let worktree = database.link_discovered_project(input)?;
    let names = (0..count)
        .map(|index| format!("{resource}_{index}"))
        .collect::<Vec<_>>();
    let allocations = names
        .iter()
        .map(|name| (name.as_str(), name.as_str()))
        .collect::<Vec<_>>();
    database.replace_project_resource_allocations(&worktree.id, resource, track, &allocations)?;
    database.remove_discovered_project(&worktree.id)?;
    Ok(state::fs::ensure_user_dir(
        &paths.resource_data_dir(resource, track),
    )?)
}

/// The statuses of finished and running system reconciliations, newest first.
fn system_jobs(paths: &PvPaths) -> Result<Vec<JobStatus>> {
    Ok(Database::open(paths)?
        .recent_jobs()?
        .into_iter()
        .filter(|job| job.scope == "system")
        .map(|job| job.status)
        .collect())
}

async fn scan(clock: &FakeClock) -> Result<()> {
    clock
        .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
        .await?;
    wait_for_health_scan(clock).await
}

/// Runs a few health scans and returns once a system reconciliation any of them requested would
/// have a job. The config edit's own request goes through the same debouncer, behind theirs.
async fn scan_and_settle(clock: &FakeClock, paths: &PvPaths, source: &ProjectRecord) -> Result<()> {
    for _ in 0..3 {
        scan(clock).await?;
    }
    let scope = format!("project:{}", source.id);
    let edits = || -> Result<usize> {
        let jobs = Database::open(paths)?.recent_jobs()?;
        Ok(jobs.iter().filter(|job| job.scope == scope).count())
    };
    let edit = edits()? + 1;
    write_project_config(source, &format!("serve: false\n# edit {edit}\n"))?;
    eventually(|| {
        let jobs = Database::open(paths)?.recent_jobs()?;
        let settled = edits()? == edit && jobs.iter().all(|job| job.status != JobStatus::Running);
        Ok(settled.then_some(()))
    })
    .await
}

#[tokio::test]
async fn the_running_daemon_deletes_due_data_in_batches_and_leaves_failures() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    pv_fake::install_monitor(&paths)?;
    seed_foundation_caddy(&paths)?;
    let release = paths.resources().join("postgres/18/releases/18.0-pv1");
    install_postgres_fakes(&release, Persona::Postgres)?;
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed("postgres", "18", "18.0-pv1", &release)?;
    let source = link_project(
        &paths,
        &paths.home().join("acme"),
        "acme.test",
        "serve: false\n",
    )?;
    seed_cleanups(&paths, &source, "postgres", "18", 60)?;
    // This track was uninstalled and its data kept, so its object can't be deleted.
    seed_cleanups(&paths, &source, "mysql", "8.0", 1)?;
    let clock = clock::install_fake_for_test();

    let daemon = start_daemon(&paths).await?;
    shutdown_after(daemon, &paths, async {
        wait_for_health_scan(clock).await?;
        scan(clock).await?;
        assert_eq!(system_jobs(&paths)?.len(), 1);
        assert_eq!(database.pending_cleanups()?.len(), 61);

        pv_fake::seed_resource_port(&mut database, "postgres", "18", "postgres")?;
        let (_, passed) = tokio::join!(clock::sleep(&PERIOD), clock.advance_when_waiting(&PERIOD));
        passed?;
        let jobs_finished = async |count: usize| {
            eventually(|| {
                let jobs = system_jobs(&paths)?;
                Ok((jobs == vec![JobStatus::Succeeded; count]).then_some(()))
            })
            .await
        };
        jobs_finished(2).await?;
        assert_eq!(database.pending_cleanups()?.len(), 11);

        pv_fake::seed_resource_port(&mut database, "postgres", "18", "postgres")?;
        scan(clock).await?;
        jobs_finished(3).await?;
        let left = database.pending_cleanups()?;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].resource_name, "mysql");
        assert!(left[0].last_error.is_some());

        scan_and_settle(clock, &paths, &source).await?;
        assert_eq!(system_jobs(&paths)?.len(), 3);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn due_data_the_reconciliation_never_reaches_is_not_requested_again() -> Result<()> {
    // The Gateway never accepts its config, so no job gets as far as deleting anything.
    let (_tempdir, paths) = test_home()?;
    pv_fake::install_monitor(&paths)?;
    let rejecting = FakeSettings {
        validate_exit_code: Some(1),
        ..FakeSettings::default()
    };
    seed_foundation_caddy_with(&paths, rejecting)?;
    let mut database = Database::open(&paths)?;
    let source = link_project(
        &paths,
        &paths.home().join("acme"),
        "acme.test",
        "serve: false\n",
    )?;
    seed_cleanups(&paths, &source, "mysql", "8.0", 1)?;
    database.record_cleanup_delay(CleanupDelay::Minutes(0))?;
    let clock = clock::install_fake_for_test();

    with_daemon(&paths, async {
        wait_for_health_scan(clock).await?;
        scan(clock).await?;
        eventually(|| Ok((system_jobs(&paths)? == [JobStatus::Failed; 2]).then_some(()))).await?;
        scan_and_settle(clock, &paths, &source).await?;
        assert_eq!(system_jobs(&paths)?.len(), 2);
        assert_eq!(database.pending_cleanups()?[0].last_error, None);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_missing_worktree_folder_requests_one_reconciliation_per_change() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    pv_fake::install_monitor(&paths)?;
    seed_foundation_caddy(&paths)?;
    let source = link_project(
        &paths,
        &paths.home().join("acme"),
        "acme.test",
        "serve: false\n",
    )?;
    state::fs::ensure_user_dir(&source.path.join(".git"))?;
    let checkout = paths.home().join("worktrees/feat");
    let entry = register_worktree(&source.path, "feat", &checkout)?;
    // Git's entry stays as it is while the folder goes and comes back.
    let write_checkout = || -> Result<()> {
        state::fs::write_sensitive_file(&checkout.join("pv.yml"), "serve: false\n")?;
        let git_file = format!("gitdir: {entry}\n");
        Ok(state::fs::write_sensitive_file(
            &checkout.join(".git"),
            &git_file,
        )?)
    };
    write_checkout()?;
    let mut database = Database::open(&paths)?;
    database.record_cleanup_delay(CleanupDelay::Never)?;
    let clock = clock::install_fake_for_test();

    with_daemon(&paths, async {
        wait_for_health_scan(clock).await?;
        let settled = async |count: usize| {
            eventually(|| {
                let jobs = system_jobs(&paths)?;
                Ok((jobs.len() == count && !jobs.contains(&JobStatus::Running)).then_some(()))
            })
            .await
            .with_context(|| format!("waiting for system job {count}"))?;
            scan_and_settle(clock, &paths, &source).await?;
            assert_eq!(system_jobs(&paths)?.len(), count);
            Ok::<_, anyhow::Error>(())
        };
        settled(1).await?;
        let linked = database
            .project_by_slug("acme-feat")?
            .context("missing worktree Project")?;
        let cache = [("cache", "acme-feat.cache.")];
        database.replace_project_resource_allocations(&linked.id, "redis", "8.8", &cache)?;
        // PV drops a cleanup whose track has no data left.
        state::fs::ensure_user_dir(&paths.resource_data_dir("redis", "8.8"))?;

        state::fs::delete_dir_all(&checkout)?;
        scan(clock).await?;
        settled(2).await?;
        let missing = database.require_project(&linked.id)?;
        assert!(missing.worktree.unwrap().checkout_missing_since.is_some());
        // `pv status` lists the Project because reconciliation records its env as failed.
        assert_eq!(
            database
                .project_env_observed_state(&linked.id)?
                .map(|env| env.status),
            Some(ProjectEnvObservedStatus::Failed)
        );

        let (_, passed) = tokio::join!(
            clock::sleep(&MISSING_PERIOD),
            clock.advance_when_waiting(&MISSING_PERIOD)
        );
        passed?;
        settled(3).await?;
        assert!(database.discovered_projects(&source.id)?.is_empty());
        let [waiting] = database.pending_cleanups()?.try_into().unwrap();
        assert_eq!(waiting.reason, CleanupReason::WorktreeRemoved);

        write_checkout()?;
        scan(clock).await?;
        settled(4).await?;
        let returned = database
            .project_by_slug("acme-feat")?
            .context("missing returned worktree Project")?;
        let owned = database.resource_allocations(&returned.id, "redis")?;
        assert_eq!(owned[0].generated_name, "acme-feat.cache.");
        assert!(database.pending_cleanups()?.is_empty());
        Ok(())
    })
    .await
}
