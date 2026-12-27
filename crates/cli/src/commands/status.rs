use std::collections::BTreeMap;

use platform::clock;
use platform::{
    CaFileState, DAEMON_REGISTRATION_NAME, DaemonRegistrationFileState as Registration,
    ResolverConfig, ResolverFileState, TrustDomainState,
};
use serde::{Serialize, Serializer};
use state::{
    CleanupReason, Database, JobRecord, ProjectEnvObservedStatus, PvPaths, RuntimeObservedStatus,
    RuntimeSubject, WorktreeDiscoveryIssueKind, WorktreeDiscoveryStatus, format_timestamp,
};

use super::cleanup::{WAITING_TITLE, objects};
use super::daemon::{SocketHealth, inspect_daemon};
use super::pv_paths;
use crate::args::StatusArgs;
use crate::environment::Environment;
use crate::error::{ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark, Output, Table, Tone};

use super::worktree_discovery::{
    CLEANUP_PAUSED, PRUNE_DATA, PRUNE_ONLY_DELETED, REPAIR_FIRST, WorktreeDiscoveryDiagnostic,
};

pub(crate) fn run(args: StatusArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let snapshot = StatusSnapshot::read(context.environment)?;
    if args.json {
        context.out.json(&snapshot)?;
    } else {
        snapshot.write(&mut context.out)?;
    }

    if snapshot.has_failure() {
        return Err(ExecuteError::Reported);
    }
    Ok(())
}

#[derive(Serialize)]
struct StatusSnapshot {
    overall: &'static str,
    #[serde(skip)]
    system_failure: bool,
    daemon: DaemonStatus,
    integrations: IntegrationStatuses,
    managed_resources: Vec<ManagedResourceStatus>,
    runtimes: Vec<RuntimeStatus>,
    projects: Vec<ProjectStatus>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    worktree_discovery: Vec<WorktreeDiscoveryDiagnostic>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_cleanups: Vec<CleanupStatus>,
    recent_errors: Vec<RecentError>,
    log_directory: String,
}

impl StatusSnapshot {
    fn read(environment: &dyn Environment) -> ExecuteResult<Self> {
        let paths = pv_paths(environment)?;
        let database = Database::open_read_only(&paths)?;
        let daemon = DaemonStatus::read(environment, &paths)?;
        let database = database.as_ref();
        let integrations = IntegrationStatuses::read(environment, &paths, database)?;
        let (managed_resources, runtimes) =
            database.map_or(Ok(Default::default()), runtime_statuses)?;
        let projects = database.map_or(Ok(Vec::new()), project_statuses)?;
        let worktree_discovery = WorktreeDiscoveryDiagnostic::read(database)?;
        // A database the daemon has yet to migrate has no cleanup schedule.
        let pending_cleanups = Database::open_current_read_only(&paths)?
            .as_ref()
            .map_or(Ok(Vec::new()), cleanup_statuses)?;
        let recent_errors = database
            .map_or(Ok(Vec::new()), Database::unresolved_job_failures)?
            .into_iter()
            .map(|failure| RecentError(failure.job))
            .collect::<Vec<_>>();
        let system_failure = [daemon.mark, integrations.dns_mark, integrations.ca_mark]
            .contains(&Mark::Failure)
            || managed_resources
                .iter()
                .any(|resource| resource.mark == Mark::Failure)
            || runtimes.iter().any(|runtime| runtime.mark == Mark::Failure)
            || !recent_errors.is_empty();
        let has_failure = system_failure
            || projects.iter().any(|project| project.mark == Mark::Failure)
            || worktree_discovery
                .iter()
                .any(|source| source.status == WorktreeDiscoveryStatus::Blocked);
        let overall = if has_failure { "failed" } else { "ok" };
        Ok(Self {
            overall,
            system_failure,
            daemon,
            integrations,
            managed_resources,
            runtimes,
            projects,
            worktree_discovery,
            pending_cleanups,
            recent_errors,
            log_directory: paths.logs().to_string(),
        })
    }

    fn has_failure(&self) -> bool {
        self.overall == "failed"
    }

    fn write(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        let decorated = output.surface.decorated;
        output.report_heading("status", Some("PV status"))?;
        let gateway = self.runtimes.iter().find(|runtime| {
            decorated && self.daemon.state == "running" && runtime.subject == "gateway"
        });
        let summary = if decorated {
            output.line("")?;
            let (mark, summary) = self.summary();
            output.status(mark, Line::default().toned(Tone::Strong, summary.clone()))?;
            let mut daemon_line = format!("Daemon {}", self.daemon.state);
            if let Some(gateway) = gateway {
                daemon_line.push_str(&format!(" · Gateway {}", gateway.status));
            }
            output.status(
                gateway.map_or(self.daemon.mark, |gateway| gateway.mark),
                Line::default().toned(Tone::Strong, daemon_line),
            )?;
            if let Some(message) = gateway.and_then(|gateway| gateway.message.as_deref()) {
                output.detail(message)?;
            }
            output.detail(
                Line::field(
                    &format!("{DAEMON_REGISTRATION_NAME} "),
                    self.daemon.registration,
                )
                .text("  ·  Socket ")
                .value(self.daemon.socket),
            )?;

            Some((mark, summary))
        } else {
            output.line(&format!("Overall: {}", self.overall))?;
            output.line(&format!("Daemon: {}", self.daemon.state))?;
            output.line(&format!(
                "  {DAEMON_REGISTRATION_NAME}: {}",
                self.daemon.registration
            ))?;
            output.line(&format!("  Socket: {}", self.daemon.socket))?;
            None
        };

        self.write_integrations(output)?;
        self.write_resources(output)?;

        let mut runtimes = self
            .runtimes
            .iter()
            .filter(|runtime| gateway.is_none() || runtime.subject != "gateway")
            .peekable();
        if runtimes.peek().is_some() {
            output.section("Runtimes")?;
            for runtime in runtimes {
                let separator = if decorated { "  " } else { " " };
                let row =
                    Line::from(format!("{}{separator}", runtime.subject)).text(runtime.status);
                write_observation(output, runtime.mark, row, runtime.message.as_deref(), "-")?;
            }
        }

        output.section("Projects")?;
        if self.projects.is_empty() {
            output.section_row(Mark::Idle, "none")?;
        }
        for project in &self.projects {
            let separator = if decorated { "  env " } else { " env=" };
            let row = Line::from(format!("{}{separator}", project.display_name()))
                .text(project.env_status);
            write_observation(output, project.mark, row, project.message.as_deref(), "-")?;
        }

        self.write_worktree_discovery(output)?;
        self.write_pending_cleanups(output)?;

        output.section("Recent errors")?;
        if self.recent_errors.is_empty() {
            output.section_row(Mark::Idle, "none")?;
        }
        for RecentError(job) in &self.recent_errors {
            let time = job.finished_at.as_deref().unwrap_or(&job.started_at);
            let suffix = if decorated { "" } else { ":" };
            let row = Line::default().value(job.id.as_str()).text(format!(
                " {} {} failed at {time}{suffix}",
                job.kind, job.scope
            ));
            write_observation(output, Mark::Failure, row, job.error.as_deref(), "-")?;
        }

        if let Some((mark, summary)) = summary {
            output.line("")?;
            output.status(mark, summary)?;
            output.detail(Line::field("Logs: ", &self.log_directory))?;
        }
        Ok(())
    }

    fn summary(&self) -> (Mark, String) {
        let project_attention = self
            .projects
            .iter()
            .filter(|project| matches!(project.mark, Mark::Warning | Mark::Failure))
            .count();
        let mut summary = format!("PV is {}", self.daemon.state);
        if self.system_failure {
            summary.push_str(" · system needs attention");
        }
        if project_attention > 0 {
            summary.push_str(&format!(
                " · {project_attention} Project{} need{} attention",
                if project_attention == 1 { "" } else { "s" },
                if project_attention == 1 { "s" } else { "" },
            ));
        }
        if !self.worktree_discovery.is_empty() {
            summary.push_str(" · worktree discovery needs attention");
        }
        let mark = if self.has_failure() {
            Mark::Failure
        } else if project_attention > 0 || !self.worktree_discovery.is_empty() {
            Mark::Warning
        } else {
            self.daemon.mark
        };
        (mark, summary)
    }

    fn write_integrations(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        let decorated = output.surface.decorated;
        output.section("Integrations")?;
        for (name, state, mark) in [
            ("DNS", self.integrations.dns, self.integrations.dns_mark),
            ("CA", self.integrations.ca, self.integrations.ca_mark),
        ] {
            if decorated {
                output.status(mark, Line::from(format!("{name:5}  ")).text(state))?;
            } else {
                output.detail(format!("{name}: {state}"))?;
            }
        }
        if let Some(detail) = &self.integrations.ca_detail {
            output.detail(detail)?;
        }
        for report in &self.integrations.browser_ca {
            output.section_row(
                if report.current() {
                    Mark::Success
                } else {
                    Mark::Failure
                },
                Line::field("Browser CA: ", &report.database).text(format!(
                    " · {}",
                    super::ca::trust_state_text(&report.state).1
                )),
            )?;
            if let Some(detail) = report.detail() {
                output.section_detail(detail)?;
            }
        }
        if !decorated {
            output.line(&format!("Logs: {}", self.log_directory))?;
        }
        Ok(())
    }

    fn write_resources(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        output.section("Managed Resources")?;
        if self.managed_resources.is_empty() {
            output.section_row(Mark::Idle, "none")?;
        } else if output.surface.decorated {
            let mut table = Table::new(&["Resource", "Track", "State", "Projects", "Version"]);
            for resource in &self.managed_resources {
                table.row(vec![
                    Line::from(resource.name.as_str()),
                    Line::from(resource.track.as_str()),
                    Line::marked(resource.mark, resource.status),
                    Line::from(resource.projects.to_string()),
                    Line::default().value(resource.version.as_deref().unwrap_or("-")),
                ]);
            }
            output.table(table)?;
            for resource in &self.managed_resources {
                if let Some(message) = &resource.message {
                    output.detail(format!("{} {}: {message}", resource.name, resource.track))?;
                }
            }
        } else {
            for resource in &self.managed_resources {
                output.line(&format!(
                    "  {} {} {} projects={} version={}",
                    resource.name,
                    resource.track,
                    resource.status,
                    resource.projects,
                    resource.version.as_deref().unwrap_or("-"),
                ))?;
                if let Some(message) = &resource.message {
                    output.line(&format!("    {message}"))?;
                }
            }
        }
        Ok(())
    }

    /// One row per Project and deletion time, so many unlinked Projects stay readable.
    fn write_pending_cleanups(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        if self.pending_cleanups.is_empty() {
            return Ok(());
        }
        let mut rows = BTreeMap::<_, Vec<_>>::new();
        for cleanup in &self.pending_cleanups {
            rows.entry((&cleanup.project, cleanup.deletion()))
                .or_default()
                .push(cleanup);
        }
        output.section(WAITING_TITLE)?;
        for ((project, deletion), cleanups) in rows {
            let failed = cleanups.iter().any(|cleanup| cleanup.error.is_some());
            let mark = if failed { Mark::Warning } else { Mark::Idle };
            let count = objects(cleanups.len());
            output.section_row(mark, format!("{project}: {count}, {deletion}"))?;
            for cleanup in cleanups {
                if let Some(error) = &cleanup.error {
                    output.section_detail(
                        Line::from(format!("{} {} ", cleanup.resource, cleanup.track))
                            .value(cleanup.name.as_str())
                            .text(format!(": {error}")),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn write_worktree_discovery(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        if self.worktree_discovery.is_empty() {
            return Ok(());
        }
        output.section("Worktree discovery")?;
        for source in &self.worktree_discovery {
            let (mark, severity) = match source.status {
                WorktreeDiscoveryStatus::Partial => (Mark::Warning, "warning"),
                WorktreeDiscoveryStatus::Blocked => (Mark::Failure, "failed"),
            };
            output.section_row(mark, format!("{} {severity}", source.display_name()))?;
            if self.daemon.socket != "healthy" {
                output.detail(source.last_known())?;
            }
            for issue in &source.issues {
                let reason = issue.reason.reason();
                let path = &issue.display_path;
                match issue.reason {
                    WorktreeDiscoveryIssueKind::RegistrationDirectoryUnreadable => {
                        output.detail(Line::field("Could not read ", &issue.path).text("."))?;
                        output.detail("Restore access to the registration directory.")?;
                    }
                    WorktreeDiscoveryIssueKind::GitdirMissing
                    | WorktreeDiscoveryIssueKind::GitdirUnreadable
                    | WorktreeDiscoveryIssueKind::InvalidPvId
                    | WorktreeDiscoveryIssueKind::RepeatedPvId => {
                        output.detail(
                            Line::default()
                                .value(path.as_str())
                                .text(format!("/{reason}")),
                        )?;
                    }
                    _ => output.detail(
                        Line::default()
                            .value(path.as_str())
                            .text(format!(": {reason}")),
                    )?,
                }
            }
            if source.status == WorktreeDiscoveryStatus::Partial {
                output.detail(format!(
                    "{CLEANUP_PAUSED} Readable worktrees can still link."
                ))?;
            }
            if let Some(repair) = source
                .issues
                .iter()
                .find_map(|issue| issue.repair.as_deref())
            {
                output.detail(REPAIR_FIRST)?;
                output.hint("repair", repair)?;
                output.hint("preview", &source.prune_preview_command())?;
                output.detail(PRUNE_ONLY_DELETED)?;
                output.detail(PRUNE_DATA)?;
            }
        }
        Ok(())
    }
}

fn write_observation(
    output: &mut Output<'_>,
    mark: Mark,
    row: Line,
    message: Option<&str>,
    fallback: &str,
) -> ExecuteResult<()> {
    if output.surface.decorated {
        output.status(mark, row)?;
        if let Some(message) = message {
            output.detail(message)?;
        }
    } else {
        output.detail(row.text(" ").text(message.unwrap_or(fallback)))?;
    }
    Ok(())
}

fn serialize_failure<S: Serializer>(mark: &Mark, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(*mark == Mark::Failure)
}

#[derive(Serialize)]
struct DaemonStatus {
    state: &'static str,
    registration: &'static str,
    socket: &'static str,
    #[serde(rename = "failure", serialize_with = "serialize_failure")]
    mark: Mark,
}

impl DaemonStatus {
    fn read(environment: &dyn Environment, paths: &PvPaths) -> ExecuteResult<Self> {
        let (registration, health) = inspect_daemon(environment, paths)?;
        let socket = match health {
            SocketHealth::Missing => "missing",
            SocketHealth::Healthy => "healthy",
            SocketHealth::Denied => "denied",
            SocketHealth::Unhealthy(_) => "unhealthy",
        };
        let (state, mark) = match (&registration, socket) {
            (Registration::Missing { .. } | Registration::Current { .. }, "denied") => {
                ("unknown", Mark::Warning)
            }
            (Registration::Missing { .. }, "missing") => ("disabled", Mark::Idle),
            (Registration::Missing { .. }, "healthy") => ("socket-only", Mark::Warning),
            (Registration::Missing { .. }, _) => ("socket-stale", Mark::Failure),
            (Registration::Current { .. }, "healthy") => ("running", Mark::Running),
            (Registration::Current { .. }, _) => ("down", Mark::Failure),
            (Registration::Stale { .. } | Registration::Conflict { .. }, _) => {
                ("repair-required", Mark::Failure)
            }
            (Registration::Unreadable { .. }, _) => ("unknown", Mark::Warning),
        };
        Ok(Self {
            state,
            registration: registration.status_name(),
            socket,
            mark,
        })
    }
}

#[derive(Serialize)]
struct IntegrationStatuses {
    dns: &'static str,
    ca: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ca_detail: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    browser_ca: Vec<super::ca::BrowserCaReport>,
    #[serde(skip)]
    dns_mark: Mark,
    #[serde(skip)]
    ca_mark: Mark,
}

impl IntegrationStatuses {
    fn read(
        environment: &dyn Environment,
        paths: &PvPaths,
        database: Option<&Database>,
    ) -> ExecuteResult<Self> {
        let dns_port = super::dns::assigned_dns_port(database)?;
        let system_resolver =
            environment.inspect_system_resolver(dns_port.map(ResolverConfig::new).as_ref());
        let (dns, dns_mark) = resolver_status(dns_port, &system_resolver);

        let local_ca = super::ca::local_ca(paths);
        let root = local_ca.root_metadata(paths);
        let local_metadata = root.as_ref();
        let trust = super::ca::trust_state(environment, local_metadata);
        let (mut ca, mut ca_mark) = ca_status(&local_ca, &trust);
        #[cfg(target_os = "macos")]
        let ca_detail =
            super::ca::openssl_ca_drift(environment, paths, &trust).map(|(issue, repair)| {
                match repair {
                    Some(repair) => format!("{issue}. Run `{repair}`."),
                    None => issue,
                }
            });
        #[cfg(target_os = "linux")]
        let ca_detail = None;
        if ca_detail.is_some() {
            ca = "repair-required";
            ca_mark = Mark::Failure;
        }
        let browser_ca = super::ca::browser_ca_reports(environment, paths, local_metadata)?;
        if browser_ca.iter().any(|report| !report.current()) {
            ca_mark = Mark::Failure;
        }

        Ok(Self {
            dns,
            ca,
            ca_detail,
            browser_ca,
            dns_mark,
            ca_mark,
        })
    }
}

#[derive(Serialize)]
struct ManagedResourceStatus {
    name: String,
    track: String,
    desired: &'static str,
    status: &'static str,
    projects: i64,
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(rename = "failure", serialize_with = "serialize_failure")]
    mark: Mark,
}

#[derive(Serialize)]
struct RuntimeStatus {
    subject: String,
    status: &'static str,
    message: Option<String>,
    observed_at: String,
    #[serde(rename = "failure", serialize_with = "serialize_failure")]
    mark: Mark,
}

#[derive(Serialize)]
struct ProjectStatus {
    mode: &'static str,
    slug: String,
    hostname: Option<String>,
    env_status: &'static str,
    message: Option<String>,
    observed_at: Option<String>,
    #[serde(skip)]
    mark: Mark,
}

impl ProjectStatus {
    fn display_name(&self) -> &str {
        if self.mode == "resource-only" {
            return &self.slug;
        }

        self.hostname.as_deref().unwrap_or(&self.slug)
    }
}

#[derive(Serialize)]
struct CleanupStatus {
    project: String,
    resource: String,
    track: String,
    name: String,
    reason: CleanupReason,
    queued_at: String,
    /// When PV deletes it, or `None` while it waits for `pv cleanup:run`.
    delete_at: Option<String>,
    #[serde(skip)]
    due: bool,
    /// Why the last attempt failed.
    error: Option<String>,
}

impl CleanupStatus {
    fn deletion(&self) -> String {
        match &self.delete_at {
            None => "kept until you run `pv cleanup:run`".to_owned(),
            Some(_) if self.due => "due now".to_owned(),
            Some(at) => format!("will be deleted at {at}"),
        }
    }
}

#[derive(Serialize)]
struct RecentError(#[serde(with = "JobStatusSummary")] JobRecord);

// Keep status JSON limited to the diagnostic fields, even if jobs gain new fields.
#[derive(Serialize)]
#[serde(remote = "JobRecord")]
struct JobStatusSummary {
    id: String,
    kind: String,
    scope: String,
    started_at: String,
    finished_at: Option<String>,
    error: Option<String>,
}

fn runtime_statuses(
    database: &Database,
) -> ExecuteResult<(Vec<ManagedResourceStatus>, Vec<RuntimeStatus>)> {
    let mut by_track = BTreeMap::new();
    let mut runtimes = Vec::new();
    for state in database.runtime_observed_states()? {
        if let RuntimeSubject::Resource { name, track } = state.subject {
            let message = if state.status == RuntimeObservedStatus::Failed {
                state.message
            } else {
                None
            };
            by_track.insert((name, track), (Some(state.status), message));
        } else {
            let mark = super::runtime_mark(Some(state.status));
            runtimes.push(RuntimeStatus {
                subject: super::runtime_subject_label(&state.subject),
                status: state.status.as_str(),
                message: state.message,
                observed_at: state.observed_at,
                mark,
            });
        }
    }

    let mut resources = Vec::new();
    for track in database.managed_resource_tracks()? {
        let key = (track.resource_name, track.track);
        let (status, message) = by_track.remove(&key).unwrap_or_default();
        let mark = super::runtime_mark(status);
        resources.push(ManagedResourceStatus {
            name: key.0,
            track: key.1,
            desired: track.desired_state.as_str(),
            status: status.map_or("not-running", RuntimeObservedStatus::as_str),
            projects: track.usage_count,
            version: track.installed_version,
            message,
            mark,
        });
    }
    Ok((resources, runtimes))
}

fn cleanup_statuses(database: &Database) -> state::Result<Vec<CleanupStatus>> {
    let delay = database.cleanup_delay()?;
    let now = clock::system_time().into();
    database
        .pending_cleanups()?
        .into_iter()
        .map(|cleanup| {
            Ok(CleanupStatus {
                queued_at: format_timestamp(cleanup.queued_at)?,
                delete_at: cleanup.due_at(delay).map(format_timestamp).transpose()?,
                due: cleanup.is_due(delay, now),
                project: cleanup.project_slug,
                resource: cleanup.resource_name,
                track: cleanup.track,
                name: cleanup.generated_name,
                reason: cleanup.reason,
                error: cleanup.last_error,
            })
        })
        .collect()
}

fn project_statuses(database: &Database) -> state::Result<Vec<ProjectStatus>> {
    let mut statuses = Vec::new();
    for project in database.project_env_issues()? {
        let observed = project.observed;
        let status = observed
            .as_ref()
            .map_or(ProjectEnvObservedStatus::Pending, |state| state.status);
        let mark = match status {
            ProjectEnvObservedStatus::Rendered => continue,
            ProjectEnvObservedStatus::Pending => Mark::Idle,
            ProjectEnvObservedStatus::Warning => Mark::Warning,
            ProjectEnvObservedStatus::Failed => Mark::Failure,
        };
        let (message, observed_at) = match observed {
            Some(state) => {
                let message = if status == ProjectEnvObservedStatus::Warning {
                    super::project::ignored_extension_message(&state)
                        .or_else(|| {
                            state
                                .warnings
                                .first()
                                .map(|warning| warning.message.clone())
                        })
                        .or(state.message)
                } else {
                    state.message
                };
                (message, Some(state.observed_at))
            }
            None => (
                Some("Project env has not been observed yet".to_owned()),
                None,
            ),
        };
        let message = match project.removal_at {
            // The daemon may not have noticed yet that the folder is back.
            Some(removal_at) if !state::fs::path_entry_exists(&project.path).unwrap_or(true) => {
                let removal_at = format_timestamp(removal_at)?;
                Some(if project.is_worktree {
                    format!(
                        "folder is missing; PV treats the worktree as removed after {removal_at} unless the folder comes back. To keep it, run `git worktree lock <worktree>` in its repository"
                    )
                } else {
                    format!(
                        "folder is missing; PV unlinks the Project after {removal_at} unless the folder comes back"
                    )
                })
            }
            _ => message,
        };
        statuses.push(ProjectStatus {
            mode: project.mode.as_str(),
            slug: project.slug,
            hostname: project.primary_hostname,
            env_status: status.as_str(),
            message,
            observed_at,
            mark,
        });
    }
    Ok(statuses)
}

/// The resolver's state against `pv.db`'s DNS port. Before setup assigns one, nothing is expected.
fn resolver_status(dns_port: Option<u16>, system: &ResolverFileState) -> (&'static str, Mark) {
    match (dns_port, system) {
        (None, _) => ("missing", Mark::Idle),
        (Some(_), ResolverFileState::Current { .. }) => ("current", Mark::Success),
        (Some(_), state) => (state.status_name(), Mark::Failure),
    }
}

fn ca_status(state: &CaFileState, trust: &TrustDomainState) -> (&'static str, Mark) {
    match state {
        CaFileState::Missing => ("missing", Mark::Idle),
        CaFileState::Current(_) => match trust {
            TrustDomainState::Current { .. } => ("current", Mark::Success),
            TrustDomainState::NotTrusted { .. } => ("not-trusted", Mark::Failure),
            TrustDomainState::Stale { .. } => ("stale", Mark::Failure),
            TrustDomainState::Denied { .. } => ("denied", Mark::Failure),
            TrustDomainState::Unknown { .. } => ("unknown", Mark::Failure),
            TrustDomainState::Unreadable { .. } => ("unreadable", Mark::Failure),
        },
        CaFileState::RepairRequired(_) => ("repair-required", Mark::Failure),
        CaFileState::Unreadable { .. } => ("unreadable", Mark::Failure),
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::*;
    use crate::output::Surface;

    fn pending_cleanup(project: &str, resource: &str, name: &str) -> CleanupStatus {
        CleanupStatus {
            project: project.to_string(),
            resource: resource.to_string(),
            track: "1".to_string(),
            name: name.to_string(),
            reason: CleanupReason::WorktreeRemoved,
            queued_at: "2026-09-26T12:00:00Z".to_string(),
            delete_at: Some("2026-09-27T00:00:00Z".to_string()),
            due: false,
            error: None,
        }
    }

    #[test]
    fn running_status_shows_gateway_ports_and_project_attention() -> anyhow::Result<()> {
        let mut settings = insta::Settings::clone_current();
        settings.add_filter(DAEMON_REGISTRATION_NAME, "LaunchAgent");
        let _settings = settings.bind_to_scope();
        let mut snapshot = StatusSnapshot {
            overall: "ok",
            system_failure: false,
            daemon: DaemonStatus {
                state: "running",
                registration: "current",
                socket: "healthy",
                mark: Mark::Running,
            },
            integrations: IntegrationStatuses {
                dns: "active",
                ca: "trusted",
                ca_detail: None,
                browser_ca: Vec::new(),
                dns_mark: Mark::Success,
                ca_mark: Mark::Success,
            },
            managed_resources: Vec::new(),
            runtimes: vec![RuntimeStatus {
                subject: "gateway".to_string(),
                status: "running",
                message: None,
                observed_at: "2026-09-26T12:00:00Z".to_string(),
                mark: Mark::Running,
            }],
            projects: vec![ProjectStatus {
                mode: "served",
                slug: "acme".to_string(),
                hostname: Some("acme.test".to_string()),
                env_status: "warning",
                message: Some("APP_URL already exists outside the PV block".to_string()),
                observed_at: Some("2026-09-26T12:00:00Z".to_string()),
                mark: Mark::Warning,
            }],
            worktree_discovery: Vec::new(),
            pending_cleanups: vec![
                CleanupStatus {
                    track: "8.0".to_string(),
                    delete_at: Some("2026-09-26T12:00:00Z".to_string()),
                    due: true,
                    error: Some(
                        "`mysql` track `8.0` isn't installed, so PV can't delete this object; \
                         run `pv mysql:install 8.0` and PV deletes it"
                            .to_string(),
                    ),
                    ..pending_cleanup("acme-feat", "mysql", "acme_feat_app")
                },
                pending_cleanup("acme-feat", "redis", "acme-feat.cache."),
                pending_cleanup("acme-feat", "rustfs", "acme-feat-uploads"),
                CleanupStatus {
                    delete_at: None,
                    ..pending_cleanup("shop", "redis", "shop.cache.")
                },
            ],
            recent_errors: Vec::new(),
            log_directory: "/home/acme/.pv/logs".to_string(),
        };
        // The heading pads the app version to the right edge.
        let mut settings = insta::Settings::clone_current();
        let version = env!("CARGO_PKG_VERSION").replace('.', r"\.");
        settings.add_filter(&format!(" +v{version}"), " v<version>");
        let _settings = settings.bind_to_scope();
        let mut bytes = Vec::new();
        snapshot.write(&mut Output::new(&mut bytes, Surface::terminal(false, 100)))?;

        assert_snapshot!(String::from_utf8(bytes)?);

        let mut bytes = Vec::new();
        snapshot.write(&mut Output::new(&mut bytes, Surface::plain()))?;
        assert_snapshot!("running_status_in_plain_output", String::from_utf8(bytes)?);

        snapshot.overall = "failed";
        snapshot.system_failure = true;
        snapshot.runtimes[0].status = "failed";
        snapshot.runtimes[0].message = Some(
            "Port 443 is in use by another program; free it, then run `pv daemon:restart`."
                .to_string(),
        );
        snapshot.runtimes[0].mark = Mark::Failure;
        let mut bytes = Vec::new();
        snapshot.write(&mut Output::new(&mut bytes, Surface::terminal(false, 100)))?;
        // The sections below the Gateway's message are the same as above.
        let output = String::from_utf8(bytes)?;
        let head = output.lines().take(6).collect::<Vec<_>>().join("\n");
        assert_snapshot!("running_status_shows_gateway_failure", head);

        Ok(())
    }
}
