use std::process::ExitCode;

use camino::Utf8PathBuf;
use platform::{
    CaFileState, DAEMON_REGISTRATION_NAME, DaemonRegistrationFileState, LocalCaMetadata,
    ResolverConfig, ResolverFileState, TrustDomainState,
};
use self_update::AppUpdateVersion;
use serde::Serialize;
use state::{
    Database, JobDiagnosticSubject, PvPaths, RuntimeObservedStatus, RuntimeSubject, StateError,
    WorktreeDiscoveryStatus,
};

use crate::args::DoctorArgs;
use crate::environment::Environment;
use crate::error::CliError;
use crate::error::ExecuteError;
use crate::helper_release::HelperReleaseMetadata;
use crate::output::{Line, Mark, Output, Streams, Tone};

use super::linux_distribution::LinuxDistribution;
use super::worktree_discovery::{
    CLEANUP_PAUSED, PRUNE_DATA, PRUNE_ONLY_DELETED, REPAIR_FIRST, WorktreeDiscoveryDiagnostic,
    path_in_prose,
};

const WORKTREE_DISCOVERY_CHECK: &str = "Worktree discovery";

pub(crate) fn run(
    args: DoctorArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let report = DoctorReport::read(environment)?;
    let exit_code = if report.has_failures() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };
    if args.json {
        streams.out.json(&report)?;

        return Ok(exit_code);
    }
    report.write(&mut streams.out)?;

    Ok(exit_code)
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
    fn read(environment: &impl Environment) -> Result<Self, ExecuteError> {
        let paths = pv_paths(environment)?;
        let database = Database::open_read_only(&paths)?;
        let daemon_registration_path = daemon_registration_path(environment)?;
        let registration =
            platform::inspect_daemon_registration_file(&daemon_registration_path, None);
        let socket_check = daemon_socket_check(&paths, &registration);
        let last_known_discovery = socket_check.status != CheckStatus::Pass;
        let mut sections = [
            DoctorSection {
                title: "System",
                checks: vec![
                    layout_check(&paths),
                    database_check(&paths, database.as_ref()),
                    privileged_helper_check(environment, &paths),
                ],
            },
            DoctorSection {
                title: "Routing",
                checks: vec![
                    dns_check(environment, database.as_ref())?,
                    ports_check(environment, database.as_ref())?,
                    ca_check(environment, &paths),
                ],
            },
            DoctorSection {
                title: "Daemon & jobs",
                checks: vec![
                    daemon_registration_check(&registration),
                    socket_check,
                    recent_jobs_check(database.as_ref())?,
                    runtime_states_check(database.as_ref())?,
                    manifest_cache_check(&paths),
                ],
            },
        ];
        sections[2].checks.extend(worktree_discovery_checks(
            database.as_ref(),
            last_known_discovery,
        )?);

        let local =
            platform::inspect_local_ca_files(&paths.ca_certificate(), &paths.ca_private_key());
        let metadata = metadata_from_local_ca(&local);
        match super::ca::browser_ca_reports(environment, &paths, metadata.as_ref()) {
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
                    sections[1].checks.push(if report.current() {
                        DoctorCheck::pass("Browser CA trust", detail)
                    } else {
                        DoctorCheck::fail("Browser CA trust", detail, "pv ca:trust")
                    });
                }
            }
            Err(error) => sections[1].checks.push(DoctorCheck::fail(
                "Browser CA trust",
                error.to_string(),
                "pv ca:trust",
            )),
        }

        Ok(Self {
            linux_distribution: cfg!(target_os = "linux")
                .then(|| LinuxDistribution::read(environment)),
            sections,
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

    fn has_failures(&self) -> bool {
        self.count(CheckStatus::Fail) > 0
    }

    fn write(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        let decorated = output.surface().decorated();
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

fn privileged_helper_check(environment: &impl Environment, paths: &PvPaths) -> DoctorCheck {
    let version = match AppUpdateVersion::current() {
        Ok(version) => version,
        Err(error) => {
            return DoctorCheck::fail(
                "Privileged helper",
                format!("could not determine the active PV version: {error}"),
                "reinstall PV, then run `pv setup`",
            );
        }
    };
    let expected = match HelperReleaseMetadata::read(&paths.app_release_helper(version.as_str())) {
        Ok(expected) => expected,
        Err(error) => {
            return DoctorCheck::fail(
                "Privileged helper",
                format!("active release helper metadata is invalid: {error}"),
                "reinstall PV, then run `pv setup`",
            );
        }
    };
    let expected_version = expected.version();
    let expected_protocol = expected.protocol_version();
    match environment.privileged_helper_status() {
        Ok(status)
            if status.version == expected_version
                && status.protocol_version == expected_protocol =>
        {
            DoctorCheck::pass(
                "Privileged helper",
                format!(
                    "available at version {} with protocol {}",
                    status.version, status.protocol_version
                ),
            )
        }
        Ok(status) => DoctorCheck::fail(
            "Privileged helper",
            format!(
                "version {} with protocol {} is incompatible",
                status.version, status.protocol_version
            ),
            "pv setup",
        ),
        Err(platform::PlatformError::PrivilegedHelperAuthentication(message)) => {
            DoctorCheck::fail(
                "Privileged helper",
                "helper belongs to a different account",
                "use the original installing account to run pv uninstall; otherwise perform manual administrator recovery",
            )
            .with_detail(message)
        }
        Err(error) => DoctorCheck::fail(
            "Privileged helper",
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
    fn pass(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Pass,
            name,
            message: message.into(),
            detail: None,
            repair: None,
            preview: None,
        }
    }

    fn warn(name: &'static str, message: impl Into<String>, repair: Option<&'static str>) -> Self {
        Self {
            status: CheckStatus::Warn,
            name,
            message: message.into(),
            detail: None,
            repair: repair.map(str::to_owned),
            preview: None,
        }
    }

    fn fail(name: &'static str, message: impl Into<String>, repair: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Fail,
            name,
            message: message.into(),
            detail: None,
            repair: Some(repair.into()),
            preview: None,
        }
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

fn layout_check(paths: &PvPaths) -> DoctorCheck {
    if !state::fs::path_exists(paths.root()) {
        return DoctorCheck::fail("State layout", "missing ~/.pv state directory", "pv setup")
            .with_detail(format!("path: {}", paths.root()));
    }

    match state::fs::inspect_layout(paths) {
        Ok(entries) => DoctorCheck::pass(
            "State layout",
            format!(
                "{} PV-owned directories have user-only permissions",
                entries.len()
            ),
        ),
        Err(error) => DoctorCheck::fail(
            "State layout",
            "state layout could not be inspected safely",
            "pv setup",
        )
        .with_detail(error.to_string()),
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
    match state {
        DaemonRegistrationFileState::Current { path, .. }
            if !platform::daemon_registration_enabled(path) =>
        {
            DoctorCheck::fail(
                name,
                format!("{DAEMON_REGISTRATION_NAME} is installed but not enabled"),
                "pv daemon:enable",
            )
            .with_detail(format!("path: {path}"))
        }
        DaemonRegistrationFileState::Current { path, .. } => DoctorCheck::pass(
            name,
            format!("PV-owned {DAEMON_REGISTRATION_NAME} is installed"),
        )
        .with_detail(format!("path: {path}")),
        DaemonRegistrationFileState::Missing { path } => DoctorCheck::fail(
            name,
            format!("{DAEMON_REGISTRATION_NAME} is missing"),
            "pv daemon:enable",
        )
        .with_detail(format!("path: {path}")),
        DaemonRegistrationFileState::Stale { path, .. } => DoctorCheck::fail(
            name,
            format!("{DAEMON_REGISTRATION_NAME} is PV-owned but stale"),
            "pv daemon:restart",
        )
        .with_detail(format!("path: {path}")),
        DaemonRegistrationFileState::Conflict { path } => DoctorCheck::fail(
            name,
            format!("{DAEMON_REGISTRATION_NAME} file is not PV-owned"),
            "pv daemon:enable",
        )
        .with_detail(format!("path: {path}")),
        DaemonRegistrationFileState::Unreadable { path, message } => DoctorCheck::fail(
            name,
            format!("{DAEMON_REGISTRATION_NAME} file could not be inspected"),
            "pv daemon:enable",
        )
        .with_detail(format!("{path}: {message}")),
    }
}

fn daemon_socket_check(paths: &PvPaths, registration: &DaemonRegistrationFileState) -> DoctorCheck {
    let repair = match registration {
        DaemonRegistrationFileState::Current { .. } => "pv daemon:restart",
        _ => "pv daemon:enable",
    };

    if !state::fs::path_exists(&paths.daemon_socket()) {
        return DoctorCheck::fail("Daemon socket", "daemon socket is missing", repair)
            .with_detail(format!("path: {}", paths.daemon_socket()));
    }

    match daemon::health_blocking(paths.clone()) {
        Ok(()) => DoctorCheck::pass("Daemon socket", "daemon answered health check")
            .with_detail(format!("path: {}", paths.daemon_socket())),
        Err(error) if super::daemon_connection_denied(&error) => DoctorCheck::warn(
            "Daemon socket",
            "permission to connect to the daemon socket was denied, as inside an agent sandbox",
            None,
        )
        .with_detail(format!(
            "path: {}; run `pv doctor` outside the sandbox, or allow this socket in its settings",
            paths.daemon_socket()
        )),
        Err(error) => DoctorCheck::fail(
            "Daemon socket",
            "daemon socket is present but daemon did not answer health check",
            repair,
        )
        .with_detail(format!("path: {}; error: {error}", paths.daemon_socket())),
    }
}

fn dns_check(
    environment: &impl Environment,
    database: Option<&Database>,
) -> Result<DoctorCheck, ExecuteError> {
    let dns_port = match database {
        Some(database) => super::dns::assigned_dns_port(database)?,
        None => None,
    };
    let Some(dns_port) = dns_port else {
        return Ok(DoctorCheck::fail(
            "DNS config",
            "no DNS port is assigned",
            "pv setup",
        ));
    };
    let system = environment.inspect_system_resolver(Some(&ResolverConfig::new(dns_port)));

    let check = match &system {
        ResolverFileState::Current { port, .. } => {
            DoctorCheck::pass("DNS config", format!("system resolver uses port {port}"))
        }
        ResolverFileState::Missing { path } => DoctorCheck::fail(
            "DNS config",
            "system resolver config is missing",
            "pv setup",
        )
        .with_detail(format!("path: {path}")),
        ResolverFileState::Stale { path, .. } => DoctorCheck::fail(
            "DNS config",
            "system resolver config is PV-owned but stale",
            "pv setup",
        )
        .with_detail(format!("path: {path}")),
        ResolverFileState::Conflict { path } => DoctorCheck::fail(
            "DNS config",
            "system resolver config is not PV-owned",
            "pv setup",
        )
        .with_detail(format!("path: {path}")),
        ResolverFileState::Unreadable { path, message } => DoctorCheck::fail(
            "DNS config",
            "system resolver config could not be inspected",
            "pv setup",
        )
        .with_detail(format!("{path}: {message}")),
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

fn ca_check(environment: &impl Environment, paths: &PvPaths) -> DoctorCheck {
    let store = super::ca::SYSTEM_STORE_LABEL;
    let local_ca =
        platform::inspect_local_ca_files(&paths.ca_certificate(), &paths.ca_private_key());
    let local_metadata = metadata_from_local_ca(&local_ca);
    let trust = ca_trust_state(environment, local_metadata.as_ref());

    match (&local_ca, &trust) {
        (CaFileState::Current { metadata, .. }, TrustDomainState::Current { .. }) => {
            DoctorCheck::pass(
                "Local CA trust",
                format!("system trust matches fingerprint {}", metadata.fingerprint),
            )
        }
        (CaFileState::Current { .. }, TrustDomainState::NotTrusted { fingerprint }) => {
            DoctorCheck::fail(
                "Local CA trust",
                format!("local CA is not trusted in the {store}"),
                "pv ca:trust",
            )
            .with_detail(format!("fingerprint: {fingerprint}"))
        }
        (
            CaFileState::Current { .. },
            TrustDomainState::Stale {
                actual_fingerprint, ..
            },
        ) => DoctorCheck::fail(
            "Local CA trust",
            format!("{store} has stale PV CA trust"),
            "pv ca:trust",
        )
        .with_detail(format!("actual fingerprint: {actual_fingerprint}")),
        (CaFileState::Current { .. }, TrustDomainState::Denied { fingerprint }) => {
            DoctorCheck::fail(
                "Local CA trust",
                format!("{store} denies PV CA trust"),
                "pv ca:trust",
            )
            .with_detail(format!("fingerprint: {fingerprint}"))
        }
        (CaFileState::Current { .. }, TrustDomainState::Unknown { reason }) => DoctorCheck::fail(
            "Local CA trust",
            format!("{store} trust could not be determined"),
            "pv ca:trust",
        )
        .with_detail(reason.clone()),
        (CaFileState::Current { .. }, TrustDomainState::Unreadable { message }) => {
            DoctorCheck::fail(
                "Local CA trust",
                format!("{store} trust could not be inspected"),
                "pv ca:trust",
            )
            .with_detail(message.clone())
        }
        (
            CaFileState::Missing {
                certificate_path,
                private_key_path,
            },
            _,
        ) => DoctorCheck::fail(
            "Local CA files",
            "local CA files are missing",
            "pv ca:trust",
        )
        .with_detail(format!(
            "certificate: {certificate_path}; private key: {private_key_path}"
        )),
        (CaFileState::RepairRequired { reason, .. }, _) => DoctorCheck::fail(
            "Local CA files",
            "local CA files require repair",
            "pv ca:trust",
        )
        .with_detail(format!("reason: {reason:?}")),
        (CaFileState::Unreadable { path, message }, _) => DoctorCheck::fail(
            "Local CA files",
            "local CA files could not be inspected",
            "pv ca:trust",
        )
        .with_detail(format!("{path}: {message}")),
    }
}

fn recent_jobs_check(database: Option<&Database>) -> Result<DoctorCheck, ExecuteError> {
    let Some(database) = database else {
        return Ok(DoctorCheck::warn(
            "Recent jobs",
            "skipped because pv.db is missing",
            Some("pv setup"),
        ));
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
        JobDiagnosticSubject::Resource { name, track: _ } if name == "composer" => {
            "pv composer:install".to_owned()
        }
        JobDiagnosticSubject::Resource { name, track }
            if matches!(
                name.as_str(),
                "mailpit" | "mysql" | "postgres" | "redis" | "rustfs"
            ) =>
        {
            format!("pv {name}:install {track}")
        }
        JobDiagnosticSubject::SystemReconciliation
        | JobDiagnosticSubject::GatewayRuntime
        | JobDiagnosticSubject::Project { .. }
        | JobDiagnosticSubject::Resource { .. }
        | JobDiagnosticSubject::Other { .. } => "pv daemon:restart".to_owned(),
    }
}

/// Whether the Gateway has ports 80 and 443, from its latest observation. On Linux it also needs
/// PV's kernel setting.
fn ports_check(
    environment: &impl Environment,
    database: Option<&Database>,
) -> Result<DoctorCheck, ExecuteError> {
    const NAME: &str = "Ports 80 and 443";
    #[cfg(target_os = "linux")]
    match environment.inspect_unprivileged_ports() {
        platform::UnprivilegedPortsState::Current => {}
        platform::UnprivilegedPortsState::Missing => {
            return Ok(DoctorCheck::fail(
                NAME,
                "PV's kernel setting for ports 80 and 443 is missing",
                "pv setup",
            ));
        }
        platform::UnprivilegedPortsState::Overridden { value, files } => {
            return Ok(DoctorCheck::fail(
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
            )));
        }
        platform::UnprivilegedPortsState::Unreadable { message } => {
            return Ok(DoctorCheck::warn(
                NAME,
                format!("PV's kernel setting could not be read: {message}"),
                None,
            ));
        }
    }
    // The Gateway's own failure shows under "Runtime states"; this check only names the programs
    // holding the ports when that failure says others hold them. Otherwise the ports are PV's: the
    // daemon and a running or failed Gateway keep them.
    let ports_held_by_others = match database {
        Some(database) => database
            .runtime_observed_states()?
            .into_iter()
            .any(|observation| {
                observation.subject == RuntimeSubject::Gateway
                    && observation.status == RuntimeObservedStatus::Failed
                    && observation
                        .message
                        .as_deref()
                        .is_some_and(daemon::gateway_failure_is_port_conflict)
            }),
        None => false,
    };
    if !ports_held_by_others {
        return Ok(DoctorCheck::pass(NAME, "no conflict reported"));
    }
    let conflicts = match environment.inspect_low_ports() {
        Ok(inspection) => inspection
            .ports
            .iter()
            .filter(|port| !port.available)
            .map(platform::LowPortState::conflict_message)
            .collect::<Vec<_>>(),
        Err(error) => {
            return Ok(DoctorCheck::warn(
                NAME,
                format!("the programs holding them are unknown: {error}"),
                Some("pv setup"),
            ));
        }
    };
    if conflicts.is_empty() {
        return Ok(DoctorCheck::pass(NAME, "no other program holds them"));
    }

    Ok(DoctorCheck::fail(
        NAME,
        "another program holds them; free them, then restart PV's daemon",
        "pv daemon:restart",
    )
    .with_detail(conflicts.join(" ")))
}

fn runtime_states_check(database: Option<&Database>) -> Result<DoctorCheck, ExecuteError> {
    let Some(database) = database else {
        return Ok(DoctorCheck::warn(
            "Runtime states",
            "skipped because pv.db is missing",
            Some("pv setup"),
        ));
    };
    let failed = database
        .runtime_observed_states()?
        .into_iter()
        .filter(|state| {
            matches!(
                state.status,
                RuntimeObservedStatus::Degraded | RuntimeObservedStatus::Failed
            )
        })
        .collect::<Vec<_>>();

    if failed.is_empty() {
        return Ok(DoctorCheck::pass(
            "Runtime states",
            "no degraded or failed runtime observations",
        ));
    }

    Ok(DoctorCheck::fail(
        "Runtime states",
        format!("{} degraded or failed runtime observation(s)", failed.len()),
        "pv daemon:restart",
    )
    .with_detail(
        failed
            .into_iter()
            .map(|state| {
                format!(
                    "{} {}",
                    runtime_subject_label(&state.subject),
                    state
                        .message
                        .unwrap_or_else(|| runtime_status_label(state.status).to_string())
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
    ))
}

fn manifest_cache_check(paths: &PvPaths) -> DoctorCheck {
    let manifest_path = paths.downloads().join("manifest.json");
    if state::fs::path_exists(&manifest_path) {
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
) -> Result<Vec<DoctorCheck>, ExecuteError> {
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

fn runtime_subject_label(subject: &state::RuntimeSubject) -> String {
    match subject {
        state::RuntimeSubject::Gateway => "gateway".to_string(),
        state::RuntimeSubject::PhpWorker { php_track } => format!("worker:{php_track}"),
        state::RuntimeSubject::PhpRuntimeWorker { php_runtime_key } => {
            format!("worker:{php_runtime_key}")
        }
        state::RuntimeSubject::Resource { name, track } => format!("{name}:{track}"),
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

fn metadata_from_local_ca(state: &CaFileState) -> Option<LocalCaMetadata> {
    match state {
        CaFileState::Current { metadata, .. } => Some(metadata.clone()),
        CaFileState::Missing { .. }
        | CaFileState::RepairRequired { .. }
        | CaFileState::Unreadable { .. } => None,
    }
}

fn ca_trust_state(
    environment: &impl Environment,
    metadata: Option<&LocalCaMetadata>,
) -> TrustDomainState {
    struct EnvironmentTrustInspector<'environment, E> {
        environment: &'environment E,
    }

    impl<E: Environment> platform::SystemTrustInspector for EnvironmentTrustInspector<'_, E> {
        fn trusted_certificates(
            &self,
        ) -> Result<Vec<platform::KeychainCertificate>, platform::PlatformError> {
            self.environment.trusted_ca_certificates()
        }
    }

    let inspector = EnvironmentTrustInspector { environment };
    platform::inspect_system_ca_trust(metadata, &inspector)
}

fn daemon_registration_path(environment: &impl Environment) -> Result<Utf8PathBuf, ExecuteError> {
    Utf8PathBuf::from_path_buf(environment.daemon_registration_path())
        .map_err(|path| CliError::NonUtf8Path { path }.into())
}

fn pv_paths(environment: &impl Environment) -> Result<PvPaths, ExecuteError> {
    let home = environment.home_dir().ok_or(StateError::MissingHome)?;
    let home = Utf8PathBuf::from_path_buf(home).map_err(|path| StateError::NonUtf8Home { path })?;

    Ok(PvPaths::for_home(home))
}
