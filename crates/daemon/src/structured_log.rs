use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
#[cfg(unix)]
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(unix)]
use camino::Utf8PathBuf;
use platform::clock;
use serde_json::{Map, Value};
use state::{PvPaths, WorktreeDiscoveryIssue, WorktreeDiscoveryIssueKind};
use tokio::sync::watch;

use crate::DaemonError;
#[cfg(unix)]
use crate::monitor::rotation;

#[cfg(unix)]
#[expect(
    clippy::disallowed_types,
    reason = "the daemon log retains its open file for appends and rotation"
)]
struct DaemonLog {
    path: Utf8PathBuf,
    file: std::fs::File,
    identity: (u64, u64),
    bytes: u64,
}

#[cfg(unix)]
impl DaemonLog {
    fn open(path: Utf8PathBuf) -> Result<Self, DaemonError> {
        let file = state::fs::open_private_log_file(&path)?;
        let metadata = file.metadata()?;
        Ok(Self {
            path,
            file,
            identity: (metadata.dev(), metadata.ino()),
            bytes: metadata.len(),
        })
    }
}

#[cfg(unix)]
static DAEMON_LOG: Mutex<Option<DaemonLog>> = Mutex::new(None);

#[derive(Clone, Debug)]
pub(crate) struct ReconciliationPhaseLog {
    paths: PvPaths,
    job_id: String,
    kind: String,
    scope: String,
    progress: Option<watch::Sender<Vec<ReconciliationPhase>>>,
}

#[derive(Clone, Copy)]
pub(crate) enum PhaseOutcome {
    Succeeded,
    Failed,
    Skipped,
    Fallback,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReconciliationPhase {
    Queue,
    DemandDiscovery,
    Manifest,
    Download,
    Install,
    ProjectApply,
    Resources,
    Workers,
    Gateway,
    Finalization,
}

pub(crate) struct PhaseTimer {
    log: ReconciliationPhaseLog,
    phase: ReconciliationPhase,
    subject: String,
    started_at: Instant,
    finished: bool,
}

impl ReconciliationPhaseLog {
    pub(crate) fn new(paths: &PvPaths, job_id: &str, kind: &str, scope: &str) -> Self {
        Self {
            paths: paths.clone(),
            job_id: job_id.to_owned(),
            kind: kind.to_owned(),
            scope: scope.to_owned(),
            progress: None,
        }
    }

    pub(crate) fn with_progress(
        mut self,
        progress: Option<watch::Sender<Vec<ReconciliationPhase>>>,
    ) -> Self {
        self.progress = progress;
        self
    }

    pub(crate) fn start(
        &self,
        phase: ReconciliationPhase,
        subject: impl Into<String>,
    ) -> PhaseTimer {
        self.report_progress(phase);
        PhaseTimer {
            log: self.clone(),
            phase,
            subject: subject.into(),
            started_at: clock::now(),
            finished: false,
        }
    }

    /// Reports that the artifact manifest could not be refreshed and the cached copy was used.
    /// This is an ordinary structured record, not a phase: the work it describes is already
    /// timed by the phase that owns it.
    pub(crate) fn artifact_manifest_fallback(&self, reason: &str) {
        append_best_effort(
            &self.paths,
            "warn",
            "reconciliation",
            "artifact_manifest_fallback",
            "artifact manifest fell back to the cached copy",
            &[
                ("job_id", &self.job_id),
                ("scope", &self.scope),
                ("manifest_source", "cached"),
                ("fallback_reason", reason),
            ],
        );
    }

    pub(crate) fn artifact_manifest_warning(&self, warning: &str) {
        artifact_manifest_warning(&self.paths, warning);
    }

    pub(crate) fn completed(
        &self,
        phase: ReconciliationPhase,
        subject: &str,
        outcome: PhaseOutcome,
        elapsed: Duration,
        counts: &[(&str, u64)],
    ) {
        self.completed_with_fields(phase, subject, outcome, elapsed, counts, &[]);
    }

    pub(crate) fn completed_with_fields(
        &self,
        phase: ReconciliationPhase,
        subject: &str,
        outcome: PhaseOutcome,
        elapsed: Duration,
        counts: &[(&str, u64)],
        fields: &[(&str, &str)],
    ) {
        if let Err(error) = append_phase(self, phase, subject, outcome, elapsed, counts, fields) {
            let mut standard_error = io::stderr().lock();
            let _fallback_result = writeln!(
                standard_error,
                "PV job phase log failed: job_id={} kind={} phase={} subject={subject}: {error}",
                self.job_id,
                self.kind,
                phase.as_str(),
            );
        }
    }

    pub(crate) fn report_progress(&self, phase: ReconciliationPhase) {
        if phase == ReconciliationPhase::Queue {
            return;
        }
        let Some(progress) = &self.progress else {
            return;
        };
        let _changed = progress.send_if_modified(|phases| {
            if phases.last().copied() == Some(phase) {
                return false;
            }
            phases.push(phase);

            true
        });
    }
}

impl PhaseOutcome {
    pub(crate) fn from_succeeded(succeeded: bool) -> Self {
        if succeeded {
            Self::Succeeded
        } else {
            Self::Failed
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Fallback => "fallback",
        }
    }
}

impl ReconciliationPhase {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::DemandDiscovery => "demand_discovery",
            Self::Manifest => "manifest",
            Self::Download => "download",
            Self::Install => "install",
            Self::ProjectApply => "project_apply",
            Self::Resources => "resources",
            Self::Workers => "workers",
            Self::Gateway => "gateway",
            Self::Finalization => "finalization",
        }
    }
}

impl PhaseTimer {
    pub(crate) fn finish(mut self, outcome: PhaseOutcome, counts: &[(&str, u64)]) {
        self.finished = true;
        self.log.completed(
            self.phase,
            &self.subject,
            outcome,
            clock::elapsed(self.started_at),
            counts,
        );
    }
}

impl Drop for PhaseTimer {
    fn drop(&mut self) {
        if self.finished {
            return;
        }

        self.log.completed(
            self.phase,
            &self.subject,
            PhaseOutcome::Failed,
            clock::elapsed(self.started_at),
            &[],
        );
    }
}

pub(crate) fn artifact_manifest_warning(paths: &PvPaths, warning: &str) {
    append_best_effort(
        paths,
        "warn",
        "resources",
        "artifact_manifest_warning",
        warning,
        &[],
    );
}

pub(crate) fn daemon_started(paths: &PvPaths) {
    append_best_effort(
        paths,
        "info",
        "daemon",
        "daemon_started",
        "daemon started",
        &[],
    );
}

pub(crate) fn daemon_stopped(paths: &PvPaths) {
    append_best_effort(
        paths,
        "info",
        "daemon",
        "daemon_stopped",
        "daemon stopped",
        &[],
    );
}

pub(crate) fn job_started(paths: &PvPaths, job_id: &str, kind: &str, scope: &str) {
    append_best_effort(
        paths,
        "info",
        "reconciliation",
        "job_started",
        "job started",
        &[("job_id", job_id), ("kind", kind), ("scope", scope)],
    );
}

pub(crate) fn job_completed(paths: &PvPaths, job_id: &str, kind: &str, scope: &str, summary: &str) {
    append_best_effort(
        paths,
        "info",
        "reconciliation",
        "job_completed",
        summary,
        &[
            ("job_id", job_id),
            ("kind", kind),
            ("scope", scope),
            ("summary", summary),
        ],
    );
}

pub(crate) fn job_failed(paths: &PvPaths, job_id: &str, kind: &str, scope: &str, error: &str) {
    append_best_effort(
        paths,
        "error",
        "reconciliation",
        "job_failed",
        error,
        &[
            ("job_id", job_id),
            ("kind", kind),
            ("scope", scope),
            ("error", error),
        ],
    );
}

pub(crate) fn job_failure_recording_failed(
    paths: &PvPaths,
    job_id: &str,
    kind: &str,
    scope: &str,
    error: &str,
    recording_error: &str,
) {
    let result = append(
        paths,
        "error",
        "reconciliation",
        "job_failure_recording_failed",
        "failed to persist job failure",
        &[
            ("job_id", job_id),
            ("kind", kind),
            ("scope", scope),
            ("error", error),
            ("recording_error", recording_error),
        ],
    );
    if let Err(log_error) = result {
        let mut standard_error = io::stderr().lock();
        let _fallback_result = writeln!(
            standard_error,
            "PV {kind} job {job_id} failed with {error}; additionally failed to persist the failure with {recording_error} and to write the daemon log with {log_error}"
        );
    }
}

pub(crate) fn job_completion_recording_failed(
    paths: &PvPaths,
    job_id: &str,
    kind: &str,
    scope: &str,
    summary: &str,
    recording_error: &str,
) {
    let result = append(
        paths,
        "error",
        "reconciliation",
        "job_completion_recording_failed",
        "failed to persist job completion",
        &[
            ("job_id", job_id),
            ("kind", kind),
            ("scope", scope),
            ("summary", summary),
            ("recording_error", recording_error),
        ],
    );
    if let Err(log_error) = result {
        let mut standard_error = io::stderr().lock();
        let _fallback_result = writeln!(
            standard_error,
            "PV {kind} job {job_id} completed with {summary}; failed to persist the completion with {recording_error} and to write the daemon log with {log_error}"
        );
    }
}

pub(crate) fn job_abandonment_failed(paths: &PvPaths, job_id: &str, kind: &str, error: &str) {
    let result = append(
        paths,
        "error",
        "reconciliation",
        "job_abandonment_failed",
        "failed to persist abandoned job status",
        &[("job_id", job_id), ("kind", kind), ("error", error)],
    );
    if let Err(log_error) = result {
        let mut standard_error = io::stderr().lock();
        let _fallback_result = writeln!(
            standard_error,
            "PV failed to persist abandoned {kind} job {job_id}: {error}; additionally failed to write the daemon log: {log_error}"
        );
    }
}

pub(crate) fn runtime_readiness_diagnostics(
    paths: &PvPaths,
    runtime: &str,
    readiness: &str,
    process_exited: &str,
) {
    append_best_effort(
        paths,
        "error",
        "runtime",
        "runtime_readiness_diagnostics",
        "runtime readiness failed diagnostics",
        &[
            ("runtime", runtime),
            ("readiness", readiness),
            ("process_exited", process_exited),
        ],
    );
}

/// Records worktree discovery work that failed and will be retried on the next scan: a source
/// Project whose Git worktrees PV couldn't read, or one change it couldn't make.
pub(crate) fn worktree_discovery_failed(paths: &PvPaths, subject: &str, error: &str) {
    append_best_effort(
        paths,
        "warn",
        "worktrees",
        "worktree_discovery_failed",
        "worktree discovery failed",
        &[("subject", subject), ("error", error)],
    );
}

pub(crate) fn worktree_discovery_issue(
    paths: &PvPaths,
    source_project_id: &str,
    issue: &WorktreeDiscoveryIssue,
) {
    let (level, event, message) = match issue.kind {
        WorktreeDiscoveryIssueKind::RegistrationDirectoryUnreadable => (
            "error",
            "worktree_discovery_blocked",
            "worktree discovery could not read registrations",
        ),
        _ => (
            "warn",
            "worktree_discovery_skipped",
            "worktree discovery skipped an entry",
        ),
    };
    append_best_effort(
        paths,
        level,
        "worktrees",
        event,
        message,
        &[
            ("source_project_id", source_project_id),
            ("path", issue.entry_dir.as_str()),
            ("reason", issue.kind.reason()),
        ],
    );
}

/// Records a path the file watcher couldn't follow. The watcher tries again whenever it re-reads
/// the linked Projects.
pub(crate) fn file_watch_failed(paths: &PvPaths, subject: &str, error: &str) {
    append_best_effort(
        paths,
        "warn",
        "watcher",
        "file_watch_failed",
        "file watcher could not follow a path",
        &[("subject", subject), ("error", error)],
    );
}

/// Records a cleanup run for removed worktrees that stopped early. The cleanup list keeps every
/// object it didn't delete for the next system reconciliation.
pub(crate) fn worktree_cleanup_failed(paths: &PvPaths, error: &str) {
    append_best_effort(
        paths,
        "warn",
        "worktrees",
        "worktree_cleanup_failed",
        "worktree cleanup failed",
        &[("error", error)],
    );
}

/// Records how a monitored runtime exited before its monitor is released and forgets it.
pub(crate) fn runtime_exited(paths: &PvPaths, subject: &str, exit: &str) {
    let _append_result =
        runtime_exit_line(subject, exit).and_then(|line| append_line(paths, &line));
}

/// Records a foreground stop after the daemon has exited.
pub(crate) fn shutdown_runtime_exited(paths: &PvPaths, subject: &str, exit: &str) {
    let _append_result =
        runtime_exit_line(subject, exit).and_then(|line| append_unrotated_line(paths, &line));
}

fn runtime_exit_line(subject: &str, exit: &str) -> Result<String, DaemonError> {
    event_line(
        "info",
        "runtime",
        "runtime_exited",
        "runtime exited",
        &[("subject", subject), ("exit", exit)],
    )
}

/// Records a reconciliation that found the jobs lock held by another process. It retries until the
/// lock frees or the daemon shuts down.
pub(crate) fn reconciliation_waiting_for_jobs_lock(paths: &PvPaths, scope: &str) {
    append_best_effort(
        paths,
        "info",
        "reconciliation",
        "reconciliation_waiting_for_jobs_lock",
        "reconciliation is waiting for the jobs lock",
        &[("scope", scope)],
    );
}

pub(crate) fn runtime_config_cleanup_failed(paths: &PvPaths, runtime: &str, error: &str) {
    append_best_effort(
        paths,
        "warn",
        "runtime",
        "runtime_config_cleanup_failed",
        "runtime config committed but backup cleanup failed",
        &[("runtime", runtime), ("error", error)],
    );
}

pub(crate) fn mysql_time_zones_not_loaded(paths: &PvPaths, track: &str, error: &str) {
    append_best_effort(
        paths,
        "warn",
        "resource",
        "mysql_time_zones_not_loaded",
        "MySQL named time zones were not loaded",
        &[("track", track), ("error", error)],
    );
}

pub(crate) fn project_tls_maintenance_failed(paths: &PvPaths, project_id: &str, error: &str) {
    append_best_effort(
        paths,
        "error",
        "reconciliation",
        "project_tls_maintenance_failed",
        "Project TLS maintenance failed",
        &[("project_id", project_id), ("error", error)],
    );
}

/// Records the daemon moving its DNS resolver off a port another program took.
pub(crate) fn dns_port_moved(paths: &PvPaths, from: u16, to: u16) {
    append_best_effort(
        paths,
        "warn",
        "dns",
        "dns_port_moved",
        "DNS port was taken; moved PV's resolver to a new port",
        &[("from", &from.to_string()), ("to", &to.to_string())],
    );
}

/// Records the health tick pointing the system's `.test` lookups back at PV's DNS port.
pub(crate) fn dns_resolver_repaired(paths: &PvPaths, port: u16) {
    append_best_effort(
        paths,
        "info",
        "dns",
        "dns_resolver_repaired",
        "system resolver configuration repaired",
        &[("port", &port.to_string())],
    );
}

/// Records a system resolver configuration the health tick couldn't repair, or leaves alone because
/// it isn't PV's.
pub(crate) fn dns_resolver_not_repaired(paths: &PvPaths, port: u16, reason: &str) {
    append_best_effort(
        paths,
        "warn",
        "dns",
        "dns_resolver_not_repaired",
        "system resolver configuration needs repair",
        &[("port", &port.to_string()), ("reason", reason)],
    );
}

#[cfg(target_os = "macos")]
pub(crate) fn openssl_ca_repaired(paths: &PvPaths) {
    append_best_effort(
        paths,
        "info",
        "runtime",
        "openssl_ca_repaired",
        "restored PV local CA in the OpenSSL certificate directory",
        &[],
    );
}

#[cfg(target_os = "macos")]
pub(crate) fn openssl_ca_repair_failure_cleared(paths: &PvPaths) {
    append_best_effort(
        paths,
        "info",
        "runtime",
        "openssl_ca_repair_failure_cleared",
        "OpenSSL CA directory repair is no longer needed",
        &[],
    );
}

#[cfg(target_os = "macos")]
pub(crate) fn openssl_ca_not_repaired(paths: &PvPaths, error: &str) {
    append_best_effort(
        paths,
        "warn",
        "runtime",
        "openssl_ca_not_repaired",
        "could not repair the OpenSSL CA directory",
        &[("error", error)],
    );
}

pub(crate) fn runtime_health_scan_failed(paths: &PvPaths, error: &str) {
    append_with_stderr_fallback(
        paths,
        "error",
        "runtime",
        "runtime_health_scan_failed",
        "runtime health scan failed",
        &[("error", error)],
        &format!("PV runtime health scan failed: {error}"),
    );
}

pub(crate) fn runtime_health_probe_failed(
    paths: &PvPaths,
    subject: &str,
    scope: &str,
    error: &str,
) {
    append_with_stderr_fallback(
        paths,
        "error",
        "runtime",
        "runtime_health_probe_failed",
        "runtime health probe failed",
        &[("subject", subject), ("scope", scope), ("error", error)],
        &format!("PV runtime health probe failed for {subject} ({scope}): {error}"),
    );
}

pub(crate) fn background_reconciliation_error_recording_failed(
    paths: &PvPaths,
    scope: &str,
    reconciliation_error: &str,
    recording_error: &str,
) {
    append_with_stderr_fallback(
        paths,
        "error",
        "reconciliation",
        "background_reconciliation_error_recording_failed",
        "failed to record background reconciliation error",
        &[
            ("scope", scope),
            ("reconciliation_error", reconciliation_error),
            ("recording_error", recording_error),
        ],
        &format!(
            "PV background reconciliation failed for {scope}: {reconciliation_error}; additionally failed to record the error: {recording_error}"
        ),
    );
}

fn append_with_stderr_fallback(
    paths: &PvPaths,
    level: &str,
    target: &str,
    event: &str,
    message: &str,
    fields: &[(&str, &str)],
    fallback: &str,
) {
    if let Err(log_error) = append(paths, level, target, event, message, fields) {
        let mut standard_error = io::stderr().lock();
        let _fallback_result = writeln!(
            standard_error,
            "{fallback}; additionally failed to write the daemon log: {log_error}"
        );
    }
}

fn append_best_effort(
    paths: &PvPaths,
    level: &str,
    target: &str,
    event: &str,
    message: &str,
    fields: &[(&str, &str)],
) {
    let _append_result = append(paths, level, target, event, message, fields);
}

fn append(
    paths: &PvPaths,
    level: &str,
    target: &str,
    event: &str,
    message: &str,
    fields: &[(&str, &str)],
) -> Result<(), DaemonError> {
    append_line(paths, &event_line(level, target, event, message, fields)?)
}

fn event_line(
    level: &str,
    target: &str,
    event: &str,
    message: &str,
    fields: &[(&str, &str)],
) -> Result<String, DaemonError> {
    let mut record = Map::new();
    record.insert("timestamp".to_string(), Value::String(timestamp()?));
    record.insert("level".to_string(), Value::String(level.to_string()));
    record.insert("target".to_string(), Value::String(target.to_string()));
    record.insert("event".to_string(), Value::String(event.to_string()));
    record.insert("message".to_string(), Value::String(message.to_string()));

    for (key, value) in fields {
        record.insert((*key).to_string(), Value::String((*value).to_string()));
    }

    Ok(record_line(record))
}

fn append_phase(
    log: &ReconciliationPhaseLog,
    phase: ReconciliationPhase,
    subject: &str,
    outcome: PhaseOutcome,
    elapsed: Duration,
    counts: &[(&str, u64)],
    fields: &[(&str, &str)],
) -> Result<(), DaemonError> {
    let mut record = Map::new();
    for (key, value) in fields {
        record.insert((*key).to_string(), Value::String((*value).to_string()));
    }
    for (key, value) in counts {
        record.insert((*key).to_string(), Value::from(*value));
    }
    record.insert("timestamp".to_string(), Value::String(timestamp()?));
    record.insert("level".to_string(), Value::String("info".to_string()));
    record.insert(
        "target".to_string(),
        Value::String("reconciliation".to_string()),
    );
    record.insert(
        "event".to_string(),
        Value::String("reconciliation_phase_completed".to_string()),
    );
    record.insert(
        "message".to_string(),
        Value::String("reconciliation phase completed".to_string()),
    );
    record.insert("job_id".to_string(), Value::String(log.job_id.clone()));
    record.insert("kind".to_string(), Value::String(log.kind.clone()));
    record.insert("scope".to_string(), Value::String(log.scope.clone()));
    record.insert(
        "phase".to_string(),
        Value::String(phase.as_str().to_string()),
    );
    record.insert(
        "outcome".to_string(),
        Value::String(outcome.as_str().to_string()),
    );
    record.insert(
        "elapsed_ms".to_string(),
        Value::from(elapsed_milliseconds(elapsed)),
    );
    record.insert("subject".to_string(), Value::String(subject.to_string()));
    append_line(&log.paths, &record_line(record))
}

fn record_line(record: Map<String, Value>) -> String {
    format!("{}\n", Value::Object(record))
}

#[cfg(unix)]
fn append_line(paths: &PvPaths, line: &str) -> Result<(), DaemonError> {
    let path = paths.daemon_log();
    let mut cached = DAEMON_LOG
        .lock()
        .map_err(|error| io::Error::other(error.to_string()))?;
    if let Some(log) = &*cached
        && (log.path != path || state::fs::file_identity(&path)? != Some(log.identity))
    {
        *cached = None;
    }
    let log = match cached.as_mut() {
        Some(log) => log,
        None => cached.insert(DaemonLog::open(path.clone())?),
    };

    if let Err(error) = log.file.write_all(line.as_bytes()) {
        // A partial write can change the size. Read it again on the next open.
        *cached = None;
        return Err(error.into());
    }
    log.bytes += line.len() as u64;
    if log.bytes >= rotation::ROTATION_BYTES {
        let archive = rotation::next_archive_path(paths.logs(), "daemon")?;
        let renamed = state::fs::rename(&path, &archive);
        *cached = None;
        renamed?;
        *cached = Some(DaemonLog::open(path)?);
        rotation::prune(paths.logs(), "daemon")?;
    }

    Ok(())
}

#[cfg(not(unix))]
fn append_line(paths: &PvPaths, line: &str) -> Result<(), DaemonError> {
    append_unrotated_line(paths, line)
}

fn append_unrotated_line(paths: &PvPaths, line: &str) -> Result<(), DaemonError> {
    #[cfg(unix)]
    let mut file = state::fs::open_private_log_file(&paths.daemon_log())?;
    #[cfg(not(unix))]
    let mut file = state::fs::open_append_file(&paths.daemon_log())?;
    file.write_all(line.as_bytes())?;

    Ok(())
}

fn elapsed_milliseconds(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn timestamp() -> Result<String, DaemonError> {
    let format =
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");

    Ok(time::OffsetDateTime::now_utc().format(format)?)
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::thread;
    use std::time::Duration;

    use camino_tempfile::tempdir;
    use serde_json::Value;
    use state::PvPaths;

    use super::{PhaseOutcome, ReconciliationPhase, ReconciliationPhaseLog, job_started};

    #[cfg(unix)]
    #[test]
    fn daemon_log_reopens_after_deletion_and_replacement() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let path = paths.daemon_log();
        super::append_line(&paths, "before deletion\n")?;
        state::fs::remove_file(&path)?;

        super::append_line(&paths, "after deletion\n")?;
        assert_eq!(state::fs::read_to_string(&path)?, "after deletion\n");

        let renamed = path.with_extension("previous");
        state::fs::rename(&path, &renamed)?;
        state::fs::write_sensitive_file(&path, "replacement\n")?;
        super::append_line(&paths, "after replacement\n")?;
        assert_eq!(
            state::fs::read_to_string(&path)?,
            "replacement\nafter replacement\n"
        );
        assert_eq!(state::fs::read_to_string(&renamed)?, "after deletion\n");

        Ok(())
    }

    #[test]
    fn concurrent_phase_and_job_events_remain_complete_json_lines() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let log = ReconciliationPhaseLog::new(&paths, "job_1", "reconcile", "system");
        let barrier = Barrier::new(2);
        let events_per_writer = 200;

        thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..events_per_writer {
                    barrier.wait();
                    job_started(&paths, "job_2", "reconcile", "project:project_1");
                }
            });
            scope.spawn(|| {
                for _ in 0..events_per_writer {
                    barrier.wait();
                    log.completed(
                        ReconciliationPhase::Manifest,
                        "artifact_manifest",
                        PhaseOutcome::Succeeded,
                        Duration::from_millis(12),
                        &[("manifest_count", 1)],
                    );
                }
            });
        });

        let events = state::fs::read_to_string(&paths.daemon_log())?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(events.len(), events_per_writer * 2);
        for event in ["job_started", "reconciliation_phase_completed"] {
            assert_eq!(
                events
                    .iter()
                    .filter(|record| record["event"] == event)
                    .count(),
                events_per_writer
            );
        }

        Ok(())
    }

    #[test]
    fn reconciliation_phase_log_and_timer_record_each_completion_once() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let log = ReconciliationPhaseLog::new(&paths, "job_1", "reconcile", "system");

        log.completed(
            ReconciliationPhase::Manifest,
            "artifact_manifest",
            PhaseOutcome::Succeeded,
            Duration::from_millis(12),
            &[("artifact_count", 3)],
        );
        log.start(ReconciliationPhase::Download, "php:8.5")
            .finish(PhaseOutcome::Succeeded, &[("artifact_count", 1)]);
        drop(log.start(ReconciliationPhase::Install, "php:8.5"));
        ReconciliationPhaseLog::new(&paths, "job_2", "update", "system").completed(
            ReconciliationPhase::Finalization,
            "job",
            PhaseOutcome::Succeeded,
            Duration::from_millis(3),
            &[],
        );

        let events = state::fs::read_to_string(&paths.daemon_log())?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["event"], "reconciliation_phase_completed");
        assert_eq!(events[0]["job_id"], "job_1");
        assert_eq!(events[0]["kind"], "reconcile");
        assert_eq!(events[0]["scope"], "system");
        assert_eq!(events[0]["phase"], "manifest");
        assert_eq!(events[0]["outcome"], "succeeded");
        assert_eq!(events[0]["elapsed_ms"].as_u64(), Some(12));
        assert_eq!(events[0]["subject"], "artifact_manifest");
        assert_eq!(events[0]["artifact_count"], 3);
        assert_eq!(events[1]["phase"], "download");
        assert_eq!(events[1]["outcome"], "succeeded");
        assert!(events[1]["elapsed_ms"].as_u64().is_some());
        assert_eq!(events[2]["phase"], "install");
        assert_eq!(events[2]["outcome"], "failed");
        assert!(events[2]["elapsed_ms"].as_u64().is_some());
        assert_eq!(events[3]["job_id"], "job_2");
        assert_eq!(events[3]["kind"], "update");
        assert_eq!(events[3]["phase"], "finalization");

        Ok(())
    }
}
