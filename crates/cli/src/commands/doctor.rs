use std::io::ErrorKind;

use platform::{
    CaFileState, DAEMON_REGISTRATION_NAME, DaemonRegistrationFileState, ResolverConfig,
    ResolverFileState, TrustDomainState,
};
use resources::{ArtifactManifestCache, app_update};
use serde::Serialize;
use state::{
    Database, JobDiagnosticSubject, PvPaths, RuntimeObservedStateRecord, RuntimeSubject,
    StateError, WorktreeDiscoveryStatus,
};

use super::daemon::{SocketHealth, inspect_daemon};
use super::pv_paths;
use crate::args::DoctorArgs;
use crate::environment::Environment;
use crate::error::{ExecuteError, ExecuteResult};
use crate::helper_release::HelperReleaseMetadata;
use crate::output::{CommandContext, Line, Mark, Output, Tone};

use super::linux_distribution::LinuxDistribution;
use super::worktree_discovery::{
    CLEANUP_PAUSED, PRUNE_DATA, PRUNE_ONLY_DELETED, REPAIR_FIRST, WorktreeDiscoveryDiagnostic,
    path_in_prose,
};

const WORKTREE_DISCOVERY_CHECK: &str = "Worktree discovery";

pub(crate) fn run(args: DoctorArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let report = DoctorReport::read(context.environment)?;
    if args.json {
        context.out.json(&report)?;
    } else {
        report.write(&mut context.out)?;
    }
    if report.count(CheckStatus::Fail) > 0 {
        return Err(ExecuteError::Reported);
    }
    Ok(())
}

/// Read-only diagnostics shared by every output surface.
#[derive(Serialize)]
struct DoctorReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    linux_distribution: Option<LinuxDistribution>,
    sections: [DoctorSection; 3],
}

#[derive(Serialize)]
struct DoctorSection {
    title: &'static str,
    checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    fn read(environment: &dyn Environment) -> ExecuteResult<Self> {
        let paths = pv_paths(environment)?;
        let database = Database::open_read_only(&paths)?;
        let (registration, socket) = inspect_daemon(environment, &paths)?;
        let socket_check = daemon_socket_check(&paths, &registration, socket);
        let last_known_discovery = socket_check.status != CheckStatus::Pass;
        let database = database.as_ref();
        let system = DoctorSection {
            title: "System",
            checks: vec![
                layout_check(&paths),
                database_check(&paths, database),
                privileged_helper_check(environment, &paths),
            ],
        };
        let dns = dns_check(environment, database)?;
        let runtimes = database
            .map(Database::runtime_observed_states)
            .transpose()?;
        let ports = ports_check(environment, runtimes.as_deref().unwrap_or_default());
        let local = super::ca::local_ca(&paths);
        let root = local.root_metadata(&paths);
        let metadata = root.as_ref();
        let trust = super::ca::trust_state(environment, metadata);
        #[cfg(target_os = "macos")]
        let drift = super::ca::openssl_ca_drift(environment, &paths, &trust);
        #[cfg(target_os = "linux")]
        let drift = None;
        let mut routing = DoctorSection {
            title: "Routing",
            checks: vec![dns, ports, ca_check(&paths, &local, trust, drift)],
        };
        let mut daemon = DoctorSection {
            title: "Daemon & jobs",
            checks: vec![
                daemon_registration_check(&registration),
                socket_check,
                recent_jobs_check(database)?,
                runtime_states_check(runtimes.as_deref()),
                manifest_cache_check(&paths),
            ],
        };
        daemon
            .checks
            .extend(worktree_discovery_checks(database, last_known_discovery)?);
        match super::ca::browser_ca_reports(environment, &paths, metadata) {
            Ok(reports) => {
                for report in reports {
                    let mut detail = format!(
                        "{}: {}",
                        report.database,
                        super::ca::trust_state_text(&report.state).1
                    );
                    if let Some(message) = report.detail() {
                        detail.push_str(": ");
                        detail.push_str(message);
                    }
                    routing.checks.push(if report.current() {
                        DoctorCheck::pass("Browser CA trust", detail)
                    } else {
                        DoctorCheck::fail("Browser CA trust", detail, "pv ca:trust")
                    });
                }
            }
            Err(error) => routing.checks.push(DoctorCheck::fail(
                "Browser CA trust",
                error.to_string(),
                "pv ca:trust",
            )),
        }

        Ok(Self {
            linux_distribution: cfg!(target_os = "linux")
                .then(|| LinuxDistribution::read(environment)),
            sections: [system, routing, daemon],
        })
    }

    fn checks(&self) -> impl Iterator<Item = &DoctorCheck> {
        self.sections
            .iter()
            .flat_map(|section| section.checks.iter())
    }

    fn count(&self, status: CheckStatus) -> usize {
        self.checks().filter(|check| check.status == status).count()
    }

    fn write(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        let decorated = output.surface.decorated;
        let name_width = self
            .checks()
            .map(|check| check.name.chars().count())
            .max()
            .unwrap_or(0);
        output.report_heading("doctor", Some("PV doctor"))?;
        if let Some(distribution) = &self.linux_distribution {
            distribution.write(output)?;
        }
        for section in &self.sections {
            if decorated {
                output.section(section.title)?;
            } else {
                output.line("")?;
                output.line(section.title)?;
            }
            for check in &section.checks {
                if decorated {
                    let message_tone = match check.status {
                        CheckStatus::Pass => Tone::Dim,
                        CheckStatus::Warn | CheckStatus::Fail => Tone::Plain,
                    };
                    let label = Line::from(format!("{:name_width$}  ", check.name));
                    let message = if check.name == WORKTREE_DISCOVERY_CHECK {
                        label.prose_with_quoted_values(&check.message, message_tone)
                    } else {
                        label.toned(message_tone, check.message.as_str())
                    };
                    output.status(check.status.mark(), message)?;
                } else {
                    output.line(&format!(
                        "[{}] {}: {}",
                        check.status.as_str(),
                        check.name,
                        check.message
                    ))?;
                }
                if let Some(detail) = &check.detail {
                    if check.name == WORKTREE_DISCOVERY_CHECK {
                        output
                            .detail(Line::default().prose_with_quoted_values(detail, Tone::Dim))?;
                    } else {
                        output.detail(detail)?;
                    }
                }
                if let Some(repair) = &check.repair {
                    output.hint("repair", repair)?;
                }
                if let Some(preview) = &check.preview {
                    output.hint("preview", preview)?;
                }
            }
        }

        let passed = self.count(CheckStatus::Pass);
        let warnings = self.count(CheckStatus::Warn);
        let failures = self.count(CheckStatus::Fail);
        if !decorated {
            output.line(&format!(
                "Summary: {passed} passed, {warnings} warning(s), {failures} failed"
            ))?;
            return Ok(());
        }
        let mark = self
            .checks()
            .map(|check| check.status)
            .max()
            .map_or(Mark::Success, CheckStatus::mark);
        let warning_noun = if warnings == 1 { "warning" } else { "warnings" };
        output.line("")?;
        let summary = if failures == 0 && warnings == 0 {
            format!("All {passed} checks passed · 0 warnings · 0 failed")
        } else {
            format!("{failures} failed · {warnings} {warning_noun} · {passed} passed")
        };
        output.status(mark, summary)?;

        Ok(())
    }
}

fn privileged_helper_check(environment: &dyn Environment, paths: &PvPaths) -> DoctorCheck {
    let name = "Privileged helper";
    let reinstall = |message| DoctorCheck::fail(name, message, "reinstall PV, then run `pv setup`");
    let version = match app_update::current_version() {
        Ok(version) => version,
        Err(error) => {
            return reinstall(format!(
                "could not determine the active PV version: {error}"
            ));
        }
    };
    let expected = match HelperReleaseMetadata::read(&paths.app_release_helper(version.as_str())) {
        Ok(expected) => expected,
        Err(error) => {
            return reinstall(format!(
                "active release helper metadata is invalid: {error}"
            ));
        }
    };
    match environment.privileged_helper_status() {
        Ok(status) => {
            let identity = format!("version {} with protocol {}", status.version, status.protocol_version);
            if expected.matches_status(&status) {
                DoctorCheck::pass(name,format!("available at {identity}"))
            } else {
                DoctorCheck::fail(name,format!("{identity} is incompatible"),"pv setup")
            }
        }
        Err(platform::PlatformError::PrivilegedHelperAuthentication(message)) => {
            DoctorCheck::fail(
                name,
                "helper belongs to a different account",
                "use the original installing account to run pv uninstall; otherwise perform manual administrator recovery",
            )
            .with_detail(message)
        }
        Err(error) => DoctorCheck::fail(
            name,
            "helper is unavailable or incompatible",
            "pv setup",
        )
        .with_detail(error.to_string()),
    }
}

/// Ordered from best to worst, so the worst check decides the summary.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

impl CheckStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }

    const fn mark(self) -> Mark {
        match self {
            Self::Pass => Mark::Success,
            Self::Warn => Mark::Warning,
            Self::Fail => Mark::Failure,
        }
    }
}

#[derive(Serialize)]
struct DoctorCheck {
    status: CheckStatus,
    name: &'static str,
    message: String,
    detail: Option<String>,
    repair: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<String>,
}

impl DoctorCheck {
    fn new(status: CheckStatus, name: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            name,
            message: message.into(),
            detail: None,
            repair: None,
            preview: None,
        }
    }

    fn pass(name: &'static str, message: impl Into<String>) -> Self {
        Self::new(CheckStatus::Pass, name, message)
    }

    fn warn(name: &'static str, message: impl Into<String>, repair: Option<&'static str>) -> Self {
        Self {
            repair: repair.map(str::to_owned),
            ..Self::new(CheckStatus::Warn, name, message)
        }
    }

    fn fail(name: &'static str, message: impl Into<String>, repair: impl Into<String>) -> Self {
        Self {
            repair: Some(repair.into()),
            ..Self::failure(name, message)
        }
    }

    fn failure(name: &'static str, message: impl Into<String>) -> Self {
        Self::new(CheckStatus::Fail, name, message)
    }

    fn missing_database(name: &'static str) -> Self {
        Self::warn(name, "skipped because pv.db is missing", Some("pv setup"))
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

fn layout_check(paths: &PvPaths) -> DoctorCheck {
    match state::fs::inspect_layout(paths) {
        Ok(count) => DoctorCheck::pass(
            "State layout",
            format!("{count} PV-owned directories have user-only permissions"),
        ),
        Err(error) => {
            let repair = match &error {
                StateError::UnexpectedOwner { .. } => {
                    "Restore ownership to your account, then run `pv setup`"
                }
                StateError::Filesystem { source, .. }
                    if source.kind() == ErrorKind::NotADirectory =>
                {
                    "Move the conflicting file aside, then run `pv setup`"
                }
                StateError::Filesystem { path, source }
                    if source.kind() == ErrorKind::NotFound && path.is_symlink() =>
                {
                    "Restore the symlink target or move the link aside, then run `pv setup`"
                }
                StateError::Filesystem { path, source }
                    if source.kind() == ErrorKind::NotFound && path == paths.root() =>
                {
                    return DoctorCheck::fail(
                        "State layout",
                        "missing ~/.pv state directory",
                        "pv setup",
                    )
                    .with_detail(format!("path: {path}"));
                }
                _ => "pv setup",
            };
            DoctorCheck::fail(
                "State layout",
                "state layout could not be inspected safely",
                repair,
            )
            .with_detail(error.to_string())
        }
    }
}

fn database_check(paths: &PvPaths, database: Option<&Database>) -> DoctorCheck {
    let Some(database) = database else {
        return DoctorCheck::fail("Database", "pv.db is missing", "pv setup")
            .with_detail(format!("path: {}", paths.db()));
    };

    match database.inspect() {
        Ok(inspection) => DoctorCheck::pass(
            "Database",
            format!(
                "read-only open succeeded; {} migrations applied",
                inspection.migrations.len()
            ),
        ),
        Err(error) => DoctorCheck::fail("Database", "pv.db could not be inspected", "pv setup")
            .with_detail(error.to_string()),
    }
}

fn daemon_registration_check(state: &DaemonRegistrationFileState) -> DoctorCheck {
    let name = if cfg!(target_os = "linux") {
        "Daemon service"
    } else {
        "Daemon LaunchAgent"
    };
    let failed = |reason: &str, repair| {
        DoctorCheck::fail(name, format!("{DAEMON_REGISTRATION_NAME} {reason}"), repair)
    };
    let enable = "pv daemon:enable";
    match state {
        DaemonRegistrationFileState::Current { path, .. } => {
            let check = if platform::daemon_registration_enabled(path) {
                DoctorCheck::pass(
                    name,
                    format!("PV-owned {DAEMON_REGISTRATION_NAME} is installed"),
                )
            } else {
                failed("is installed but not enabled", enable)
            };
            check.with_detail(format!("path: {path}"))
        }
        DaemonRegistrationFileState::Missing { path } => {
            failed("is missing", enable).with_detail(format!("path: {path}"))
        }
        DaemonRegistrationFileState::Stale { path, .. } => {
            failed("is PV-owned but stale", "pv daemon:restart")
                .with_detail(format!("path: {path}"))
        }
        DaemonRegistrationFileState::Conflict { path } => {
            failed("file is not PV-owned", enable).with_detail(format!("path: {path}"))
        }
        DaemonRegistrationFileState::Unreadable { path, message } => {
            failed("file could not be inspected", enable).with_detail(format!("{path}: {message}"))
        }
    }
}

fn daemon_socket_check(
    paths: &PvPaths,
    registration: &DaemonRegistrationFileState,
    health: SocketHealth,
) -> DoctorCheck {
    let repair = match registration {
        DaemonRegistrationFileState::Current { .. } => "pv daemon:restart",
        _ => "pv daemon:enable",
    };

    let socket = paths.daemon_socket();
    let name = "Daemon socket";
    match health {
        SocketHealth::Missing => DoctorCheck::fail(name, "daemon socket is missing", repair)
            .with_detail(format!("path: {socket}")),
        SocketHealth::Healthy => DoctorCheck::pass(name, "daemon answered health check")
            .with_detail(format!("path: {socket}")),
        SocketHealth::Denied => DoctorCheck::warn(
            name,
            "permission to connect to the daemon socket was denied, as inside an agent sandbox",
            None,
        )
        .with_detail(format!(
            "path: {socket}; run `pv doctor` outside the sandbox, or allow this socket in its settings"
        )),
        SocketHealth::Unhealthy(error) => DoctorCheck::fail(
            name,
            "daemon socket is present but daemon did not answer health check",
            repair,
        )
        .with_detail(format!("path: {socket}; error: {error}")),
    }
}

fn dns_check(
    environment: &dyn Environment,
    database: Option<&Database>,
) -> ExecuteResult<DoctorCheck> {
    let fail = |message| DoctorCheck::fail("DNS config", message, "pv setup");
    let Some(port) = super::dns::assigned_dns_port(database)? else {
        return Ok(fail("no DNS port is assigned"));
    };
    let resolver = environment.inspect_system_resolver(Some(&ResolverConfig::new(port)));
    let check = match resolver {
        ResolverFileState::Current { port, .. } => {
            DoctorCheck::pass("DNS config", format!("system resolver uses port {port}"))
        }
        ResolverFileState::Missing { path } => {
            fail("system resolver config is missing").with_detail(format!("path: {path}"))
        }
        ResolverFileState::Stale { path, .. } => {
            fail("system resolver config is PV-owned but stale")
                .with_detail(format!("path: {path}"))
        }
        ResolverFileState::Conflict { path } => {
            fail("system resolver config is not PV-owned").with_detail(format!("path: {path}"))
        }
        ResolverFileState::Unreadable { path, message } => {
            fail("system resolver config could not be inspected")
                .with_detail(format!("{path}: {message}"))
        }
    };

    // PV's own routing can be right while the host still bypasses systemd-resolved.
    if matches!(check.status, CheckStatus::Pass)
        && cfg!(target_os = "linux")
        && let Err(error) = environment.check_linux_resolved_stub()
    {
        return Ok(DoctorCheck::warn("DNS config", error.to_string(), None));
    }
    Ok(check)
}

fn ca_check(
    paths: &PvPaths,
    local: &CaFileState,
    trust: TrustDomainState,
    drift: Option<(String, Option<&'static str>)>,
) -> DoctorCheck {
    let store = super::ca::SYSTEM_STORE_LABEL;
    let name = "Local CA trust";
    if let Some((issue, repair)) = drift {
        return DoctorCheck {
            repair: repair.map(str::to_owned),
            ..DoctorCheck::failure(name, issue)
        };
    }
    let files = |message| DoctorCheck::fail("Local CA files", message, "pv ca:trust");
    let metadata = match local {
        CaFileState::Current(metadata) => metadata,
        CaFileState::Missing => {
            return files("local CA files are missing").with_detail(format!(
                "root: {}, intermediate: {}, signing key: {}",
                paths.ca_certificate(),
                paths.ca_intermediate_certificate(),
                paths.ca_intermediate_key()
            ));
        }
        CaFileState::RepairRequired(reason) => {
            return files("local CA files require repair").with_detail(format!("reason: {reason}"));
        }
        CaFileState::Unreadable { path, message } => {
            return files("local CA files could not be inspected")
                .with_detail(format!("{path}: {message}"));
        }
    };
    match trust {
        TrustDomainState::Current { .. } => DoctorCheck::pass(
            name,
            format!("system trust matches fingerprint {}", metadata.fingerprint),
        ),
        TrustDomainState::NotTrusted { fingerprint } => DoctorCheck::fail(
            name,
            format!("local CA is not trusted in the {store}"),
            "pv ca:trust",
        )
        .with_detail(format!("fingerprint: {fingerprint}")),
        TrustDomainState::Stale {
            actual_fingerprint, ..
        } => DoctorCheck::fail(
            name,
            format!("{store} has stale PV CA trust"),
            "pv ca:trust",
        )
        .with_detail(format!("actual fingerprint: {actual_fingerprint}")),
        TrustDomainState::Denied { fingerprint } => DoctorCheck::fail(
            name,
            format!("{store} denies PV CA trust"),
            if cfg!(target_os = "macos") {
                "pv ca:untrust"
            } else {
                "pv ca:trust"
            },
        )
        .with_detail(format!("fingerprint: {fingerprint}")),
        TrustDomainState::Unknown { reason } => {
            DoctorCheck::failure(name, format!("{store} trust could not be determined"))
                .with_detail(reason)
        }
        TrustDomainState::Unreadable { message } => {
            DoctorCheck::failure(name, format!("{store} trust could not be inspected"))
                .with_detail(message)
        }
    }
}

fn recent_jobs_check(database: Option<&Database>) -> ExecuteResult<DoctorCheck> {
    let Some(database) = database else {
        return Ok(DoctorCheck::missing_database("Recent jobs"));
    };
    let failed = database.unresolved_job_failures()?;

    if failed.is_empty() {
        return Ok(DoctorCheck::pass(
            "Recent jobs",
            "no unresolved failed jobs",
        ));
    }

    let repair = repair_for_job_subject(&failed[0].subject);
    Ok(DoctorCheck::fail(
        "Recent jobs",
        format!("{} unresolved failed job(s)", failed.len()),
        repair,
    )
    .with_detail(
        failed
            .into_iter()
            .map(|failure| {
                let job = failure.job;
                format!(
                    "{} {} {} at {}: {}",
                    job.id,
                    job.kind,
                    job.scope,
                    job.finished_at.as_deref().unwrap_or(&job.started_at),
                    job.error.unwrap_or_else(|| "failed".to_string())
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
    ))
}

fn repair_for_job_subject(subject: &JobDiagnosticSubject) -> String {
    match subject {
        JobDiagnosticSubject::UpdateAssessment => "pv update".to_owned(),
        JobDiagnosticSubject::Other { kind, scope } if kind == "update" && scope == "php" => {
            "pv php:update".to_owned()
        }
        JobDiagnosticSubject::Resource(resource) if resource.resource_name == "composer" => {
            "pv composer:install".to_owned()
        }
        JobDiagnosticSubject::Resource(resource)
            if matches!(
                resource.resource_name.as_str(),
                "mailpit" | "mysql" | "postgres" | "redis" | "rustfs"
            ) =>
        {
            format!("pv {}:install {}", resource.resource_name, resource.track)
        }
        JobDiagnosticSubject::SystemReconciliation
        | JobDiagnosticSubject::GatewayRuntime
        | JobDiagnosticSubject::Project(_)
        | JobDiagnosticSubject::Resource(_)
        | JobDiagnosticSubject::Other { .. } => "pv daemon:restart".to_owned(),
    }
}

/// Whether the Gateway has ports 80 and 443, from its latest observation. On Linux it also needs
/// PV's kernel setting.
fn ports_check(
    environment: &dyn Environment,
    states: &[RuntimeObservedStateRecord],
) -> DoctorCheck {
    const NAME: &str = "Ports 80 and 443";
    #[cfg(target_os = "linux")]
    match environment.inspect_unprivileged_ports() {
        platform::UnprivilegedPortsState::Current => {}
        platform::UnprivilegedPortsState::Missing => {
            return DoctorCheck::fail(
                NAME,
                "PV's kernel setting for ports 80 and 443 is missing",
                "pv setup",
            );
        }
        platform::UnprivilegedPortsState::Overridden { value, files } => {
            return DoctorCheck::fail(
                NAME,
                format!("the kernel still keeps ports below {value} from PV"),
                "remove or change those files, then run `pv setup`",
            )
            .with_detail(format!(
                "set by: {}",
                files
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        platform::UnprivilegedPortsState::Unreadable { message } => {
            return DoctorCheck::warn(
                NAME,
                format!("PV's kernel setting could not be read: {message}"),
                None,
            );
        }
    }
    // The Gateway's own failure shows under "Runtime states"; this check only names the programs
    // holding the ports when that failure says others hold them. Otherwise the ports are PV's: the
    // daemon and a running or failed Gateway keep them.
    let ports_held_by_others = RuntimeSubject::Gateway
        .failure_message(states)
        .is_some_and(daemon::gateway_failure_is_port_conflict);
    if !ports_held_by_others {
        return DoctorCheck::pass(NAME, "no conflict reported");
    }
    let conflicts = match environment.inspect_low_ports() {
        Ok(inspection) => inspection
            .ports
            .iter()
            .filter(|port| !port.available)
            .map(platform::LowPortState::conflict_message)
            .collect::<Vec<_>>(),
        Err(error) => {
            return DoctorCheck::warn(
                NAME,
                format!("the programs holding them are unknown: {error}"),
                Some("pv setup"),
            );
        }
    };
    if conflicts.is_empty() {
        return DoctorCheck::pass(NAME, "no other program holds them");
    }

    DoctorCheck::fail(
        NAME,
        "another program holds them; free them, then restart PV's daemon",
        "pv daemon:restart",
    )
    .with_detail(conflicts.join(" "))
}

fn runtime_states_check(states: Option<&[RuntimeObservedStateRecord]>) -> DoctorCheck {
    let Some(states) = states else {
        return DoctorCheck::missing_database("Runtime states");
    };
    let failures = states
        .iter()
        .filter(|state| super::runtime_mark(Some(state.status)) == Mark::Failure)
        .map(|state| {
            format!(
                "{} {}",
                super::runtime_subject_label(&state.subject),
                state.message.as_deref().unwrap_or(state.status.as_str())
            )
        })
        .collect::<Vec<_>>();
    if failures.is_empty() {
        return DoctorCheck::pass(
            "Runtime states",
            "no degraded or failed runtime observations",
        );
    }

    DoctorCheck::fail(
        "Runtime states",
        format!(
            "{} degraded or failed runtime observation(s)",
            failures.len()
        ),
        "pv daemon:restart",
    )
    .with_detail(failures.join("; "))
}

fn manifest_cache_check(paths: &PvPaths) -> DoctorCheck {
    let cache = match ArtifactManifestCache::for_machine(paths) {
        Ok(cache) => cache,
        Err(error) => {
            return DoctorCheck::warn(
                "Artifact manifest cache",
                error.to_string(),
                Some("pv setup"),
            );
        }
    };
    let manifest_path = cache.path();
    if manifest_path.exists() {
        return DoctorCheck::pass("Artifact manifest cache", "cached manifest is present")
            .with_detail(format!("path: {manifest_path}"));
    }

    DoctorCheck::warn(
        "Artifact manifest cache",
        "cached artifact manifest is missing",
        Some("pv setup"),
    )
    .with_detail(format!("path: {manifest_path}"))
}

fn worktree_discovery_checks(
    database: Option<&Database>,
    last_known: bool,
) -> ExecuteResult<Vec<DoctorCheck>> {
    let mut checks = Vec::new();
    for source in WorktreeDiscoveryDiagnostic::read(database)? {
        let status = match source.status {
            WorktreeDiscoveryStatus::Partial => CheckStatus::Warn,
            WorktreeDiscoveryStatus::Blocked => CheckStatus::Fail,
        };
        for issue in &source.issues {
            let name = source.display_name();
            let (message, detail) = if status == CheckStatus::Fail {
                (
                    format!("{name} could not read {}", path_in_prose(&issue.path)),
                    "Restore access to the registration directory.".to_owned(),
                )
            } else {
                let path = path_in_prose(&issue.display_path);
                let mut detail = format!("{}. {CLEANUP_PAUSED}", issue.reason.reason());
                if issue.repair.is_some() {
                    detail.push_str(&format!(
                        " {REPAIR_FIRST} Before pruning, run the preview command. {PRUNE_ONLY_DELETED} {PRUNE_DATA}"
                    ));
                }
                (format!("{name} skipped {path}"), detail)
            };
            let detail = if last_known {
                format!("{} {detail}", source.last_known())
            } else {
                detail
            };
            checks.push(DoctorCheck {
                status,
                name: WORKTREE_DISCOVERY_CHECK,
                message,
                detail: Some(detail),
                repair: issue.repair.clone(),
                preview: issue
                    .repair
                    .as_ref()
                    .map(|_| source.prune_preview_command()),
            });
        }
    }
    Ok(checks)
}
