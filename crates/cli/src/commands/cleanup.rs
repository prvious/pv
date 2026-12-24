use std::collections::BTreeMap;

use state::{CleanupDelay, Database, UNLINKED_CLEANUP_DELAY};

use super::pv_paths;
use crate::args::{CleanupDelayArgs, CleanupRunArgs};
use crate::error::{CliError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark};
use crate::prompt;

/// The section title `pv status` and `pv cleanup:run` list pending cleanups under.
pub(super) const WAITING_TITLE: &str = "Waiting for deletion";

pub(super) fn objects(count: usize) -> String {
    format!("{count} object{}", if count == 1 { "" } else { "s" })
}

pub(super) fn delay(args: CleanupDelayArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let delay = match args.period {
        Some(delay) => {
            Database::open(&paths)?.record_cleanup_delay(delay)?;
            delay
        }
        None => super::open_database_for_reading(&paths)?.cleanup_delay()?,
    };
    let output = &mut context.out;
    let worktree_period = match delay {
        CleanupDelay::Never => {
            output.success(
                "PV never deletes the data of removed worktrees or unlinked Projects by itself",
            )?;
            output.hint("delete it now", "pv cleanup:run")?;
            return Ok(());
        }
        CleanupDelay::Minutes(0) => "as soon as the worktree is gone".to_owned(),
        CleanupDelay::Minutes(_) => format!("after {delay}"),
    };
    output.success(format!(
        "PV deletes the data of a removed worktree {worktree_period}"
    ))?;
    output.detail(format!(
        "An unlinked Project keeps its data for {} minutes.",
        UNLINKED_CLEANUP_DELAY.whole_minutes()
    ))?;
    if args.period.is_some() {
        output.detail("This also applies to data that is already waiting.")?;
    }
    Ok(())
}

pub(super) fn run(args: CleanupRunArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let mut database = Database::open(&paths)?;
    let cleanups = database.pending_cleanups()?;
    if cleanups.is_empty() {
        context.out.note("Nothing is waiting for deletion")?;
        return Ok(());
    }

    let mut by_project = BTreeMap::<_, Vec<_>>::new();
    for cleanup in &cleanups {
        by_project
            .entry(cleanup.project_slug.as_str())
            .or_default()
            .push(cleanup);
    }
    context.out.section(WAITING_TITLE)?;
    for (project, cleanups) in by_project {
        context.out.section_row(Mark::Idle, project)?;
        for cleanup in cleanups {
            context.out.section_detail(Line::field(
                &format!("{} {} ", cleanup.resource_name, cleanup.track),
                &cleanup.generated_name,
            ))?;
        }
    }
    if !args.force
        && !prompt::confirm_or(
            context,
            CliError::CleanupRequiresTerminal,
            &format!("Delete {} now?", objects(cleanups.len())),
            false,
        )?
    {
        super::write_cancelled(&mut context.out, "Cleanup")?;
        return Ok(());
    }

    // Only what was listed: more data may have started waiting while the prompt was open.
    let requested = database.request_cleanups(&cleanups)?;
    context
        .out
        .success(format!("Queued {} for deletion", objects(requested)))?;
    context.out.hint("see what is left", "pv status")?;
    super::request_system_reconciliation(&paths, context)
}
