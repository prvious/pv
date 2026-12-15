use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use platform::hooks::{self, HookCommandContext, HookEnvironment, HookError, HookOutput};
use state::{Database, JobStatus, ProjectRecord, PvPaths, RuntimeLifecycleLock};
use tokio_util::sync::CancellationToken;

use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::output::CommandContext;

/// One terminal invocation captures its environment once across prepare and setup.
pub(super) struct LinkHookRun<'a> {
    paths: &'a PvPaths,
    project_path: &'a Utf8Path,
    source_path: Option<Utf8PathBuf>,
    captured: Option<HookEnvironment>,
    runtime: tokio::runtime::Runtime,
    admission: Option<RuntimeLifecycleLock>,
}

impl<'a> LinkHookRun<'a> {
    pub(super) fn new(
        paths: &'a PvPaths,
        project_path: &'a Utf8Path,
        source_path: Option<Utf8PathBuf>,
        admission: Option<RuntimeLifecycleLock>,
    ) -> ExecuteResult<Self> {
        Ok(Self {
            paths,
            project_path,
            source_path,
            captured: None,
            admission,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        })
    }

    /// `pv link` adopts a worktree that discovery linked while prepare ran.
    pub(super) fn set_source_path(&mut self, source_path: Option<Utf8PathBuf>) {
        self.source_path = source_path;
    }

    /// Only the inner result may be recorded. A failure to resume forbids further writes or IPC.
    pub(super) fn run(
        &mut self,
        phase: &'static str,
        commands: &[String],
        context: &mut CommandContext<'_>,
    ) -> ExecuteResult<ExecuteResult<()>> {
        // Release shared admission for the whole hook list, including environment capture.
        let had_admission = self.admission.take().is_some();
        let result = self.runtime.block_on(async {
            let shutdown = CancellationToken::new();
            let operation = async {
                let captured = match self.captured.take() {
                    Some(captured) => captured,
                    None => {
                        hooks::capture_environment(
                            &hooks::login_shell()?,
                            self.paths.home(),
                            self.project_path,
                            &shutdown,
                        )
                        .await?
                    }
                };
                let hook_context = HookCommandContext {
                    paths: self.paths,
                    project_path: self.project_path,
                    source_path: self.source_path.as_deref(),
                    environment: &captured,
                    output: HookOutput::Terminal,
                };
                let result = hooks::run_commands(
                    &hook_context,
                    phase,
                    commands,
                    &shutdown,
                    |announcement| {
                        context.out.line(announcement)?;
                        context.out.writer().flush()
                    },
                )
                .await;
                self.captured = Some(captured);
                result
            };
            tokio::pin!(operation);
            tokio::select! {
                biased;
                interrupt = tokio::signal::ctrl_c() => {
                    shutdown.cancel();
                    let stopped = operation.await;
                    interrupt.map_err(HookError::from)?;
                    stopped.and(Err(HookError::Interrupted))
                }
                result = &mut operation => result,
            }
        });
        let result = result.map_err(|source| ExecuteError::ProjectHook { phase, source });
        if let Err(resume) = self.resume(had_admission) {
            return Err(match result {
                Ok(()) => resume,
                Err(original) => ExecuteError::HookResume {
                    original: Box::new(original),
                    resume: Box::new(resume),
                },
            });
        }
        Ok(result)
    }

    fn resume(&mut self, had_admission: bool) -> ExecuteResult<()> {
        if had_admission {
            self.admission = Some(
                RuntimeLifecycleLock::acquire_shared(self.paths)
                    .map_err(super::coordination_lock_error)?,
            );
        }
        // A concurrent uninstall may have pruned the database opened before running hooks.
        if !state::fs::path_entry_exists(self.paths.db())? {
            return Err(CliError::LinkDatabaseRemoved.into());
        }
        Ok(())
    }

    pub(super) fn wait_for_reconciliation(
        &self,
        job_id: &str,
        context: &mut CommandContext<'_>,
    ) -> ExecuteResult<()> {
        context
            .out
            .line(&format!("Waiting for reconciliation {job_id} before setup"))?;
        context.out.writer().flush()?;
        self.interruptible("setup", wait_for_reconciliation_job(self.paths, job_id))
    }

    pub(super) fn request_reconciliation(
        &self,
        project: &ProjectRecord,
        context: &mut CommandContext<'_>,
        hooks_enabled: bool,
    ) -> ExecuteResult<Option<String>> {
        let request = super::request_project_reconciliation(self.paths, project, context);
        if hooks_enabled {
            self.interruptible("reconciliation", request)
        } else {
            self.runtime.block_on(request)
        }
    }

    fn interruptible<T>(
        &self,
        phase: &'static str,
        operation: impl Future<Output = ExecuteResult<T>>,
    ) -> ExecuteResult<T> {
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                interrupt = tokio::signal::ctrl_c() => {
                    interrupt?;
                    Err(ExecuteError::ProjectHook { phase, source: HookError::Interrupted })
                }
                result = operation => result,
            }
        })
    }
}

async fn wait_for_reconciliation_job(paths: &PvPaths, job_id: &str) -> ExecuteResult<()> {
    let database = Database::open(paths)?;
    loop {
        let job = database
            .job(job_id)?
            .ok_or_else(|| CliError::LinkReconciliationUnknown {
                job_id: job_id.to_string(),
            })?;
        match job.status {
            JobStatus::Running => platform::clock::poll(Duration::from_millis(100)).await,
            JobStatus::Succeeded => return Ok(()),
            JobStatus::Failed => {
                return Err(CliError::LinkReconciliationFailed {
                    job_id: job_id.to_string(),
                    message: job.error.unwrap_or_else(|| "unknown failure".to_string()),
                }
                .into());
            }
        }
    }
}

pub(super) fn finish_run(
    paths: &PvPaths,
    project: &ProjectRecord,
    result: ExecuteResult<()>,
    verified: bool,
) -> ExecuteResult<()> {
    let error = result.as_ref().err().map(ToString::to_string);
    let outcome = match error.as_deref() {
        Some(error) => Err(error),
        None if verified => Ok("Project hooks completed"),
        None => Ok("Prepare hooks completed; setup skipped"),
    };
    let recording = Database::open(paths).and_then(|mut database| {
        database.record_hook_run(&format!("project:{}", project.id), outcome, verified)
    });
    match (recording, result) {
        (Ok(_), result) => result,
        (Err(recording), Ok(())) => Err(recording.into()),
        (Err(recording), Err(original)) => Err(ExecuteError::HookOutcomeRecording {
            original: Box::new(original),
            recording,
        }),
    }
}
