use std::process::ExitCode;

use state::{Database, JobStatus};

use super::pv_paths;
use crate::args::JobsArgs;
use crate::environment::Environment;
use crate::error::ExecuteError;
use crate::output::{Line, Mark, Streams, Table};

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

    let output = &mut streams.out;
    if args.json {
        output.json_list("jobs", jobs)?;
        return Ok(ExitCode::SUCCESS);
    }
    if jobs.is_empty() {
        output.note("No recent daemon jobs")?;
        if output.surface.decorated {
            output.hint("start", "pv daemon:enable")?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    output.report_heading("jobs", None)?;
    if output.surface.decorated {
        output.line("")?;
    }
    let mut table = Table::new(&[
        "ID", "Kind", "Scope", "Status", "Started", "Finished", "Summary",
    ]);
    let total = jobs.len();
    let mut running = 0;
    let mut failed = 0;
    for job in jobs {
        let mark = match job.status {
            JobStatus::Running => Mark::Running,
            JobStatus::Succeeded => Mark::Success,
            JobStatus::Failed => Mark::Failure,
        };
        running += usize::from(job.status == JobStatus::Running);
        failed += usize::from(job.status == JobStatus::Failed);
        table.row(vec![
            Line::default().value(job.id),
            Line::from(job.kind),
            Line::from(job.scope),
            Line::marked(mark, job.status.as_str()),
            Line::from(job.started_at),
            Line::from(job.finished_at.unwrap_or_else(|| "-".into())),
            Line::from(job.error.or(job.summary).unwrap_or_else(|| "-".into())),
        ]);
    }
    output.table(table)?;
    if output.surface.decorated {
        output.line("")?;
        output.status(
            if running > 0 {
                Mark::Running
            } else if failed > 0 {
                Mark::Failure
            } else {
                Mark::Success
            },
            format!("{total} jobs · {running} running · {failed} failed"),
        )?;
        output.hint("json", "pv jobs --json")?;
    }

    Ok(ExitCode::SUCCESS)
}
