use std::process::ExitCode;

use camino::Utf8PathBuf;
use platform::{
    CaFileState, DAEMON_REGISTRATION_NAME, DaemonRegistrationFileState, ResolverConfig,
    ResolverFileState, TrustDomainState,
};
use serde::Serialize;
use state::{
    Database, JobRecord, ManagedResourceDesiredState, ManagedResourceTrackRecord,
    ProjectEnvObservedStatus, ProjectRecord, PvPaths, RuntimeObservedStateRecord,
    RuntimeObservedStatus, RuntimeSubject, StateError, WorktreeDiscoveryIssueKind,
    WorktreeDiscoveryStatus,
};

use crate::args::StatusArgs;
use crate::environment::Environment;
use crate::error::ExecuteError;
use crate::output::{Line, Mark, Output, Streams, Table, Tone};

use super::worktree_discovery::{
    CLEANUP_PAUSED, PRUNE_DATA, PRUNE_ONLY_DELETED, REPAIR_FIRST, WorktreeDiscoveryDiagnostic,
};

pub(crate) fn run(
    args: StatusArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let snapshot = StatusSnapshot::read(environment)?;
    let exit_code = if snapshot.has_failure() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };

    if args.json {
        streams.out.json(&snapshot)?;

        return Ok(exit_code);
    }

    snapshot.write(&mut streams.out)?;

    Ok(exit_code)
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
    worktree_cleanups: Vec<WorktreeCleanupStatus>,
    recent_errors: Vec<JobStatusSummary>,
    log_directory: String,
}

/// An allocation object of a removed worktree that PV hasn't deleted yet.
#[derive(Serialize)]
struct WorktreeCleanupStatus {
    resource: String,
    track: String,
    name: String,
    error: Option<String>,
}

impl StatusSnapshot {
    fn read(environment: &impl Environment) -> Result<Self, ExecuteError> {
        let paths = pv_paths(environment)?;
        let database = Database::open_read_only(&paths)?;
        let daemon = DaemonStatus::read(environment, &paths)?;
        let integrations = IntegrationStatuses::read(environment, &paths, database.as_ref())?;
        let runtime_states = match &database {
            Some(database) => database.runtime_observed_states()?,
            None => Vec::new(),
        };
        let managed_resources = match &database {
            Some(database) => managed_resource_statuses(database, &runtime_states)?,
            None => Vec::new(),
        };
        let runtimes = runtime_statuses(&runtime_states);
        let projects = match &database {
            Some(database) => project_statuses(database)?,
            None => Vec::new(),
        };
        let worktree_discovery = WorktreeDiscoveryDiagnostic::read(database.as_ref())?;
        let worktree_cleanups = match &database {
            Some(database) => database
                .pending_cleanups()?
                .into_iter()
                .map(|cleanup| WorktreeCleanupStatus {
                    resource: cleanup.resource_name,
                    track: cleanup.track,
                    name: cleanup.generated_name,
                    error: cleanup.last_error,
                })
                .collect(),
            None => Vec::new(),
        };
        let recent_errors = match &database {
            Some(database) => database
                .unresolved_job_failures()?
                .into_iter()
                .map(|failure| JobStatusSummary::from_job(failure.job))
                .collect::<Vec<_>>(),
            None => Vec::new(),
        };
        let system_failure = daemon.failure
            || integrations.failure
            || managed_resources.iter().any(|resource| resource.failure)
            || runtimes.iter().any(|runtime| runtime.failure)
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
            worktree_cleanups,
            recent_errors,
            log_directory: paths.logs().to_string(),
        })
    }

    fn has_failure(&self) -> bool {
        self.overall == "failed"
    }

    fn write(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        if output.surface().decorated() {
            return self.write_decorated(output);
        }
        output.line("PV status")?;
        output.line(&format!("Overall: {}", self.overall))?;
        output.line(&format!("Daemon: {}", self.daemon.state))?;
        output.line(&format!(
            "  {DAEMON_REGISTRATION_NAME}: {}",
            self.daemon.registration
        ))?;
        output.line(&format!("  Socket: {}", self.daemon.socket))?;
        output.line("Integrations:")?;
        output.line(&format!("  DNS: {}", self.integrations.dns))?;
        output.line(&format!("  CA: {}", self.integrations.ca))?;
        if let Some(detail) = &self.integrations.ca_detail {
            output.detail(detail)?;
        }
        for report in &self.integrations.browser_ca {
            output.line(&format!(
                "  Browser CA: {} · {}",
                report.database,
                super::ca::trust_state_text(&report.state).1
            ))?;
            if let Some(detail) = report.detail() {
                output.line(&format!("    {detail}"))?;
            }
        }
        output.line(&format!("Logs: {}", self.log_directory))?;
        output.line("Managed Resources:")?;
        if self.managed_resources.is_empty() {
            output.line("  none")?;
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
        if !self.runtimes.is_empty() {
            output.line("Runtimes:")?;
            for runtime in &self.runtimes {
                output.line(&format!(
                    "  {} {} {}",
                    runtime.subject,
                    runtime.status,
                    runtime.message.as_deref().unwrap_or("-"),
                ))?;
            }
        }
        output.line("Projects:")?;
        if self.projects.is_empty() {
            output.line("  none")?;
        } else {
            for project in &self.projects {
                output.line(&format!(
                    "  {} env={} {}",
                    project.display_name(),
                    project.env_status,
                    project.message.as_deref().unwrap_or("-"),
                ))?;
            }
        }
        self.write_worktree_discovery(output)?;
        if !self.worktree_cleanups.is_empty() {
            output.line("Worktree cleanup:")?;
            for cleanup in &self.worktree_cleanups {
                output.line(&format!(
                    "  {} {} {} {}",
                    cleanup.resource,
                    cleanup.track,
                    cleanup.name,
                    cleanup.error.as_deref().unwrap_or("pending"),
                ))?;
            }
        }
        output.line("Recent errors:")?;
        if self.recent_errors.is_empty() {
            output.line("  none")?;
        } else {
            for job in &self.recent_errors {
                output.line(&format!(
                    "  {} {} {} failed at {}: {}",
                    job.id,
                    job.kind,
                    job.scope,
                    job.finished_at.as_deref().unwrap_or(&job.started_at),
                    job.error.as_deref().unwrap_or("-"),
                ))?;
            }
        }

        Ok(())
    }

    fn write_worktree_discovery(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        if self.worktree_discovery.is_empty() {
            return Ok(());
        }
        let decorated = output.surface().decorated();
        if decorated {
            output.section("Worktree discovery")?;
        } else {
            output.line("Worktree discovery:")?;
        }
        for source in &self.worktree_discovery {
            let (mark, severity) = match source.status {
                WorktreeDiscoveryStatus::Partial => (Mark::Warning, "warning"),
                WorktreeDiscoveryStatus::Blocked => (Mark::Failure, "failed"),
            };
            let row = format!("{} {severity}", source.display_name());
            if decorated {
                output.status(mark, row)?;
            } else {
                output.line(&format!("  {row}"))?;
            }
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

    /// The terminal report: the daemon, then one section per area, then the
    /// overall outcome. It carries the same facts as the plain report.
    fn write_decorated(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        output.report_heading("status", None)?;
        output.line("")?;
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
        output.status(mark, Line::default().toned(Tone::Strong, summary.clone()))?;
        let gateway = self
            .runtimes
            .iter()
            .find(|runtime| runtime.subject == "gateway");
        let daemon_line = if let Some(gateway) = gateway.filter(|_| self.daemon.state == "running")
        {
            format!("Daemon {} · Gateway {}", self.daemon.state, gateway.status)
        } else {
            format!("Daemon {}", self.daemon.state)
        };
        output.status(
            gateway.map_or(self.daemon.mark, |gateway| {
                if self.daemon.state != "running" {
                    self.daemon.mark
                } else {
                    gateway.mark
                }
            }),
            Line::default().toned(Tone::Strong, daemon_line),
        )?;
        if self.daemon.state == "running"
            && let Some(message) = gateway.and_then(|gateway| gateway.message.as_deref())
        {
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

        output.section("Integrations")?;
        let integration = |name: &str, state: &str| Line::from(format!("{name:5}  ")).text(state);
        output.status(
            self.integrations.dns_mark,
            integration("DNS", self.integrations.dns),
        )?;
        output.status(
            self.integrations.ca_mark,
            integration("CA", self.integrations.ca),
        )?;
        if let Some(detail) = &self.integrations.ca_detail {
            output.detail(detail)?;
        }

        for report in &self.integrations.browser_ca {
            output.status(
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
                output.detail(detail)?;
            }
        }

        output.section("Managed Resources")?;
        if self.managed_resources.is_empty() {
            output.note("none")?;
        } else {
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
            output.table(&table)?;
            for resource in &self.managed_resources {
                if let Some(message) = &resource.message {
                    output.detail(format!("{} {}: {message}", resource.name, resource.track))?;
                }
            }
        }

        let other_runtimes = self
            .runtimes
            .iter()
            .filter(|runtime| self.daemon.state != "running" || runtime.subject != "gateway")
            .collect::<Vec<_>>();
        if !other_runtimes.is_empty() {
            output.section("Runtimes")?;
            for runtime in other_runtimes {
                output.status(
                    runtime.mark,
                    Line::from(format!("{}  ", runtime.subject)).text(runtime.status),
                )?;
                if let Some(message) = &runtime.message {
                    output.detail(message)?;
                }
            }
        }

        output.section("Projects")?;
        if self.projects.is_empty() {
            output.note("none")?;
        }
        for project in &self.projects {
            output.status(
                project.mark,
                Line::from(format!("{}  env ", project.display_name())).text(project.env_status),
            )?;
            if let Some(message) = &project.message {
                output.detail(message)?;
            }
        }

        self.write_worktree_discovery(output)?;
        if !self.worktree_cleanups.is_empty() {
            output.section("Worktree cleanup")?;
            for cleanup in &self.worktree_cleanups {
                let mark = if cleanup.error.is_some() {
                    Mark::Warning
                } else {
                    Mark::Idle
                };
                output.status(
                    mark,
                    Line::from(format!("{} {}  ", cleanup.resource, cleanup.track))
                        .value(cleanup.name.as_str()),
                )?;
                if let Some(error) = &cleanup.error {
                    output.detail(error)?;
                }
            }
        }

        output.section("Recent errors")?;
        if self.recent_errors.is_empty() {
            output.note("none")?;
        }
        for job in &self.recent_errors {
            output.failure(Line::default().value(job.id.as_str()).text(format!(
                " {} {} failed at {}",
                job.kind,
                job.scope,
                job.finished_at.as_deref().unwrap_or(&job.started_at),
            )))?;
            if let Some(error) = &job.error {
                output.detail(error)?;
            }
        }

        output.line("")?;
        output.status(mark, summary)?;
        output.detail(Line::field("Logs: ", &self.log_directory))?;

        Ok(())
    }
}

#[derive(Serialize)]
struct DaemonStatus {
    state: &'static str,
    registration: &'static str,
    socket: &'static str,
    failure: bool,
    #[serde(skip)]
    mark: Mark,
}

impl DaemonStatus {
    fn read(environment: &impl Environment, paths: &PvPaths) -> Result<Self, ExecuteError> {
        let daemon_registration_path =
            Utf8PathBuf::from_path_buf(environment.daemon_registration_path())
                .map_err(|path| crate::error::CliError::NonUtf8Path { path })?;
        let registration =
            platform::inspect_daemon_registration_file(&daemon_registration_path, None);
        let daemon_registration_file_status = daemon_registration_file_status(&registration);
        let socket_exists = state::fs::path_exists(&paths.daemon_socket());
        let socket = if !socket_exists {
            "missing"
        } else {
            match daemon::health_blocking(paths.clone()) {
                Ok(()) => "healthy",
                Err(error) if super::daemon_connection_denied(&error) => "denied",
                Err(_) => "unhealthy",
            }
        };
        let (state, mark) = match &registration {
            // The operating system refused the connection, as an agent sandbox does, so PV can't
            // tell whether the daemon runs.
            DaemonRegistrationFileState::Missing { .. }
            | DaemonRegistrationFileState::Current { .. }
                if socket == "denied" =>
            {
                ("unknown", Mark::Warning)
            }
            DaemonRegistrationFileState::Missing { .. } if socket == "missing" => {
                ("disabled", Mark::Idle)
            }
            DaemonRegistrationFileState::Missing { .. } if socket == "healthy" => {
                ("socket-only", Mark::Warning)
            }
            DaemonRegistrationFileState::Missing { .. } => ("socket-stale", Mark::Failure),
            DaemonRegistrationFileState::Current { .. } if socket == "healthy" => {
                ("running", Mark::Running)
            }
            DaemonRegistrationFileState::Current { .. } => ("down", Mark::Failure),
            DaemonRegistrationFileState::Stale { .. }
            | DaemonRegistrationFileState::Conflict { .. } => ("repair-required", Mark::Failure),
            DaemonRegistrationFileState::Unreadable { .. } => ("unknown", Mark::Warning),
        };

        Ok(Self {
            state,
            registration: daemon_registration_file_status,
            socket,
            failure: mark == Mark::Failure,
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
    failure: bool,
    #[serde(skip)]
    dns_mark: Mark,
    #[serde(skip)]
    ca_mark: Mark,
}

impl IntegrationStatuses {
    fn read(
        environment: &impl Environment,
        paths: &PvPaths,
        database: Option<&Database>,
    ) -> Result<Self, ExecuteError> {
        let dns_port = match database {
            Some(database) => super::dns::assigned_dns_port(database)?,
            None => None,
        };
        let system_resolver =
            environment.inspect_system_resolver(dns_port.map(ResolverConfig::new).as_ref());
        let (dns, dns_mark) = resolver_status(dns_port, &system_resolver);

        let local_ca =
            platform::inspect_local_ca_files(&paths.ca_certificate(), &paths.ca_private_key());
        let local_metadata = super::ca::metadata_from_local_state(&local_ca);
        let trust = super::ca::trust_state(environment, local_metadata.as_ref());
        let (mut ca, mut ca_mark) = ca_status(&local_ca, &trust);
        #[cfg(target_os = "macos")]
        let ca_detail =
            super::ca::openssl_ca_drift(environment, paths, &trust).map(|(issue, repair)| {
                match repair {
                    Some(repair) => format!("{issue}. Run `{repair}`."),
                    None => issue,
                }
            });
        #[cfg(not(target_os = "macos"))]
        let ca_detail = None;
        if ca_detail.is_some() {
            ca = "repair-required";
            ca_mark = Mark::Failure;
        }
        let browser_ca =
            super::ca::browser_ca_reports(environment, paths, local_metadata.as_ref())?;
        if browser_ca.iter().any(|report| !report.current()) {
            ca_mark = Mark::Failure;
        }

        Ok(Self {
            dns,
            ca,
            ca_detail,
            browser_ca,
            failure: [dns_mark, ca_mark].contains(&Mark::Failure),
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
    failure: bool,
    #[serde(skip)]
    mark: Mark,
}

#[derive(Serialize)]
struct RuntimeStatus {
    subject: String,
    status: &'static str,
    message: Option<String>,
    observed_at: String,
    failure: bool,
    #[serde(skip)]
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
struct JobStatusSummary {
    id: String,
    kind: String,
    scope: String,
    started_at: String,
    finished_at: Option<String>,
    error: Option<String>,
}

impl JobStatusSummary {
    fn from_job(job: JobRecord) -> Self {
        Self {
            id: job.id,
            kind: job.kind,
            scope: job.scope,
            started_at: job.started_at,
            finished_at: job.finished_at,
            error: job.error,
        }
    }
}

fn managed_resource_statuses(
    database: &Database,
    runtime_states: &[RuntimeObservedStateRecord],
) -> Result<Vec<ManagedResourceStatus>, ExecuteError> {
    let runtime_by_resource = runtime_states
        .iter()
        .filter_map(|state| {
            if let RuntimeSubject::Resource { name, track } = &state.subject {
                return Some(((name.as_str(), track.as_str()), state));
            }

            None
        })
        .collect::<std::collections::BTreeMap<_, _>>();

    Ok(database
        .managed_resource_tracks()?
        .into_iter()
        .map(|track| managed_resource_status(track, &runtime_by_resource))
        .collect())
}

fn managed_resource_status(
    track: ManagedResourceTrackRecord,
    runtime_by_resource: &std::collections::BTreeMap<(&str, &str), &RuntimeObservedStateRecord>,
) -> ManagedResourceStatus {
    let observation = runtime_by_resource
        .get(&(track.resource_name.as_str(), track.track.as_str()))
        .copied();
    let runtime_status = observation.map(|state| state.status);
    let status = runtime_status
        .map(runtime_status_label)
        .unwrap_or("not-running");
    let mark = super::runtime_mark(runtime_status);

    ManagedResourceStatus {
        name: track.resource_name,
        track: track.track,
        desired: desired_state_label(track.desired_state),
        status,
        projects: track.usage_count,
        version: track.installed_version,
        message: observation
            .filter(|state| state.status == RuntimeObservedStatus::Failed)
            .and_then(|state| state.message.clone()),
        failure: mark == Mark::Failure,
        mark,
    }
}

fn runtime_statuses(runtime_states: &[RuntimeObservedStateRecord]) -> Vec<RuntimeStatus> {
    runtime_states
        .iter()
        .filter_map(|state| match &state.subject {
            RuntimeSubject::Gateway
            | RuntimeSubject::PhpWorker { .. }
            | RuntimeSubject::PhpRuntimeWorker { .. } => {
                let mark = super::runtime_mark(Some(state.status));
                Some(RuntimeStatus {
                    subject: runtime_subject_label(&state.subject),
                    status: runtime_status_label(state.status),
                    message: state.message.clone(),
                    observed_at: state.observed_at.clone(),
                    failure: mark == Mark::Failure,
                    mark,
                })
            }
            RuntimeSubject::Resource { .. } => None,
        })
        .collect()
}

fn project_statuses(database: &Database) -> Result<Vec<ProjectStatus>, ExecuteError> {
    let mut statuses = Vec::new();

    for project in database.projects()? {
        let observed = database.project_env_observed_state(&project.id)?;
        let status = project_status(project, observed);
        if status.env_status != "rendered" {
            statuses.push(status);
        }
    }

    Ok(statuses)
}

fn project_status(
    project: ProjectRecord,
    observed: Option<state::ProjectEnvObservedStateRecord>,
) -> ProjectStatus {
    let Some(observed) = observed else {
        return ProjectStatus {
            mode: project.mode.as_str(),
            slug: project.slug,
            hostname: project.primary_hostname,
            env_status: "pending",
            message: Some("Project env has not been observed yet".to_string()),
            observed_at: None,
            mark: Mark::Idle,
        };
    };
    let env_status = project_env_status_label(observed.status);
    let mark = match observed.status {
        ProjectEnvObservedStatus::Pending => Mark::Idle,
        ProjectEnvObservedStatus::Rendered => Mark::Success,
        ProjectEnvObservedStatus::Warning => Mark::Warning,
        ProjectEnvObservedStatus::Failed => Mark::Failure,
    };
    let message = if observed.status == ProjectEnvObservedStatus::Warning {
        project_env_warning_message(&observed)
    } else {
        observed.message
    };

    ProjectStatus {
        mode: project.mode.as_str(),
        slug: project.slug,
        hostname: project.primary_hostname,
        env_status,
        message,
        observed_at: Some(observed.observed_at),
        mark,
    }
}

fn project_env_warning_message(observed: &state::ProjectEnvObservedStateRecord) -> Option<String> {
    let ignored = observed
        .warnings
        .iter()
        .filter(|warning| warning.kind == "ignored_php_extension")
        .map(|warning| warning.message.as_str())
        .collect::<Vec<_>>();
    if !ignored.is_empty() {
        return Some(ignored.join("; "));
    }

    observed
        .warnings
        .first()
        .map(|warning| warning.message.clone())
        .or_else(|| observed.message.clone())
}

fn daemon_registration_file_status(state: &DaemonRegistrationFileState) -> &'static str {
    match state {
        DaemonRegistrationFileState::Missing { .. } => "missing",
        DaemonRegistrationFileState::Current { .. } => "current",
        DaemonRegistrationFileState::Stale { .. } => "stale",
        DaemonRegistrationFileState::Conflict { .. } => "conflict",
        DaemonRegistrationFileState::Unreadable { .. } => "unreadable",
    }
}

/// The resolver's state against `pv.db`'s DNS port. Before setup assigns one, nothing is expected.
fn resolver_status(dns_port: Option<u16>, system: &ResolverFileState) -> (&'static str, Mark) {
    match (dns_port, system) {
        (None, _) => ("missing", Mark::Idle),
        (Some(_), ResolverFileState::Current { .. }) => ("current", Mark::Success),
        (Some(_), ResolverFileState::Missing { .. }) => ("missing", Mark::Failure),
        (Some(_), ResolverFileState::Stale { .. }) => ("stale", Mark::Failure),
        (Some(_), ResolverFileState::Conflict { .. }) => ("conflict", Mark::Failure),
        (Some(_), ResolverFileState::Unreadable { .. }) => ("unreadable", Mark::Failure),
    }
}

fn ca_status(state: &CaFileState, trust: &TrustDomainState) -> (&'static str, Mark) {
    match state {
        CaFileState::Missing { .. } => ("missing", Mark::Idle),
        CaFileState::Current { .. } => match trust {
            TrustDomainState::Current { .. } => ("current", Mark::Success),
            TrustDomainState::NotTrusted { .. } => ("not-trusted", Mark::Failure),
            TrustDomainState::Stale { .. } => ("stale", Mark::Failure),
            TrustDomainState::Denied { .. } => ("denied", Mark::Failure),
            TrustDomainState::Unknown { .. } => ("unknown", Mark::Failure),
            TrustDomainState::Unreadable { .. } => ("unreadable", Mark::Failure),
        },
        CaFileState::RepairRequired { .. } => ("repair-required", Mark::Failure),
        CaFileState::Unreadable { .. } => ("unreadable", Mark::Failure),
    }
}

fn runtime_subject_label(subject: &RuntimeSubject) -> String {
    match subject {
        RuntimeSubject::Gateway => "gateway".to_string(),
        RuntimeSubject::PhpWorker { php_track } => format!("worker:{php_track}"),
        RuntimeSubject::PhpRuntimeWorker { php_runtime_key } => {
            format!("worker:{php_runtime_key}")
        }
        RuntimeSubject::Resource { name, track } => format!("{name}:{track}"),
    }
}

fn runtime_status_label(status: RuntimeObservedStatus) -> &'static str {
    match status {
        RuntimeObservedStatus::Pending => "pending",
        RuntimeObservedStatus::Running => "running",
        RuntimeObservedStatus::Degraded => "degraded",
        RuntimeObservedStatus::Failed => "failed",
        RuntimeObservedStatus::Stopped => "stopped",
    }
}

fn desired_state_label(state: ManagedResourceDesiredState) -> &'static str {
    match state {
        ManagedResourceDesiredState::Installed => "installed",
        ManagedResourceDesiredState::Removed => "removed",
    }
}

fn project_env_status_label(status: ProjectEnvObservedStatus) -> &'static str {
    match status {
        ProjectEnvObservedStatus::Pending => "pending",
        ProjectEnvObservedStatus::Rendered => "rendered",
        ProjectEnvObservedStatus::Warning => "warning",
        ProjectEnvObservedStatus::Failed => "failed",
    }
}

fn pv_paths(environment: &impl Environment) -> Result<PvPaths, ExecuteError> {
    let home = environment.home_dir().ok_or(StateError::MissingHome)?;
    let home = Utf8PathBuf::from_path_buf(home).map_err(|path| StateError::NonUtf8Home { path })?;

    Ok(PvPaths::for_home(home))
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::*;
    use crate::output::Surface;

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
                failure: false,
                mark: Mark::Running,
            },
            integrations: IntegrationStatuses {
                dns: "active",
                ca: "trusted",
                ca_detail: None,
                browser_ca: Vec::new(),
                failure: false,
                dns_mark: Mark::Success,
                ca_mark: Mark::Success,
            },
            managed_resources: Vec::new(),
            runtimes: vec![RuntimeStatus {
                subject: "gateway".to_string(),
                status: "running",
                message: None,
                observed_at: "2026-09-26T12:00:00Z".to_string(),
                failure: false,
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
            worktree_cleanups: vec![
                WorktreeCleanupStatus {
                    resource: "mysql".to_string(),
                    track: "8.0".to_string(),
                    name: "acme_feat_app".to_string(),
                    error: Some(
                        "`mysql` track `8.0` isn't installed, so PV can't delete this object; \
                         reinstall the track, or uninstall it with --prune to delete its data"
                            .to_string(),
                    ),
                },
                WorktreeCleanupStatus {
                    resource: "redis".to_string(),
                    track: "8.8".to_string(),
                    name: "acme-feat.cache.".to_string(),
                    error: None,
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
        snapshot.runtimes[0].failure = true;
        snapshot.runtimes[0].mark = Mark::Failure;
        let mut bytes = Vec::new();
        snapshot.write(&mut Output::new(&mut bytes, Surface::terminal(false, 100)))?;
        assert_snapshot!(
            "running_status_shows_gateway_failure",
            String::from_utf8(bytes)?
        );

        Ok(())
    }
}
