use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use crate::daemon_fixture::{
    eventually, seed_foundation_caddy, shutdown_after, start_daemon, wait_for_finished_job,
    wait_for_health_scan, with_daemon,
};
use crate::host::{install_postgres_fakes, link_project, process_is_alive};
use anyhow::{Context, Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use insta::assert_debug_snapshot;
use platform::clock::{self, real};
use pv_fake::{FakeSettings, InstalledFake, Persona, register_worktree};
use state::testing::{resource_only_input, worktree_input};
use state::{
    CleanupDelay, Database, JobRecord, JobStatus, ProjectEnvObservedStatus, ProjectMode,
    ProjectRecord, PvPaths, WorktreeDiscoveryIssueKind,
};
use std::collections::{BTreeMap, BTreeSet};

struct Fixture {
    _tempdir: Utf8TempDir,
    root: Utf8PathBuf,
    paths: PvPaths,
    source: ProjectRecord,
    caddy: InstalledFake,
}

impl Fixture {
    fn new() -> Result<Self> {
        let tempdir = tempdir()?;
        let root = state::fs::canonicalize(tempdir.path())?;
        let paths = PvPaths::for_home(root.join("home"));
        let path = root.join("source");
        state::fs::ensure_user_dir(&path.join(".git"))?;
        state::fs::write_sensitive_file(&path.join(".env"), "SOURCE_ENV=copied\n")?;
        let source = link_project(&paths, &path, "source.test", "serve: false\n")?;
        pv_fake::install_monitor(&paths)?;
        let caddy = seed_foundation_caddy(&paths)?;
        Ok(Self {
            _tempdir: tempdir,
            root,
            paths,
            source,
            caddy,
        })
    }

    fn worktree(
        &self,
        name: &str,
        prepare: Option<&str>,
        setup: Option<&str>,
    ) -> Result<Utf8PathBuf> {
        let path = self.root.join(name);
        register_worktree(&self.source.path, name, &path)?;
        let mut config = "serve: false\nenv:\n  READY: ready\n".to_owned();
        if prepare.is_some() || setup.is_some() {
            config.push_str("hooks:\n");
        }
        for (phase, command) in [("prepare", prepare), ("setup", setup)] {
            if let Some(command) = command {
                config.push_str(&format!(
                    "  {phase}:\n    - {}\n",
                    serde_json::to_string(command)?
                ));
            }
        }
        state::fs::write_sensitive_file(&path.join("pv.yml"), &config)?;
        // The user approved these commands once, as `pv link` in a terminal would.
        let commands = [prepare, setup]
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        Database::open(&self.paths)?
            .approve_hook_commands(&state::hook_approval_folder(&path), &commands)?;
        Ok(path)
    }

    async fn wait_for_hooks(&self, count: usize, status: JobStatus) -> Result<Vec<JobRecord>> {
        eventually(|| {
            let jobs = self.hook_jobs()?;
            Ok(
                (jobs.len() == count && jobs.iter().all(|job| job.status == status))
                    .then_some(jobs),
            )
        })
        .await
        .with_context(|| format!("waiting for {count} {status:?} hooks"))
    }

    fn blocked_setups(&self) -> Result<Vec<Utf8PathBuf>> {
        let setup = format!("touch started; {}", hold_until("release"));
        (0..6)
            .map(|index| self.worktree(&format!("setup-{index}"), None, Some(&setup)))
            .collect()
    }

    async fn wait_for_full_pool(&self, worktrees: &[Utf8PathBuf]) -> Result<Vec<JobRecord>> {
        let jobs = self
            .wait_for_hooks(worktrees.len(), JobStatus::Running)
            .await?;
        eventually(|| Ok((started_count(worktrees) == 4).then_some(())))
            .await
            .context("start four hooks")?;
        for job in &jobs {
            let log = self.paths.hook_log_for_scope(&job.scope).unwrap();
            assert!(
                job.summary.as_ref().unwrap().contains(log.as_str()),
                "{job:?}"
            );
        }
        Ok(jobs)
    }

    fn discovered(&self) -> Result<Vec<ProjectRecord>> {
        Ok(Database::open(&self.paths)?.discovered_projects(&self.source.id)?)
    }

    fn hook_failure_count(&self) -> Result<usize> {
        Ok(Database::open(&self.paths)?
            .unresolved_job_failures()?
            .into_iter()
            .filter(|failure| failure.job.kind == "hooks")
            .count())
    }

    fn hook_jobs(&self) -> Result<Vec<JobRecord>> {
        Ok(Database::open(&self.paths)?
            .recent_jobs()?
            .into_iter()
            .filter(|job| job.kind == "hooks")
            .collect())
    }
}

// Hook commands are shell behavior, not a runtime fake. Every held command gives up after 150s.
fn hold_until(path: &str) -> String {
    format!(
        "attempt=0; while [ ! -f {path} ]; do [ \"$attempt\" -lt 1500 ] || exit 91; attempt=$((attempt + 1)); sleep 0.1; done"
    )
}

fn started_count(paths: &[Utf8PathBuf]) -> usize {
    paths
        .iter()
        .filter(|path| path.join("started").exists())
        .count()
}

async fn file_exists(path: &Utf8Path) -> Result<()> {
    eventually(|| Ok(state::fs::path_entry_exists(path)?.then_some(()))).await
}

async fn reconcile(paths: &PvPaths, scope: &str) -> Result<()> {
    let job_id = daemon::submit_job(paths, "reconcile", scope).await?;
    let completed = wait_for_finished_job(paths, &job_id).await?;
    anyhow::ensure!(
        completed.status == JobStatus::Succeeded,
        "reconciliation failed: {:?}",
        completed.error
    );
    Ok(())
}

#[tokio::test]
async fn health_scan_reconciles_only_when_worktree_discovery_findings_change() -> Result<()> {
    let fixture = Fixture::new()?;
    let secret = "pv-token_sk_live_fixture_DO_NOT_EXPOSE";
    let names = ["old-a", "old-b"];
    let entries = names.map(|name| fixture.source.path.join(".git/worktrees").join(name));
    for (name, entry) in names.into_iter().zip(&entries) {
        fixture.worktree(name, None, None)?;
        state::fs::delete_dir_all(&fixture.root.join(name))?;
        state::fs::write_sensitive_file(&entry.join("pv-id"), secret)?;
    }
    let fresh = fixture.worktree("fresh", None, None)?;
    let clock = clock::install_fake_for_test();
    with_daemon(&fixture.paths, async {
        let database = Database::open_read_only(&fixture.paths)?.context("missing database")?;
        wait_for_health_scan(clock).await?;
        let startup = database.recent_jobs()?;
        assert_eq!(startup.len(), 1);
        assert_eq!(
            startup[0].status,
            JobStatus::Succeeded,
            "{:?}",
            startup[0].error
        );
        let child = database
            .project_by_path(&fresh)?
            .context("missing fresh worktree")?;
        let source_env = database
            .project_env_observed_state(&fixture.source.id)?
            .context("missing source env observation")?;
        assert_eq!(source_env.status, ProjectEnvObservedStatus::Rendered);
        let initial = database.worktree_discovery_observations()?;
        assert_eq!(
            state::testing::query_i64(
                &database,
                &format!(
                    "SELECT count(*) FROM observed_states WHERE instr(message, '{secret}') > 0"
                )
            )?,
            0
        );
        assert_eq!(initial.len(), 1);
        let issues = &initial[0].issues;
        assert_eq!(issues.len(), entries.len());
        for (issue, entry) in issues.iter().zip(&entries) {
            assert_eq!(issue.kind, WorktreeDiscoveryIssueKind::InvalidPvId);
            assert_eq!(&issue.entry_dir, entry);
            assert_eq!(issue.worktree_id, None);
        }
        let data_version = state::testing::query_i64(&database, "PRAGMA data_version")?;

        for _ in 0..3 {
            clock
                .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
                .await?;
        }
        wait_for_health_scan(clock).await?;
        assert_eq!(
            state::testing::query_i64(&database, "PRAGMA data_version")?,
            data_version
        );
        assert_eq!(database.recent_jobs()?.len(), startup.len());
        assert_eq!(database.worktree_discovery_observations()?, initial);

        for (index, entry) in entries.iter().enumerate() {
            // The file watcher tracks gitdir and locked, but not pv-id. These checkouts are gone,
            // so the health scan needs to request reconciliation solely to update diagnostics.
            state::fs::write_sensitive_file(&entry.join("pv-id"), &format!("valid{index}"))?;
            clock
                .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
                .await?;
            let observations = eventually(|| {
                let jobs = database.recent_jobs()?;
                Ok((jobs.len() == startup.len() + index + 1
                    && jobs[0].status == JobStatus::Succeeded)
                    .then(|| database.worktree_discovery_observations())
                    .transpose()?)
            })
            .await?;
            let remaining = entries.len() - index - 1;
            assert_eq!(observations.len(), usize::from(remaining != 0));
            if let [observation] = observations.as_slice() {
                assert_eq!(observation.issues.len(), remaining);
                assert_eq!(observation.issues[0].entry_dir, entries[index + 1]);
            }
            assert_eq!(database.discovered_projects(&fixture.source.id)?.len(), 1);
            assert_eq!(
                database.project_by_path(&fresh)?.map(|project| project.id),
                Some(child.id.clone())
            );
        }

        let log = state::fs::read_to_string(&fixture.paths.daemon_log())?;
        assert!(!log.contains(secret));
        let warnings = log
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|line| line["event"] == "worktree_discovery_skipped")
            .collect::<Vec<_>>();
        assert_eq!(warnings.len(), entries.len());
        for (warning, entry) in warnings.iter().zip(entries) {
            assert_eq!(warning["level"], "warn");
            assert_eq!(warning["path"], entry.as_str());
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn setup_runs_after_own_apply_when_an_unrelated_project_fails() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.worktree(
        "ready",
        None,
        Some("grep -q '^READY=ready$' .env && touch setup-ran"),
    )?;
    // Pre-create the env file so the source's invalid config cannot block discovery during env copying.
    state::fs::write_sensitive_file(&path.join(".env"), "")?;
    state::fs::write_sensitive_file(&fixture.source.config_path, "unknown: invalid\n")?;
    with_daemon(&fixture.paths, async {
        file_exists(&path.join("setup-ran")).await?;
        let job = wait_for_finished_job(&fixture.paths, "job_000001").await?;
        assert_eq!(job.status, JobStatus::Failed);
        let project = Database::open(&fixture.paths)?
            .project_by_path(&path)?
            .context("ready Project missing")?;
        assert!(!project.is_held());
        fixture.wait_for_hooks(1, JobStatus::Succeeded).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn hooks_run_four_at_a_time_in_fifo_order_and_prepared_worktrees_link_once() -> Result<()> {
    let fixture = Fixture::new()?;
    let prepare = format!(
        "test -f .env && printf 'prepare\\n' >> prepare-count && touch started && {}",
        hold_until("release")
    );
    let setup = "grep -q '^READY=ready$' .env && test -f \"$PV_SOURCE_PATH/.env\" && printf 'setup\\n' > setup-done";
    let worktrees = (0..6)
        .map(|index| fixture.worktree(&format!("tree-{index}"), Some(&prepare), Some(setup)))
        .collect::<Result<Vec<_>>>()?;
    with_daemon(&fixture.paths, async {
        let mut jobs = fixture.wait_for_full_pool(&worktrees).await?;
        jobs.sort_by(|first, second| first.id.cmp(&second.id));
        let entries = fixture.source.path.join(".git/worktrees");
        let mut by_scope = BTreeMap::new();
        for path in &worktrees {
            let entry = entries.join(path.file_name().unwrap());
            let id = state::fs::read_to_string(&entry.join("pv-id"))?;
            by_scope.insert(
                format!("worktree:{}:{}", fixture.source.id, id.trim()),
                path,
            );
        }
        let ordered = jobs
            .iter()
            .map(|job| by_scope[&job.scope])
            .collect::<Vec<_>>();
        for (index, path) in ordered.iter().enumerate() {
            assert_eq!(path.join("started").exists(), index < 4, "{path}");
        }
        // An occupied hook pool does not hold jobs.lock or delay an unrelated reconciliation.
        real::timeout(
            Duration::from_secs(10),
            reconcile(&fixture.paths, &format!("project:{}", fixture.source.id)),
        )
        .await??;
        state::fs::write_sensitive_file(&ordered[0].join("release"), "")?;
        file_exists(&ordered[4].join("started")).await?;
        assert!(!ordered[5].join("started").exists());
        for path in &worktrees {
            state::fs::write_sensitive_file(&path.join("release"), "")?;
        }
        for path in &worktrees {
            file_exists(&path.join("setup-done")).await?;
        }
        fixture.wait_for_hooks(12, JobStatus::Succeeded).await?;
        let discovered = fixture.discovered()?;
        let runs = worktrees
            .iter()
            .map(|path| {
                Ok((
                    state::fs::read_to_string(&path.join("prepare-count"))?,
                    state::fs::read_to_string(&path.join("setup-done"))?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let log = fixture.paths.project_hook_log(&discovered[0].id);
        for (path, mode) in [(log.as_path(), 0o600), (log.parent().unwrap(), 0o700)] {
            assert_eq!(
                fs_err::symlink_metadata(path)?.permissions().mode() & 0o777,
                mode,
                "{path}"
            );
        }
        assert_debug_snapshot!((discovered.len(), fixture.hook_jobs()?.len(), runs));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn unapproved_hooks_are_skipped_and_the_worktree_is_still_provisioned() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.worktree("changed", Some("touch prepared"), Some("touch set-up"))?;
    // The branch changed a command after the user approved the originals.
    let config = state::fs::read_to_string(&path.join("pv.yml"))?
        .replace("touch set-up", "touch changed-set-up");
    state::fs::write_sensitive_file(&path.join("pv.yml"), &config)?;
    with_daemon(&fixture.paths, async {
        let skipped = fixture.wait_for_hooks(2, JobStatus::Succeeded).await?;
        // Linking didn't wait, and neither list ran.
        assert_eq!(fixture.discovered()?.len(), 1);
        assert!(!path.join("prepared").exists());
        assert!(!path.join("changed-set-up").exists());
        let mut phases = skipped
            .iter()
            .filter_map(|job| job.summary.as_deref())
            .filter_map(|summary| summary.split_once(" skipped: hook commands aren't approved"))
            .map(|(phase, _)| phase)
            .collect::<Vec<_>>();
        phases.sort_unstable();
        assert_eq!(phases, ["prepare", "setup"]);
        assert_eq!(fixture.hook_failure_count()?, 0);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn failed_prepare_waits_for_restart_and_a_success_clears_its_failure() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.worktree(
        "failed",
        Some("printf 'attempt\\n' >> attempts; test -f \"$PV_SOURCE_PATH/fixed\""),
        Some("touch setup-done"),
    )?;
    with_daemon(&fixture.paths, async {
        fixture.wait_for_hooks(1, JobStatus::Failed).await?;
        reconcile(&fixture.paths, "system").await?;
        assert_eq!(fixture.hook_jobs()?.len(), 1);
        assert!(fixture.discovered()?.is_empty());
        state::fs::write_sensitive_file(&fixture.source.path.join("fixed"), "")?;
        Ok(())
    })
    .await?;
    with_daemon(&fixture.paths, async {
        file_exists(&path.join("setup-done")).await?;
        eventually(|| {
            Ok(fixture
                .hook_jobs()?
                .iter()
                .all(|job| job.status != JobStatus::Running)
                .then_some(()))
        })
        .await?;
        let failures = fixture.hook_failure_count()?;
        assert_debug_snapshot!((
            state::fs::read_to_string(&path.join("attempts"))?,
            fixture.hook_jobs()?.len(),
            failures
        ));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn queued_setup_is_recorded_and_interrupted_startup_keeps_its_log_path() -> Result<()> {
    let fixture = Fixture::new()?;
    let paths = fixture.blocked_setups()?;
    let running = with_daemon(&fixture.paths, fixture.wait_for_full_pool(&paths)).await?;
    let interrupted = fixture.hook_jobs()?;
    assert_eq!(interrupted.len(), running.len());
    assert!(
        interrupted
            .iter()
            .all(|job| job.status == JobStatus::Failed)
    );

    // Recreate the queued row left by an interrupted daemon using its real summary.
    let queued = &running[0];
    let log = fixture.paths.hook_log_for_scope(&queued.scope).unwrap();
    let lost = Database::open(&fixture.paths)?.start_job_with_summary(
        &queued.kind,
        &queued.scope,
        queued.summary.as_deref(),
    )?;
    with_daemon(&fixture.paths, async {
        let job = Database::open(&fixture.paths)?
            .job(&lost.id)?
            .context("lost hook job missing")?;
        assert_eq!(job.status, JobStatus::Failed);
        assert!(job.error.unwrap().contains(log.as_str()));
        reconcile(&fixture.paths, "system").await?;
        assert_eq!(fixture.hook_jobs()?.len(), paths.len() + 1);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn removed_worktree_stops_its_hook_before_removing_the_project_and_logs() -> Result<()> {
    let fixture = Fixture::new()?;
    let setup = format!(
        "printf '%s\\n' \"$$\" > pid.tmp; mv pid.tmp pid; touch started; {}",
        hold_until("release")
    );
    let path = fixture.worktree("removed", Some("printf prepare"), Some(&setup))?;
    with_daemon(&fixture.paths, async {
        file_exists(&path.join("started")).await?;
        let pid = state::fs::read_to_string(&path.join("pid"))?
            .trim()
            .parse()?;
        let project = fixture.discovered()?.remove(0);
        let setup_job = fixture
            .hook_jobs()?
            .into_iter()
            .find(|job| job.scope == format!("project:{}", project.id))
            .context("setup job missing")?;
        state::fs::delete_dir_all(&fixture.source.path.join(".git/worktrees/removed"))?;
        eventually(|| {
            Ok(Database::open(&fixture.paths)?
                .project_by_id(&project.id)?
                .is_none()
                .then_some(()))
        })
        .await?;
        assert!(!process_is_alive(pid)?);
        let job = Database::open(&fixture.paths)?
            .job(&setup_job.id)?
            .context("setup job missing")?;
        assert_eq!(job.status, JobStatus::Failed);
        assert!(!fixture.paths.project_hook_log(&project.id).exists());
        assert!(
            !fixture
                .paths
                .worktree_hook_log(&fixture.source.id, &project.worktree.unwrap().worktree_id)
                .exists()
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn requested_first_reconciliation_runs_daemon_setup_once() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.worktree("terminal", None, Some("printf setup >> setup-count"))?;
    state::fs::write_sensitive_file(
        &fixture.source.path.join(".git/worktrees/terminal/pv-id"),
        "terminal\n",
    )?;
    let input = worktree_input(
        &fixture.source,
        "terminal",
        &path,
        ProjectMode::ResourceOnly,
    );
    // Keep startup from applying this worktree; its first successful apply will follow an explicit request.
    let mut database = Database::open(&fixture.paths)?;
    let initial = database.link_discovered_project(input.clone())?;
    database.unlink_project(&initial.id)?;
    with_daemon(&fixture.paths, async {
        reconcile(&fixture.paths, "system").await?;
        // Insert a discovered Project whose first reconciliation is explicitly requested.
        let project = database.link_discovered_project(input)?;
        reconcile(&fixture.paths, &format!("project:{}", project.id)).await?;
        reconcile(&fixture.paths, &format!("project:{}", project.id)).await?;
        file_exists(&path.join("setup-count")).await?;
        fixture.wait_for_hooks(1, JobStatus::Succeeded).await?;
        assert_eq!(
            state::fs::read_to_string(&path.join("setup-count"))?,
            "setup"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn unlinking_a_source_stops_running_and_queued_hooks_for_its_children() -> Result<()> {
    let fixture = Fixture::new()?;
    let paths = fixture.blocked_setups()?;
    with_daemon(&fixture.paths, async {
        fixture.wait_for_full_pool(&paths).await?;
        let mut database = Database::open(&fixture.paths)?;
        database.unlink_project(&fixture.source.id)?;
        reconcile(&fixture.paths, "system").await?;
        fixture
            .wait_for_hooks(paths.len(), JobStatus::Failed)
            .await?;
        assert!(database.projects()?.is_empty());
        assert_eq!(fixture.hook_failure_count()?, 0);
        assert_eq!(started_count(&paths), 4);
        // The running hooks were stopped before their logs were deleted.
        assert!(state::fs::read_dir_paths(&fixture.paths.logs().join("hooks"))?.is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn unlinking_deletes_only_the_unlinked_projects_hook_logs() -> Result<()> {
    let fixture = Fixture::new()?;
    for name in ["kept", "unlinked"] {
        fixture.worktree(name, Some("printf prepare"), Some("printf setup"))?;
    }
    let logs = fixture.paths.logs().join("hooks");
    let project_logs = |project: &ProjectRecord| {
        let worktree = project.worktree.as_ref().expect("a discovered Project");
        BTreeSet::from([
            fixture.paths.project_hook_log(&project.id),
            fixture
                .paths
                .worktree_hook_log(&worktree.source_project_id, &worktree.worktree_id),
        ])
    };
    with_daemon(&fixture.paths, async {
        fixture.wait_for_hooks(4, JobStatus::Succeeded).await?;
        let mut database = Database::open(&fixture.paths)?;
        let (unlinked, kept): (Vec<_>, Vec<_>) = fixture
            .discovered()?
            .into_iter()
            .partition(|project| project.path.ends_with("unlinked"));
        assert!(project_logs(&unlinked[0]).iter().all(|log| log.is_file()));
        database.unlink_project(&unlinked[0].id)?;
        reconcile(&fixture.paths, "system").await?;
        assert_eq!(
            BTreeSet::from_iter(state::fs::read_dir_paths(&logs)?),
            project_logs(&kept[0])
        );
        database.unlink_project(&fixture.source.id)?;
        reconcile(&fixture.paths, "system").await?;
        assert!(state::fs::read_dir_paths(&logs)?.is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn allocation_cleanup_observes_a_stopped_hook_before_dropping_its_database() -> Result<()> {
    let fixture = Fixture::new()?;
    let release = fixture
        .paths
        .resources()
        .join("postgres/18/releases/18.0-pv1");
    install_postgres_fakes(&release, Persona::Postgres)?;
    let mut database = Database::open(&fixture.paths)?;
    database.record_cleanup_delay(CleanupDelay::Minutes(0))?;
    database.record_managed_resource_track_installed("postgres", "18", "18.0-pv1", &release)?;
    pv_fake::seed_resource_port(&mut database, "postgres", "18", "postgres")?;
    let setup = format!(
        "printf '%s\\n' \"$$\" > pid.tmp; mv pid.tmp pid; touch started; {}",
        hold_until("release-hook")
    );
    let path = fixture.worktree("database", None, Some(&setup))?;
    let config = state::fs::read_to_string(&path.join("pv.yml"))?.replacen(
        "serve: false",
        "serve: true\nroot: .",
        1,
    );
    state::fs::write_sensitive_file(
        &path.join("pv.yml"),
        &format!(
            "{config}postgres:\n  version: '18'\n  allocations:\n    app-db:\n      env:\n        DATABASE_URL: '${{url}}'\n"
        ),
    )?;
    let daemon = start_daemon(&fixture.paths).await?;
    shutdown_after(daemon, &fixture.paths, async {
        file_exists(&path.join("started")).await?;
        let project = database
            .project_by_path(&path)?
            .context("worktree Project missing")?;
        let allocation = database
            .resource_allocations(&project.id, "postgres")?
            .remove(0);
        let database_file = fixture
            .paths
            .resource_data_dir("postgres", "18")
            .join("databases")
            .join(allocation.generated_name);
        assert!(database_file.exists());
        let pid = state::fs::read_to_string(&path.join("pid"))?
            .trim()
            .parse()?;
        let release_validation = fixture.root.join("release-cleanup-gateway");
        let caddy = pv_fake::install_with_settings(
            fixture.caddy.executable(),
            Persona::Caddy,
            FakeSettings {
                validate_hold_until: Some(release_validation.clone()),
                ..FakeSettings::default()
            },
        )?;
        state::fs::delete_dir_all(&fixture.source.path.join(".git/worktrees/database"))?;
        caddy.wait_for_hold(&release_validation).await?;
        // Gateway validation holds the job before allocation cleanup. The backing database
        // still exists, and its migration's process must already be gone.
        assert!(database_file.exists());
        assert!(!process_is_alive(pid)?);
        assert_eq!(database.pending_cleanups()?.len(), 1);
        // Stopping the undemanded track released its assignment. Give cleanup its own port.
        pv_fake::seed_resource_port(&mut database, "postgres", "18", "postgres")?;
        state::fs::write_sensitive_file(&release_validation, "")?;
        eventually(|| {
            Ok((!database_file.exists() && database.pending_cleanups()?.is_empty()).then_some(()))
        })
        .await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn removed_and_ordinary_linked_prepares_clear_running_queued_and_failed_scopes() -> Result<()>
{
    let fixture = Fixture::new()?;
    let failed = [
        fixture.worktree("failed-removed", Some("exit 17"), None)?,
        fixture.worktree("failed-ordinary", Some("exit 17"), None)?,
    ];
    with_daemon(&fixture.paths, async {
        let failed_jobs = fixture.wait_for_hooks(2, JobStatus::Failed).await?;
        let mut active = Vec::new();
        for index in 0..4 {
            active.push(fixture.worktree(
                &format!("active-{index}"),
                Some(&format!(
                    "touch started; {}; touch unexpected-completion",
                    hold_until("release")
                )),
                None,
            )?);
        }
        reconcile(&fixture.paths, "system").await?;
        for path in &active {
            file_exists(&path.join("started")).await?;
        }
        let queued = [
            fixture.worktree("queued-removed", Some("touch unexpected-queued"), None)?,
            fixture.worktree("queued-ordinary", Some("touch unexpected-queued"), None)?,
        ];
        reconcile(&fixture.paths, "system").await?;
        let mut skipped = Vec::new();
        let mut database = Database::open(&fixture.paths)?;
        for (name, path, ordinary) in [
            ("failed-removed", &failed[0], false),
            ("active-0", &active[0], false),
            ("queued-removed", &queued[0], false),
            ("failed-ordinary", &failed[1], true),
            ("active-1", &active[1], true),
            ("queued-ordinary", &queued[1], true),
        ] {
            let entry = fixture.source.path.join(".git/worktrees").join(name);
            let worktree_id = state::fs::read_to_string(&entry.join("pv-id"))?;
            let scope = format!("worktree:{}:{}", fixture.source.id, worktree_id.trim());
            if ordinary {
                database.link_project(resource_only_input(path, None))?;
                skipped.push((scope, "prepare skipped: linked as an ordinary Project"));
            } else {
                state::fs::delete_dir_all(&entry)?;
                skipped.push((scope, "prepare skipped: worktree removed"));
            }
        }
        // The fifth and sixth prepares remain queued behind four held runs.
        for (scope, _summary) in [&skipped[2], &skipped[5]] {
            assert!(database.active_hook_job(scope)?.is_some(), "{scope}");
        }
        assert!(
            queued
                .iter()
                .all(|path| !path.join("unexpected-queued").exists())
        );
        reconcile(&fixture.paths, "system").await?;
        for (scope, summary) in &skipped {
            let job = fixture
                .hook_jobs()?
                .into_iter()
                .find(|job| &job.scope == scope)
                .ok_or_else(|| anyhow!("skipped job missing for {scope}"))?;
            assert_eq!(job.status, JobStatus::Succeeded, "{scope}");
            assert_eq!(job.summary.as_deref(), Some(*summary), "{scope}");
            assert!(database.active_hook_job(scope)?.is_none(), "{scope}");
        }
        for failed_job in &failed_jobs {
            assert_eq!(
                database.job(&failed_job.id)?.map(|job| job.status),
                Some(JobStatus::Failed)
            );
        }
        assert!(database.unresolved_job_failures()?.is_empty());
        for path in &active {
            state::fs::write_sensitive_file(&path.join("release"), "")?;
        }
        for path in &active[2..] {
            eventually(|| Ok(database.project_by_path(path)?.map(|_| ()))).await?;
        }
        reconcile(&fixture.paths, "system").await?;
        assert!(
            active[..2]
                .iter()
                .all(|path| !path.join("unexpected-completion").exists())
        );
        assert!(
            queued
                .iter()
                .all(|path| !path.join("unexpected-queued").exists())
        );
        let cleared = [
            &failed[0], &failed[1], &active[0], &active[1], &queued[0], &queued[1],
        ];
        assert!(
            database
                .discovered_projects(&fixture.source.id)?
                .iter()
                .all(|project| !cleared.contains(&&project.path))
        );
        assert!(database.unresolved_job_failures()?.is_empty());
        Ok(())
    })
    .await
}
