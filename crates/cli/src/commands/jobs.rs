use std::process::ExitCode;

use serde::Serialize;
use state::{Database, JobRecord, JobStatus};

use super::pv_paths;
use crate::args::JobsArgs;
use crate::environment::Environment;
use crate::error::ExecuteError;
use crate::output::{Line, Mark, Output, Streams, Table};

pub(crate) fn run(
    args: JobsArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let jobs = match Database::open_read_only(&paths)? {
        Some(database) => database.recent_jobs()?,
        None => Vec::new(),
    };

    if args.json {
        streams.out.json(&JobsJson { jobs })?;

        return Ok(ExitCode::SUCCESS);
    }

    write_jobs(&jobs, &mut streams.out)?;

    Ok(ExitCode::SUCCESS)
}

fn write_jobs(jobs: &[JobRecord], output: &mut Output<'_>) -> Result<(), ExecuteError> {
    if jobs.is_empty() {
        output.note("No recent daemon jobs")?;
        if output.surface.decorated {
            output.hint("start", "pv daemon:enable")?;
        }
        return Ok(());
    }

    output.report_heading("jobs", None)?;
    if output.surface.decorated {
        output.line("")?;
    }
    let mut table = Table::new(&[
        "ID", "Kind", "Scope", "Status", "Started", "Finished", "Summary",
    ]);
    for job in jobs {
        let mark = match job.status {
            JobStatus::Running => Mark::Running,
            JobStatus::Succeeded => Mark::Success,
            JobStatus::Failed => Mark::Failure,
        };
        table.row(vec![
            Line::default().value(job.id.as_str()),
            Line::from(job.kind.as_str()),
            Line::from(job.scope.as_str()),
            Line::marked(mark, job.status.as_str()),
            Line::from(job.started_at.as_str()),
            Line::from(job.finished_at.as_deref().unwrap_or("-")),
            Line::from(job_summary(job)),
        ]);
    }
    output.table(&table)?;
    if output.surface.decorated {
        let running = jobs
            .iter()
            .filter(|job| job.status == JobStatus::Running)
            .count();
        let failed = jobs
            .iter()
            .filter(|job| job.status == JobStatus::Failed)
            .count();
        output.line("")?;
        output.status(
            if running > 0 {
                Mark::Running
            } else if failed > 0 {
                Mark::Failure
            } else {
                Mark::Success
            },
            format!("{} jobs · {running} running · {failed} failed", jobs.len()),
        )?;
        output.hint("json", "pv jobs --json")?;
    }

    Ok(())
}

fn job_summary(job: &JobRecord) -> &str {
    job.error
        .as_deref()
        .or(job.summary.as_deref())
        .unwrap_or("-")
}

#[derive(Serialize)]
struct JobsJson {
    jobs: Vec<JobRecord>,
}
