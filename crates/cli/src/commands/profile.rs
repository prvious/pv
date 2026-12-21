mod viewer;

use std::cell::Cell;
use std::collections::HashSet;
use std::io::Read;
use std::process::ExitCode;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use console::truncate_str;
use daemon::profile::{self, Progress, RECORDING_SECONDS, Recording};
use daemon::{DaemonError, block_on};
use platform::clock::{self, Limit};
use protocol::{ProfileAction, ProfileMetrics, ProfileStatus, WebProfile};
use serde::{Serialize, Serializer, ser::SerializeMap as _};
use state::{ProjectRecord, PvPaths, RuntimeLifecycleLock};
use time::{OffsetDateTime, macros::format_description};

use super::{open_database_for_reading, php, pv_paths};
use crate::args::{ProfileArgs, ProfileShowArgs, ProfileStopArgs};
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Output};
use crate::prompt::{self, Choice};

const REFRESH: Limit = Limit::new("refresh profile view", Duration::from_millis(250));

fn invalid(message: impl Into<String>) -> ExecuteError {
    DaemonError::Profile(message.into()).into()
}

fn current(context: &CommandContext<'_>) -> ExecuteResult<(PvPaths, ProjectRecord)> {
    let paths = pv_paths(context.environment)?;
    let database = open_database_for_reading(&paths)?;
    let project = php::resolve_current_project(&database, context.environment)?;
    Ok((paths, project))
}

pub(super) fn start(
    args: ProfileArgs,
    context: &mut CommandContext<'_>,
    admission: Option<RuntimeLifecycleLock>,
) -> ExecuteResult<ExitCode> {
    let metrics = if args.metrics == "all" {
        ProfileMetrics::All
    } else {
        ProfileMetrics::Default
    };
    if let Some((command, arguments)) = args.command.split_first() {
        if command != "php" {
            return Err(invalid(
                "use `pv profile -- php <script> [args…]` to profile a PHP command",
            ));
        }
        return php::shim(
            arguments.to_vec(),
            php::Invocation::Profile(metrics),
            context.environment,
            admission,
        );
    }
    let (paths, project) = current(context)?;
    let settings = WebProfile {
        next: args.next,
        route: args.route,
        metrics,
    };
    settings.filter().map_err(invalid)?;
    arm(&paths, &project.id, settings, admission, args.json, context)?;
    Ok(ExitCode::SUCCESS)
}

fn arm(
    paths: &PvPaths,
    project: &str,
    settings: WebProfile,
    admission: Option<RuntimeLifecycleLock>,
    json: bool,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let status = block_on(profile::control(
        paths,
        project,
        ProfileAction::Start(settings),
    ))?;
    drop(admission);
    let result = profile::find(paths, project, &status.id)
        .map_err(ExecuteError::from)
        .and_then(|recording| present(paths, &recording, json, context));
    // Once admission succeeds, even a failure to open the manifest must
    // attempt to cancel the rule using the ID we received from the daemon.
    if let Err(failure) = &result
        && let Err(stop) = stop_recording(paths, project, &status.id)
    {
        return Err(invalid(format!(
            "{failure}. Could not stop recording {} ({stop})",
            status.id
        )));
    }
    result
}

fn present(
    paths: &PvPaths,
    recording: &Recording,
    json: bool,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let _inspection = recording.inspect(paths)?;
    let settings = recording
        .web()
        .expect("only web recordings have a ready receipt");
    if json {
        context.out.json(&snapshot(paths, recording, false)?)?;
        return Ok(());
    }
    context
        .out
        .success(Line::field("Recording  ", &recording.host))?;
    context
        .out
        .detail(Line::field("ID        ", &recording.id))?;
    context.out.detail(Line::field(
        "Scope     ",
        settings.route.as_deref().unwrap_or("All PHP requests"),
    ))?;
    let limit = match settings.next.map(|next| next.get()) {
        None => String::new(),
        Some(1) => " or 1 matching request".into(),
        Some(count) => format!(" or {count} matching requests"),
    };
    context.out.detail(format!(
        "Duration  {} minutes{limit}",
        RECORDING_SECONDS / 60
    ))?;
    let metrics = match settings.metrics {
        ProfileMetrics::Default => "Wall time, Zend memory",
        ProfileMetrics::All => "All supported metrics and built-in functions",
    };
    context.out.detail(Line::field("Metrics   ", metrics))?;
    context
        .out
        .hint("inspect", &format!("pv profile:show {}", recording.id))?;
    if context.interactive && context.out.surface.decorated {
        context
            .out
            .detail("Waiting for requests. Ctrl-C stops recording.")?;
        block_on(wait(paths, recording, Some(context)))?;
        let result = snapshot(paths, recording, false)?;
        let saved = result.results.reports.len();
        if saved > 0 {
            let noun = if saved == 1 { "profile" } else { "profiles" };
            context.out.success(format!("{saved} {noun} saved"))?;
        } else {
            context.out.note("No profiles saved")?;
        }
        result.diagnose(&mut context.err)?;
    }
    Ok(())
}

fn stop_recording(paths: &PvPaths, project: &str, id: &str) -> ExecuteResult<ProfileStatus> {
    let action = ProfileAction::Stop { id: id.to_owned() };
    Ok(block_on(profile::control(paths, project, action))?)
}

pub(super) fn stop(args: ProfileStopArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let (paths, project) = current(context)?;
    let recording = match args.id {
        Some(id) => profile::find(&paths, &project.id, &id)?,
        None => {
            let mut candidate = None;
            for recording in profile::history(&paths, &project.id)? {
                if recording.web().is_none() {
                    continue;
                }
                match recording.progress(&paths) {
                    Ok(progress) if progress.status.active => {
                        candidate = Some(recording);
                        break;
                    }
                    // An unreadable status cannot prove that the rule ended.
                    Err(_) if candidate.is_none() => candidate = Some(recording),
                    _ => {}
                }
            }
            candidate.ok_or_else(|| invalid("no active web recording in this Project"))?
        }
    };
    let status = stop_recording(&paths, &project.id, &recording.id)?;
    if args.json {
        context.out.json(&status)?;
    } else {
        context
            .out
            .success(Line::field("Stopped recording  ", &recording.id))?;
        context.out.detail(format!(
            "{} requests admitted, {} in flight",
            status.admitted, status.pending
        ))?;
        context.out.hint(
            "inspect",
            &format!("pv profile:show {} --wait", recording.id),
        )?;
    }
    Ok(())
}

async fn wait(
    paths: &PvPaths,
    recording: &Recording,
    mut live: Option<&mut CommandContext<'_>>,
) -> ExecuteResult<()> {
    let mut displayed = HashSet::new();
    let started = clock::now();
    let mut stopped = false;
    loop {
        let progress = recording.progress(paths)?;
        if let Some(context) = live.as_deref_mut()
            && (progress.complete() || displayed.len() < progress.status.admitted as usize)
        {
            for (index, path) in recording.reports(paths)? {
                if !displayed.insert(index) {
                    continue;
                }
                match report_summary(&path) {
                    Ok(summary) => context.out.detail(report_label(&summary))?,
                    Err(error) => context.err.warning(&format!("Report {index}: {error}"))?,
                }
            }
        }
        if progress.complete() {
            return Ok(());
        }
        if clock::elapsed(started) >= Duration::from_secs(2)
            && !recording.tracking(paths)?
            && !recording.progress(paths)?.complete()
        {
            return Err(invalid(
                "PV stopped tracking this recording. Check free disk space and run `pv daemon:restart` to resume",
            ));
        }
        tokio::select! {
            () = clock::sleep(&REFRESH) => {}
            interrupted = tokio::signal::ctrl_c(), if live.is_some() => {
                interrupted?;
                if stopped {
                    return Err(CliError::PromptCancelled.into());
                }
                let action = ProfileAction::Stop { id: recording.id.clone() };
                profile::control(paths, &recording.project_id, action).await?;
                stopped = true;
                if let Some(context) = live.as_deref_mut() {
                    context.err.detail("Finishing in-flight profiles. Ctrl-C again to leave.")?;
                }
            }
        }
    }
}

#[derive(Serialize)]
struct Snapshot {
    #[serde(flatten)]
    progress: Progress,
    complete: bool,
    project: String,
    kind: &'static str,
    started_at_ms: u64,
    expires_at_ms: Option<u64>,
    next: Option<u32>,
    route: Option<String>,
    metrics: ProfileMetrics,
    #[serde(flatten)]
    results: Results,
}

struct Results {
    reports: Vec<Report>,
    failures: Vec<Failure>,
    failed: usize,
    analyze: bool,
}

#[derive(Serialize)]
struct Failure {
    index: u32,
    error: String,
}

#[derive(Serialize)]
struct Report {
    index: u32,
    #[serde(flatten)]
    summary: viewer::Summary,
    #[serde(skip)]
    path: Utf8PathBuf,
}

// Summaries stay cheap. A detailed JSON response decodes and serializes
// one report at a time, then counts trace errors in the same response.
impl Serialize for Results {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let failed = Cell::new(self.failed);
        let mut map = serializer.serialize_map(Some(3))?;
        if self.analyze {
            map.serialize_entry("reports", &Analyses(&self.reports, &failed))?;
        } else {
            map.serialize_entry("reports", &self.reports)?;
        }
        map.serialize_entry("failures", &self.failures)?;
        map.serialize_entry("failed", &failed.get())?;
        map.end()
    }
}

struct Analyses<'a>(&'a [Report], &'a Cell<usize>);

#[derive(Serialize)]
struct Analyzed<'a> {
    #[serde(flatten)]
    report: &'a Report,
    #[serde(skip_serializing_if = "Option::is_none")]
    analysis: Option<viewer::Analysis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Serialize for Analyses<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Self(reports, failed) = self;
        serializer.collect_seq(
            reports
                .iter()
                .map(|report| match viewer::analysis(&report.path) {
                    Ok(analysis) => Analyzed {
                        report,
                        analysis: Some(analysis),
                        error: None,
                    },
                    Err(error) => {
                        failed.set(failed.get() + 1);
                        Analyzed {
                            report,
                            analysis: None,
                            error: Some(error.to_string()),
                        }
                    }
                }),
        )
    }
}

fn report_summary(path: &Utf8Path) -> Result<viewer::Summary, String> {
    if path.extension() != Some("error") {
        return viewer::summary(path).map_err(|error| error.to_string());
    }
    // Only pass through fixed SPX diagnostics. A damaged report may contain
    // private metadata or terminal control sequences.
    let mut message = String::new();
    if let Ok(file) = pv_fs::open_file(path)
        && file.take(64).read_to_string(&mut message).is_ok()
        && matches!(
            message.trim(),
            "SPX call depth exceeded"
                | "SPX trace write failed"
                | "SPX metadata publication failed"
                | "SPX recording interrupted"
        )
    {
        return Err(message.trim().to_owned());
    }
    Err("SPX failed to save this report".to_owned())
}

fn snapshot(paths: &PvPaths, recording: &Recording, analyze: bool) -> ExecuteResult<Snapshot> {
    let mut progress = recording.progress(paths)?;
    let mut reports = Vec::new();
    let mut failures = Vec::new();
    for (index, path) in recording.reports(paths)? {
        match report_summary(&path) {
            Ok(summary) => reports.push(Report {
                index,
                path,
                summary,
            }),
            Err(error) => failures.push(Failure { index, error }),
        }
        progress.status.admitted = progress.status.admitted.max(index);
    }
    let failed = if progress.complete() {
        (progress.status.admitted as usize).saturating_sub(reports.len())
    } else {
        failures.len()
    };
    let web = recording.web();
    Ok(Snapshot {
        complete: progress.complete(),
        progress,
        kind: if web.is_some() { "web" } else { "cli" },
        project: recording.host.clone(),
        started_at_ms: recording.started_at_ms,
        expires_at_ms: web.map(|_| recording.started_at_ms + RECORDING_SECONDS * 1000),
        next: web.and_then(|settings| settings.next.map(|next| next.get())),
        route: web.and_then(|settings| settings.route.clone()),
        metrics: recording.metrics(),
        results: Results {
            failed,
            reports,
            failures,
            analyze,
        },
    })
}

impl Report {
    fn render(&self, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
        match viewer::read(&self.path) {
            Ok(report) => report.render(context),
            Err(error) => Ok(context
                .err
                .warning(&format!("Could not open report #{}: {error}", self.index))?),
        }
    }
}

fn report_label(summary: &viewer::Summary) -> String {
    let name = if summary.method == "CLI" {
        "PHP command".to_owned()
    } else {
        format!("{} {}", summary.method, summary.path)
    };
    format!(
        "{name}  ·  {:.2} ms  ·  {:.2} MiB",
        summary.wall_time_us as f64 / 1000.0,
        summary.memory_at_close_bytes as f64 / 1_048_576.0
    )
}

impl Snapshot {
    fn state(&self) -> &'static str {
        if self.progress.interrupted {
            "interrupted"
        } else if self.progress.status.active {
            "recording"
        } else if !self.progress.complete() {
            "finishing"
        } else if self.results.failed > 0 {
            "failed"
        } else {
            "complete"
        }
    }

    fn diagnose(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        if self.progress.interrupted {
            output.warning("Recording interrupted. Some requests may be missing.")?;
        }
        if self.results.failed > 0 {
            for failure in &self.results.failures {
                output.warning(&format!("#{}  {}", failure.index, failure.error))?;
            }
            output.warning(&format!(
                "{} of {} reserved profiles failed.",
                self.results.failed, self.progress.status.admitted
            ))?;
        }
        Ok(())
    }

    fn date(&self) -> String {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(self.started_at_ms) * 1_000_000)
            .ok()
            .and_then(|time| {
                time.format(format_description!(
                    "[year]-[month]-[day] [hour]:[minute]:[second]"
                ))
                .ok()
            })
            .unwrap_or_default()
    }

    fn scope(&self) -> &str {
        self.route.as_deref().unwrap_or(if self.kind == "web" {
            "PHP requests"
        } else {
            "PHP command"
        })
    }

    fn heading(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        output.section(&format!(
            "{} UTC  ·  {}  ·  {} saved",
            self.date(),
            self.state(),
            self.results.reports.len()
        ))?;
        output.detail(Line::field("Scope  ", self.scope()))?;
        output.detail(Line::field("ID     ", &self.progress.status.id))?;
        Ok(())
    }

    fn choice(&self, width: usize) -> String {
        let label = match &self.results.reports[..] {
            [report] if self.state() == "complete" => report_label(&report.summary),
            reports => format!(
                "{}  ·  {} saved  ·  {}",
                self.state(),
                reports.len(),
                self.scope()
            ),
        };
        let line = format!("{}  ·  {label}", self.date());
        truncate_str(&line, width, "…").into_owned()
    }
}

#[derive(Serialize, Default)]
struct History {
    recordings: Vec<Snapshot>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unavailable: Vec<Unavailable>,
}

#[derive(Serialize)]
struct Unavailable {
    id: String,
    error: &'static str,
}

pub(super) fn show(args: ProfileShowArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let (paths, project) = current(context)?;
    if let Some(id) = &args.id {
        let recording = profile::find(&paths, &project.id, id)?;
        return inspect(&paths, &recording, &args, context);
    }
    let mut history = History::default();
    for session in profile::history(&paths, &project.id)? {
        let result = session
            .inspect(&paths)
            .map_err(ExecuteError::from)
            .and_then(|_guard| snapshot(&paths, &session, false));
        match result {
            Ok(row) => history.recordings.push(row),
            Err(_) => history.unavailable.push(Unavailable {
                id: session.id,
                error: "Cannot read this recording. Run `pv daemon:restart` to recover missing status.",
            }),
        }
    }
    if args.json {
        context.out.json(&history)?;
        return Ok(());
    }
    for entry in &history.unavailable {
        context
            .err
            .warning(&format!("{}  {}", entry.id, entry.error))?;
    }
    let rows = history.recordings;
    if rows.is_empty() {
        if history.unavailable.is_empty() {
            context.out.note("No profiles recorded for this Project")?;
            context.out.hint("record", "pv profile --next 1")?;
        }
        return Ok(());
    }
    context
        .out
        .report_heading("profile:show", Some("Profile history"))?;
    if context.interactive && context.out.surface.decorated {
        let width = context.out.surface.width.saturating_sub(8);
        let labels = rows.iter().map(|row| row.choice(width)).collect::<Vec<_>>();
        let mut choices = labels
            .iter()
            .map(|label| Choice::new(label, ""))
            .collect::<Vec<_>>();
        choices.push(Choice::new("Done", ""));
        let index = prompt::select(context, "Open recording (UTC)", &choices)?;
        if let Some(row) = rows.get(index) {
            let recording = profile::find(&paths, &project.id, &row.progress.status.id)?;
            return inspect(&paths, &recording, &args, context);
        }
    } else {
        for row in &rows {
            row.heading(&mut context.out)?;
            for report in &row.results.reports {
                context.out.detail(report_label(&report.summary))?;
            }
            row.diagnose(&mut context.err)?;
        }
    }
    Ok(())
}

fn inspect(
    paths: &PvPaths,
    recording: &Recording,
    args: &ProfileShowArgs,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let _guard = recording.inspect(paths)?;
    if args.wait {
        block_on(wait(paths, recording, None))?;
    }
    let row = snapshot(paths, recording, args.json)?;
    if args.json {
        context.out.json(&row)?;
        return Ok(());
    }
    row.heading(&mut context.out)?;
    row.diagnose(&mut context.err)?;
    context
        .out
        .detail("Profiled time is an estimate. Memory is measured at shutdown.")?;
    let interactive = context.interactive && context.out.surface.decorated;
    let multiple = row.results.reports.len() > 1;
    let mut labels = Vec::new();
    for report in &row.results.reports {
        let label = report_label(&report.summary);
        let label = format!("#{}  {label}", report.index);
        if !interactive || !multiple {
            context.out.detail(label)?;
            report.render(context)?;
        } else {
            let width = context.out.surface.width.saturating_sub(8);
            labels.push(truncate_str(&label, width, "…").into_owned());
        }
    }
    if !interactive || (!multiple && recording.web().is_none()) {
        return Ok(());
    }

    // A single report opens directly. Once the user leaves a report,
    // accepting the default should finish, never reopen it or arm another run.
    let mut viewed = !multiple;
    loop {
        let mut choices = Vec::new();
        if viewed {
            choices.push(Choice::new("Done", ""));
        }
        if multiple {
            choices.extend(labels.iter().map(|label| Choice::new(label, "")));
        }
        let active = recording.progress(paths)?.status.active;
        if recording.web().is_some() {
            choices.push(if active {
                Choice::new("Stop recording", "Keep in-flight requests")
            } else {
                Choice::new("Record again", "Reuse this route, limit and metrics")
            });
        }
        if !viewed {
            choices.push(Choice::new("Done", ""));
        }
        let choice = prompt::select(context, "Recording", &choices)?;
        let Some(index) = choice.checked_sub(usize::from(viewed)) else {
            break;
        };
        if multiple && let Some(report) = row.results.reports.get(index) {
            report.render(context)?;
            viewed = true;
            continue;
        }
        if let Some(settings) = recording.web()
            && (!multiple || index == row.results.reports.len())
        {
            if active {
                stop_recording(paths, &recording.project_id, &recording.id)?;
                context.out.success("Stopped recording")?;
            } else {
                let admission = RuntimeLifecycleLock::acquire_shared(paths)?;
                arm(
                    paths,
                    &recording.project_id,
                    settings.clone(),
                    Some(admission),
                    false,
                    context,
                )?;
            }
        }
        break;
    }
    Ok(())
}
