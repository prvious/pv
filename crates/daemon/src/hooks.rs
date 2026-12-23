//! Daemon hook runs have their own FIFO and never enter the reconciliation queue.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard};

use camino::{Utf8Path, Utf8PathBuf};
use config::ProjectHooks;
use platform::hooks::{self, HookCommandContext, HookError, HookOutput};
use state::{Database, JobDiagnosticSubject, ProjectRecord, PvPaths};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::reconciliation::ReconciliationDebouncer;
use crate::{DaemonError, Result};
use crate::{structured_log, worktrees};

const CONCURRENCY: usize = 4;

pub(crate) struct DaemonHooks {
    paths: PvPaths,
    state: Mutex<HookState>,
    changed: Notify,
    shutdown: CancellationToken,
}

#[derive(Default)]
struct HookState {
    queued: VecDeque<HookRun>,
    active: BTreeMap<String, Arc<HookRun>>,
    prepares: BTreeMap<String, PrepareState>,
    /// The worktree discovery changes that failed in the last discovery run.
    failed_worktree_changes: worktrees::FailedChanges,
}

struct PrepareState {
    path: Utf8PathBuf,
    source_project_id: String,
    worktree_id: String,
    outcome: PrepareOutcome,
}

#[derive(Clone, Copy, PartialEq)]
enum PrepareOutcome {
    Pending,
    Prepared,
    Failed,
}

struct HookRun {
    cancellation: CancellationToken,
    job_id: String,
    scope: String,
    /// Both phases must still be approved when this run leaves the queue.
    hooks: ProjectHooks,
    project_path: Utf8PathBuf,
    source_path: Utf8PathBuf,
    log: Utf8PathBuf,
    project_id: Option<String>,
    worktree_id: String,
    source_project_id: String,
}

impl HookRun {
    fn phase(&self) -> &'static str {
        if self.project_id.is_some() {
            "setup"
        } else {
            "prepare"
        }
    }
}

impl DaemonHooks {
    pub(crate) fn new(paths: PvPaths) -> Arc<Self> {
        Arc::new(Self {
            paths,
            state: Mutex::default(),
            changed: Notify::new(),
            shutdown: CancellationToken::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, HookState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn prepare_is_blocked(&self, source: &str, worktree: &str) -> bool {
        self.state()
            .prepares
            .get(&worktree_scope(source, worktree))
            .is_some_and(|prepare| prepare.outcome != PrepareOutcome::Prepared)
    }

    pub(crate) fn is_prepared(&self, source: &str, worktree: &str) -> bool {
        self.state()
            .prepares
            .get(&worktree_scope(source, worktree))
            .is_some_and(|prepare| prepare.outcome == PrepareOutcome::Prepared)
    }

    pub(crate) fn forget_prepare(&self, source: &str, worktree: &str) {
        self.state()
            .prepares
            .remove(&worktree_scope(source, worktree));
    }

    pub(crate) fn remember_failed_worktree_changes(&self, failed: worktrees::FailedChanges) {
        self.state().failed_worktree_changes = failed;
    }

    /// Whether `change` failed in the last discovery run and nothing it depends on has changed.
    pub(crate) fn worktree_change_failed(&self, change: &worktrees::WorktreeChange) -> bool {
        let config = worktrees::change_config(change);
        self.state().failed_worktree_changes.get(change) == Some(&config)
    }

    pub(crate) fn queue_prepare(
        &self,
        source_project_id: &str,
        worktree_id: &str,
        project_path: &Utf8Path,
        hooks: ProjectHooks,
    ) -> Result<()> {
        let mut database = Database::open(&self.paths)?;
        let source = database.require_project(source_project_id)?;
        let scope = worktree_scope(source_project_id, worktree_id);
        let mut state = self.state();
        if state.prepares.contains_key(&scope)
            || state.active.contains_key(&scope)
            || state.queued.iter().any(|run| run.scope == scope)
        {
            return Ok(());
        }
        let log = self.paths.worktree_hook_log(source_project_id, worktree_id);
        let job = database.start_job_with_summary(
            "hooks",
            &scope,
            Some(&format!("prepare hooks queued (log: {log})")),
        )?;
        state.prepares.insert(
            scope.clone(),
            PrepareState {
                path: project_path.to_owned(),
                source_project_id: source_project_id.to_owned(),
                worktree_id: worktree_id.to_owned(),
                outcome: PrepareOutcome::Pending,
            },
        );
        let run = HookRun {
            cancellation: self.shutdown.child_token(),
            job_id: job.id,
            scope,
            hooks,
            project_path: project_path.to_owned(),
            source_path: source.path,
            log,
            project_id: None,
            worktree_id: worktree_id.to_owned(),
            source_project_id: source_project_id.to_owned(),
        };
        self.enqueue(&mut state, run);
        Ok(())
    }

    pub(crate) fn queue_setup(
        &self,
        project_id: &str,
        job_id: String,
        hooks: ProjectHooks,
    ) -> Result<()> {
        let mut database = Database::open(&self.paths)?;
        let log = self.paths.project_hook_log(project_id);
        if let Some(project) = database.project_by_id(project_id)?
            && let Some(worktree) = project.worktree
            && let Some(source) = database.project_by_id(&worktree.source_project_id)?
        {
            let run = HookRun {
                cancellation: self.shutdown.child_token(),
                job_id,
                scope: format!("project:{project_id}"),
                hooks,
                project_path: project.path,
                source_path: source.path,
                log,
                project_id: Some(project.id),
                worktree_id: worktree.worktree_id,
                source_project_id: worktree.source_project_id,
            };
            self.enqueue(&mut self.state(), run);
        } else {
            database.fail_job(
                &job_id,
                &format!("setup interrupted before execution (log: {log})"),
            )?;
        }
        Ok(())
    }

    fn enqueue(&self, state: &mut HookState, run: HookRun) {
        if self.shutdown.is_cancelled() {
            self.record_outcome(&run, &Err(HookError::Interrupted));
        } else {
            state.queued.push_back(run);
        }
        self.changed.notify_one();
    }

    /// Waits for obsolete runs to finish or report cleanup failure before allocation cleanup.
    pub(crate) async fn stop_obsolete(&self) -> Result<()> {
        loop {
            let notified = self.changed.notified();
            let pending = self.cancel_obsolete()?;
            if !pending {
                return Ok(());
            }
            notified.await;
        }
    }

    /// Deletes the logs of Projects the user unlinked, whose hooks [`Self::stop_obsolete`] has
    /// stopped by now.
    pub(crate) fn delete_unlinked_logs(&self) -> Result<()> {
        // A hook starts its log only once its Project or source is linked. Listing the logs first
        // means a Project linked meanwhile can't look unlinked.
        let logs = state::fs::read_dir_paths(&self.paths.logs().join("hooks"))?;
        let database = Database::open(&self.paths)?;
        let opt_outs = database.worktree_opt_outs()?;
        for log in logs {
            let scope = log.file_stem().unwrap_or_default().replace('-', ":");
            if self.paths.hook_log_for_scope(&scope).as_ref() != Some(&log) {
                continue;
            }
            let linked = match scope.split(':').collect::<Vec<_>>()[..] {
                ["worktree", source, worktree] => {
                    database.project_by_id(source)?.is_some()
                        && !opt_outs
                            .get(source)
                            .is_some_and(|worktrees| worktrees.contains(worktree))
                }
                [_, project] => database.project_by_id(project)?.is_some(),
                _ => true,
            };
            if !linked {
                delete_log(&log)?;
            }
        }
        Ok(())
    }

    fn cancel_obsolete(&self) -> Result<bool> {
        let mut state = self.state();
        if state.queued.is_empty() && state.active.is_empty() && state.prepares.is_empty() {
            return Ok(false);
        }
        let mut database = Database::open(&self.paths)?;
        let mut registrations = worktrees::Registrations::default();
        let mut obsolete = Vec::new();
        for (scope, prepare) in &state.prepares {
            let source = database.project_by_id(&prepare.source_project_id)?;
            let summary = if database.project_by_path(&prepare.path)?.is_some() {
                Some("prepare skipped: linked as an ordinary Project")
            } else if self
                .registered_path(
                    &mut registrations,
                    source,
                    &prepare.path,
                    &prepare.worktree_id,
                    scope,
                )
                .is_none()
            {
                Some("prepare skipped: worktree removed")
            } else {
                None
            };
            if let Some(summary) = summary {
                obsolete.push((scope.clone(), summary));
            }
        }
        for (scope, summary) in obsolete {
            self.discard_prepare(&mut state, &mut database, &scope, summary)?;
        }
        let mut obsolete = Vec::new();
        for run in state
            .queued
            .iter()
            .chain(state.active.values().map(Arc::as_ref))
        {
            // Stop a removed worktree's setup at the first barrier, before discovery removes it.
            if let Some(project_id) = &run.project_id {
                let source = database.project_by_id(&run.source_project_id)?;
                if database.project_by_id(project_id)?.is_none()
                    || self
                        .registered_path(
                            &mut registrations,
                            source,
                            &run.project_path,
                            &run.worktree_id,
                            &run.scope,
                        )
                        .is_none()
                {
                    obsolete.push(run.scope.clone());
                }
            }
        }
        for scope in obsolete {
            if let Some(active) = state.active.get(&scope) {
                active.cancellation.cancel();
            } else if let Some(index) = state.queued.iter().position(|run| run.scope == scope)
                && let Some(run) = state.queued.remove(index)
            {
                self.record_outcome(&run, &Err(HookError::Interrupted));
            }
        }
        Ok(state
            .active
            .values()
            .any(|active| active.cancellation.is_cancelled()))
    }

    fn discard_prepare(
        &self,
        state: &mut HookState,
        database: &mut Database,
        scope: &str,
        summary: &str,
    ) -> Result<()> {
        let Some(prepare) = state.prepares.get(scope) else {
            return Ok(());
        };
        let active = state.active.get(scope);
        if let Some(active) = active {
            active.cancellation.cancel();
        }
        if let Some(job) = database.active_hook_job(scope)? {
            database.finish_job(&job.id, Ok(summary), &[JobDiagnosticSubject::hooks(scope)])?;
        } else if prepare.outcome == PrepareOutcome::Failed {
            database.record_hook_run(scope, Ok(summary), true)?;
        }
        state.prepares.remove(scope);
        state.queued.retain(|run| run.scope != scope);
        if active.is_none()
            && let Some(log) = self.paths.hook_log_for_scope(scope)
        {
            delete_log(&log)?;
        }
        Ok(())
    }

    fn ready_to_run(&self, run: &mut HookRun) -> Result<bool> {
        let mut database = Database::open(&self.paths)?;
        let current = if let Some(project_id) = &run.project_id {
            database
                .project_by_id(project_id)?
                .map(|project| project.path)
        } else {
            self.registered_path(
                &mut worktrees::Registrations::default(),
                database.project_by_id(&run.source_project_id)?,
                &run.project_path,
                &run.worktree_id,
                &run.scope,
            )
        };
        let summary = if let Some(path) = current {
            run.project_path = path;
            if run.project_id.is_some() || database.project_by_path(&run.project_path)?.is_none() {
                if hooks_approved(&database, &run.project_path, &run.hooks)? {
                    return Ok(true);
                }
                // A setup's commands come from the config applied at first success, which can
                // differ from what discovery checked. Discovery links a skipped prepare's worktree.
                database.complete_job(
                    &run.job_id,
                    &format!(
                        "{} skipped: hook commands aren't approved; run `pv hooks:trust` in {} to review them",
                        run.phase(), run.project_path
                    ),
                )?;
                self.state().prepares.remove(&run.scope);
                return Ok(false);
            }
            "prepare skipped: linked as an ordinary Project"
        } else {
            "prepare skipped: worktree removed"
        };
        if run.project_id.is_none() {
            self.discard_prepare(&mut self.state(), &mut database, &run.scope, summary)?;
        } else {
            self.record_outcome(run, &Err(HookError::Interrupted));
        }
        Ok(false)
    }

    fn registered_path(
        &self,
        registrations: &mut worktrees::Registrations,
        source: Option<ProjectRecord>,
        path: &Utf8Path,
        worktree_id: &str,
        scope: &str,
    ) -> Option<Utf8PathBuf> {
        match registrations.registered_path(source?.path, path, worktree_id) {
            Ok(registered) => registered,
            Err(error) => {
                // An unreadable Git entry is not evidence of removal. Discovery skips new
                // removal decisions for the same source until it can read the entry.
                structured_log::worktree_discovery_failed(&self.paths, scope, &error.to_string());
                Some(path.to_owned())
            }
        }
    }

    pub(crate) fn start(
        self: Arc<Self>,
        debouncer: Arc<ReconciliationDebouncer>,
    ) -> (DropGuard, JoinHandle<()>) {
        (
            self.shutdown.clone().drop_guard(),
            tokio::spawn(self.run(debouncer)),
        )
    }

    async fn run(self: Arc<Self>, debouncer: Arc<ReconciliationDebouncer>) {
        let mut tasks = JoinSet::new();
        loop {
            while tasks.len() < CONCURRENCY && !self.shutdown.is_cancelled() {
                let Some(mut run) = self.state().queued.pop_front() else {
                    break;
                };
                match self.ready_to_run(&mut run) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        self.complete(
                            &run,
                            &Err(HookError::Io(io::Error::other(error.to_string()))),
                        );
                        continue;
                    }
                }
                let run = Arc::new(run);
                self.state().active.insert(run.scope.clone(), run.clone());
                let hooks = self.clone();
                tasks.spawn(async move {
                    let outcome = execute(&hooks.paths, &run).await;
                    (run, outcome)
                });
            }
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => break,
                Some(joined) = tasks.join_next() => match joined {
                    Ok((run, outcome)) => {
                        self.complete(&run, &outcome);
                        if outcome.is_ok() && run.project_id.is_none() && self.is_prepared(&run.source_project_id, &run.worktree_id) {
                            debouncer.request(crate::ReconciliationScope::System);
                        }
                    }
                    Err(error) => structured_log::job_abandonment_failed(&self.paths, "unknown", "hooks", &error.to_string()),
                },
                _ = self.changed.notified() => {}
            }
        }
        let queued = mem::take(&mut self.state().queued);
        for run in queued {
            self.record_outcome(&run, &Err(HookError::Interrupted));
        }
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((run, outcome)) => self.complete(&run, &outcome),
                Err(error) => structured_log::job_abandonment_failed(
                    &self.paths,
                    "unknown",
                    "hooks",
                    &error.to_string(),
                ),
            }
        }
        self.state().active.clear();
        self.changed.notify_waiters();
    }

    fn complete(&self, run: &HookRun, outcome: &std::result::Result<(), HookError>) {
        let mut state = self.state();
        state.active.remove(&run.scope);
        self.changed.notify_waiters();
        if run.project_id.is_none() {
            let Some(prepare) = state.prepares.get_mut(&run.scope) else {
                // Its subject is gone. Keep the successful skip even if cleanup failed.
                if let Err(error @ (HookError::Cleanup { .. } | HookError::CleanupFailed(_))) =
                    outcome
                {
                    structured_log::job_failed(
                        &self.paths,
                        &run.job_id,
                        "hooks",
                        &run.scope,
                        &error.to_string(),
                    );
                }
                if let Err(error) = delete_log(&run.log) {
                    structured_log::cleanup_failed(&self.paths, &error.to_string());
                }
                return;
            };
            prepare.outcome = if outcome.is_ok() {
                PrepareOutcome::Prepared
            } else {
                PrepareOutcome::Failed
            };
        }
        self.record_outcome(run, outcome);
    }

    fn record_outcome(&self, run: &HookRun, outcome: &std::result::Result<(), HookError>) {
        let message = match outcome {
            Ok(()) => format!("{} hooks completed (log: {})", run.phase(), run.log),
            Err(error) => {
                let retry = if run.project_id.is_none() {
                    "; fix the cause and run `pv daemon:restart`"
                } else {
                    ""
                };
                format!("{}: {error} (log: {}){retry}", run.phase(), run.log)
            }
        };
        let result = if outcome.is_ok() {
            Ok(message.as_str())
        } else {
            // Retain the command failure even if the database cannot persist its outcome.
            structured_log::job_failed(&self.paths, &run.job_id, "hooks", &run.scope, &message);
            Err(message.as_str())
        };
        let recording = Database::open(&self.paths).and_then(|mut database| {
            database.finish_job(
                &run.job_id,
                result,
                &[JobDiagnosticSubject::hooks(&run.scope)],
            )
        });
        if result.is_ok() || recording.is_err() {
            structured_log::job_finished(
                &self.paths,
                &run.job_id,
                "hooks",
                &run.scope,
                result,
                recording.as_ref().err(),
            );
        }
    }
}

/// Hooks run only when every one of their commands is approved for the Project's folder.
pub(crate) fn hooks_approved(
    database: &Database,
    project_path: &Utf8Path,
    hooks: &ProjectHooks,
) -> Result<bool> {
    let folder = state::hook_approval_folder(project_path);

    Ok(database
        .unapproved_hook_commands(&folder, hooks.commands())?
        .is_empty())
}

fn worktree_scope(source: &str, worktree: &str) -> String {
    format!("worktree:{source}:{worktree}")
}

async fn execute(paths: &PvPaths, run: &HookRun) -> std::result::Result<(), HookError> {
    structured_log::job_started(paths, &run.job_id, "hooks", &run.scope);
    // Create/truncate the log even if environment capture fails before the first command.
    state::fs::write_sensitive_file(&run.log, "")?;
    let environment = hooks::capture_environment(
        &hooks::login_shell()?,
        paths.home(),
        &run.project_path,
        &run.cancellation,
    )
    .await?;
    hooks::run_commands(
        &HookCommandContext {
            paths,
            project_path: &run.project_path,
            source_path: Some(&run.source_path),
            environment: &environment,
            output: HookOutput::Log(&run.log),
        },
        run.phase(),
        if run.project_id.is_some() {
            &run.hooks.setup
        } else {
            &run.hooks.prepare
        },
        &run.cancellation,
        |_announcement| Ok(()),
    )
    .await
}

pub(crate) fn delete_log(path: &Utf8Path) -> Result<()> {
    state::fs::remove_file_if_exists(path).map_err(DaemonError::from)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {

    use std::time::Duration;

    use anyhow::{Context, Result};
    use camino_tempfile::tempdir;
    use pv_fake::register_worktree;
    use state::testing::{resource_only_input, worktree_input};
    use state::{Database, JobStatus, ProjectMode, PvPaths};

    use super::DaemonHooks;
    use crate::managed_resources::RuntimeCatalog;
    use crate::project_env::{ProjectApplyStage, SystemDemand, apply_project_env};
    use crate::reconciliation::ReconciliationDebouncer;
    use crate::test_host::poll_until;

    #[tokio::test]
    async fn setup_uses_applied_commands_after_the_config_disappears() -> Result<()> {
        let directory = tempdir()?;
        let paths = PvPaths::for_home(directory.path().join("home"));
        let source_path = directory.path().join("source");
        let project_path = directory.path().join("worktree");
        let entry = register_worktree(&source_path, "fixture", &project_path)?;
        state::fs::write_sensitive_file(&source_path.join("pv.yml"), "serve: false\n")?;
        state::fs::write_sensitive_file(&entry.join("pv-id"), "fixtureid")?;
        let config_path = project_path.join("pv.yml");
        state::fs::write_sensitive_file(
            &config_path,
            "serve: false\nhooks:\n  setup:\n    - touch setup-ran\n",
        )?;
        let mut database = Database::open(&paths)?;
        database.approve_hook_commands(
            &state::hook_approval_folder(&project_path),
            &["touch setup-ran".to_owned()],
        )?;
        let source = database
            .link_project(resource_only_input(&source_path, None))?
            .project;
        let input = worktree_input(
            &source,
            "fixtureid",
            &project_path,
            ProjectMode::ResourceOnly,
        );
        let project = database.link_discovered_project(input)?;
        let hooks = DaemonHooks::new(paths.clone());
        apply_project_env(
            &paths,
            &mut database,
            &project.id,
            &RuntimeCatalog::production()?,
            &SystemDemand::default(),
            ProjectApplyStage::CompleteStagedApply(Some(&hooks)),
        )
        .await?;
        state::fs::remove_file(&config_path)?;
        let queued = database
            .active_hook_job(&format!("project:{}", project.id))?
            .context("setup was not queued")?;
        let (debouncer, _scopes) = ReconciliationDebouncer::channel();
        let (shutdown, task) = hooks.start(debouncer);
        let completed = poll_until(
            Duration::from_secs(10),
            Duration::from_millis(10),
            async || {
                Ok(database
                    .job(&queued.id)?
                    .filter(|job| job.status != JobStatus::Running))
            },
        )
        .await;
        drop(shutdown);
        task.await?;
        let completed = completed?;
        anyhow::ensure!(
            completed.status == JobStatus::Succeeded,
            "setup failed: {:?}",
            completed.error
        );
        assert!(state::fs::path_entry_exists(
            &project_path.join("setup-ran")
        )?);
        Ok(())
    }
}
