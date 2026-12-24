use std::io;

use camino::Utf8PathBuf;
use daemon::DaemonError;
use platform::{
    CaFileState, KeychainCertificate, KeychainTrustResult, LocalCaMetadata, PlatformError,
    TrustDomainState,
};
use serde::Serialize;
use state::{JobsLock, PvPaths, StateError, fs};

use super::{
    JOBS_LOCK_RETRY_INTERVAL, RECONCILE_KIND, acquire_jobs_lock, pv_paths, run_system_job,
};
use crate::environment::Environment;
use crate::error::{ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark, Output, Tone};

pub(crate) fn status(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let environment = context.environment;
    let paths = pv_paths(environment)?;
    let local_state = local_ca(&paths);
    let root = local_state.root_metadata(&paths);
    let local_metadata = root.as_ref();
    let trust_state = trust_state(environment, local_metadata);
    let output = &mut context.out;

    output.heading("ca:status", Some("CA trust status"))?;
    write_local_ca_state(output, &paths, &local_state)?;
    write_trust_state(output, &format!("{SYSTEM_STORE_LABEL} trust"), &trust_state)?;

    for report in browser_ca_reports(environment, &paths, local_metadata)? {
        write_trust_state(
            output,
            &format!("Browser CA trust: {}", report.database),
            &report.state,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum TrustReason {
    Command { rotate: bool },
    Setup,
    Update,
}

pub(super) fn trust(context: &mut CommandContext<'_>, reason: TrustReason) -> ExecuteResult<()> {
    let environment = context.environment;
    let paths = pv_paths(environment)?;
    let legacy_key = paths.certificates().join("ca-key.pem");
    // After an app update the restarted daemon can already be reconciling.
    // Leave that job alone when there is no CA migration or renewal to do.
    if reason == TrustReason::Update
        && !fs::path_entry_exists(&legacy_key)?
        && !fs::path_entry_exists(&paths.pending_ca_trust())?
        && matches!(
            local_ca(&paths),
            CaFileState::Current(_) | CaFileState::Missing
        )
    {
        return Ok(());
    }
    let lock = if reason == TrustReason::Update {
        wait_for_migration_lock(&paths, &mut context.err)?
    } else {
        acquire_jobs_lock(&paths)?
    };
    let local = local_ca(&paths);
    if matches!(local, CaFileState::Unreadable { .. }) {
        return Err(PlatformError::LocalCaUnavailable { state: local }.into());
    }
    let certificates = environment.trusted_ca_certificates()?;
    let root = local.root_metadata(&paths);
    let old_trust = root.as_ref().map(|root| root.system_trust(&certificates));
    let output = &mut context.out;

    // Check policy on the old certificate before overwriting the only local copy.
    #[cfg(target_os = "macos")]
    if let Some(root) = &root
        && (matches!(old_trust, Some(TrustDomainState::Denied { .. }))
            || environment.has_custom_macos_ca_trust(&root.fingerprint)?)
    {
        output.failure("System keychain trust has custom settings. Run `pv ca:untrust` to clear those settings before trusting PV's CA.")?;
        return Err(ExecuteError::Reported);
    }

    // A failed update may already have removed the old trust entry. Resume
    // only for the exact replacement it prepared, never for an unrelated root.
    let pending = fs::read_optional_to_string(&paths.pending_ca_trust())?;
    let install = reason != TrustReason::Update
        || matches!(old_trust, Some(TrustDomainState::Current { .. }))
        || root
            .as_ref()
            .is_some_and(|root| pending.as_ref() == Some(&root.fingerprint));
    let (metadata, generated) = ensure_local_ca(&paths, local, reason, install)?;
    // Retire the unrestricted signing key even if the helper or browser fails.
    fs::remove_file_if_exists(&legacy_key)?;
    if !install {
        output.note("Refreshed local .test certificates without installing trust.")?;
    } else {
        output.success(if matches!(reason, TrustReason::Command { rotate: true }) {
            "Rotated PV local CA"
        } else {
            "Prepared PV local CA"
        })?;
        if generated {
            write_ca_paths(output, &paths)?;
            output.detail(Line::field("fingerprint: ", &metadata.fingerprint))?;
        } else {
            output.detail("existing local CA is current")?;
        }
        install_trust(environment, &paths, output, &metadata, certificates)?;
    }
    fs::remove_file_if_exists(&paths.pending_ca_trust())?;
    drop(lock);

    // Setup and update each have a foreground daemon job of their own.
    if matches!(reason, TrustReason::Command { .. }) && paths.daemon_socket().exists() {
        match run_system_job(&paths, RECONCILE_KIND, &mut context.err) {
            Ok(job) => output.success(
                Line::from("System reconciliation completed: ")
                    .prose_with_quoted_values(&job.summary, Tone::Value),
            )?,
            Err(DaemonError::Io(error)) if super::daemon_is_unavailable(&error) => {
                context
                    .err
                    .warning("PV is stopped. Certificates will refresh when the daemon starts.")?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

// The new daemon can start reconciling as soon as the old CLI releases
// jobs.lock for the update continuation. The app is already active by then.
fn wait_for_migration_lock(paths: &PvPaths, stderr: &mut Output<'_>) -> ExecuteResult<JobsLock> {
    let mut waiting = false;
    loop {
        match JobsLock::acquire(paths) {
            Err(StateError::CoordinationLockHeld { .. }) => {
                if !waiting {
                    stderr.note("Waiting for the current PV job before updating local HTTPS.")?;
                    waiting = true;
                }
                platform::clock::poll_blocking(JOBS_LOCK_RETRY_INTERVAL);
            }
            result => return Ok(result?),
        }
    }
}

fn install_trust(
    environment: &dyn Environment,
    paths: &PvPaths,
    output: &mut Output<'_>,
    metadata: &LocalCaMetadata,
    certificates: Vec<KeychainCertificate>,
) -> ExecuteResult<()> {
    let decorated = output.surface.decorated;
    let trust_state = metadata.system_trust(&certificates);
    write_trust_state(output, &format!("{SYSTEM_STORE_LABEL} trust"), &trust_state)?;

    // An interrupted rotation may leave more than one trusted PV root. Keep the
    // selected one, and never remove a denial as a side effect of rotating.
    let permitted = certificates
        .into_iter()
        .filter(|entry| entry.trust != KeychainTrustResult::Deny);
    for stale in platform::installed_pv_ca_fingerprints(permitted) {
        if stale == metadata.fingerprint {
            continue;
        }
        #[cfg(target_os = "macos")]
        if environment.has_custom_macos_ca_trust(&stale)? {
            output.note("Kept custom trust settings for an older PV root. Run `pv ca:untrust` to clear them.")?;
            continue;
        }
        environment.untrust_system_ca(&stale)?;
        output.success(format!(
            "Removed stale PV local CA trust from the {SYSTEM_STORE_LABEL}."
        ))?;
    }
    let mut install = || -> ExecuteResult<()> {
        environment.trust_system_ca(&paths.ca_certificate())?;
        output.success(if decorated {
            "PV’s local HTTPS certificate is trusted".to_owned()
        } else {
            format!("Trusted PV local CA in the {SYSTEM_STORE_LABEL}.")
        })?;
        Ok(())
    };
    match trust_state {
        #[cfg(target_os = "macos")]
        TrustDomainState::Current { ref fingerprint }
            if openssl_ca_issue(environment, paths, fingerprint).is_some() =>
        {
            environment.repair_openssl_ca(fingerprint)?;
            output.success("Repaired PV local CA in the OpenSSL certificate directory.")?;
        }
        TrustDomainState::Current { .. } => {
            output.note(if decorated {
                "PV’s local HTTPS certificate is already trusted".to_owned()
            } else {
                format!("{SYSTEM_STORE_LABEL} trust already matches PV.")
            })?;
        }
        TrustDomainState::NotTrusted { .. } | TrustDomainState::Stale { .. } => install()?,
        #[cfg(target_os = "macos")]
        TrustDomainState::Denied { .. } => {
            output.failure("System keychain trust is denied. Run `pv ca:untrust` to clear those settings before trusting PV's CA.")?;
            return Err(ExecuteError::Reported);
        }
        #[cfg(target_os = "linux")]
        TrustDomainState::Denied { fingerprint } => {
            environment.untrust_system_ca(&fingerprint)?;
            install()?;
        }
        TrustDomainState::Unknown { .. } | TrustDomainState::Unreadable { .. } => {
            return Err(ExecuteError::Reported);
        }
    }
    for database in environment.browser_ca_databases(paths.home())? {
        environment.trust_browser_ca(&database, &paths.ca_certificate())?;
        output.success(Line::field("Trusted PV browser CA: ", &database))?;
    }
    Ok(())
}

pub(super) enum UntrustReason {
    Command,
    Uninstall,
}

pub(super) fn untrust(
    context: &mut CommandContext<'_>,
    reason: UntrustReason,
) -> ExecuteResult<()> {
    let environment = context.environment;
    let paths = pv_paths(environment)?;
    let _lock = match reason {
        UntrustReason::Command => Some(acquire_jobs_lock(&paths)?),
        UntrustReason::Uninstall => None,
    };
    // Explicit untrust cancels a pending trust transfer, even if the old
    // root was already removed. The Gateway still needs the new chain.
    fs::remove_file_if_exists(&paths.pending_ca_trust())?;
    let local_state = local_ca(&paths);
    let output = &mut context.out;
    let metadata = local_state.root_metadata(&paths);
    let certificates = environment.trusted_ca_certificates();
    #[cfg(target_os = "macos")]
    let fingerprint = metadata.as_ref().map(|root| root.fingerprint.as_str());
    #[cfg(target_os = "macos")]
    if certificates.is_err() {
        remove_openssl_ca_if_needed(environment, fingerprint)?;
    }
    let certificates = certificates?;
    if let Some(root) = &metadata {
        output.success("Prepared PV local CA trust removal")?;
        write_local_ca_state(output, &paths, &local_state)?;
        write_trust_state(
            output,
            &format!("{SYSTEM_STORE_LABEL} trust"),
            &root.system_trust(&certificates),
        )?;
    }

    // The public root can change before the old trust entry is removed. Clean
    // up every PV root, even if the selected one is already trusted.
    let fingerprints = platform::installed_pv_ca_fingerprints(certificates);
    if fingerprints.is_empty() {
        #[cfg(target_os = "macos")]
        remove_openssl_ca_if_needed(environment, fingerprint)?;
        output.note(if metadata.is_none() {
            format!("PV local CA files are absent; {SYSTEM_STORE_LABEL} trust is already absent.")
        } else if output.surface.decorated {
            "PV’s local HTTPS certificate is already untrusted".to_owned()
        } else {
            format!("{SYSTEM_STORE_LABEL} trust is already absent.")
        })?;
    }
    #[cfg(target_os = "macos")]
    if !fingerprints.is_empty()
        && let Some(fingerprint) = fingerprint
        && !fingerprints.iter().any(|value| value == fingerprint)
        && environment.has_custom_macos_ca_trust(fingerprint)?
    {
        environment.untrust_system_ca(fingerprint)?;
    }
    for fingerprint in fingerprints {
        environment.untrust_system_ca(&fingerprint)?;
        if metadata
            .as_ref()
            .is_some_and(|root| root.fingerprint == fingerprint)
        {
            output.success(if output.surface.decorated {
                "Removed trust for PV’s local HTTPS certificate".to_owned()
            } else {
                format!("Removed PV local CA trust from the {SYSTEM_STORE_LABEL}.")
            })?;
        } else {
            output.success(Line::field(
                &format!("Removed stale PV local CA trust from the {SYSTEM_STORE_LABEL}: "),
                &fingerprint,
            ))?;
        }
    }
    for database in environment.browser_ca_databases(paths.home())? {
        environment.untrust_browser_ca(&database)?;
        output.success(Line::field("Removed PV browser CA trust: ", &database))?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn remove_openssl_ca_if_needed(
    environment: &dyn Environment,
    fingerprint: Option<&str>,
) -> platform::Result<()> {
    let openssl_ca_present = match environment.openssl_ca_directory() {
        Some(directory) => !platform::openssl_ca_fingerprints(directory)?.is_empty(),
        None => false,
    };
    match fingerprint {
        Some(fingerprint)
            if openssl_ca_present || environment.has_custom_macos_ca_trust(fingerprint)? =>
        {
            environment.untrust_system_ca(fingerprint)
        }
        None if openssl_ca_present => environment.remove_openssl_ca(),
        _ => Ok(()),
    }
}

pub(crate) fn local_ca(paths: &PvPaths) -> CaFileState {
    platform::inspect_local_ca_files(paths)
}

fn ensure_local_ca(
    paths: &PvPaths,
    local: CaFileState,
    reason: TrustReason,
    install: bool,
) -> ExecuteResult<(LocalCaMetadata, bool)> {
    if !matches!(reason, TrustReason::Command { rotate: true })
        && let CaFileState::Current(metadata) = local
    {
        fs::secure_sensitive_file(&paths.ca_intermediate_key())?;
        return Ok((metadata, false));
    }

    let generated = platform::generate_local_ca()?;
    // Publish intent before replacing any file. Only the CLI can complete
    // trust installation. The daemon completes reconciliation under jobs.lock.
    if reason == TrustReason::Update && install {
        fs::write_sensitive_file(&paths.pending_ca_trust(), &generated.metadata.fingerprint)?;
    }
    fs::write_sensitive_file(
        &paths.pending_ca_reconciliation(),
        &generated.metadata.fingerprint,
    )?;
    generated.write(paths)?;
    let ca = platform::LocalCa::read(paths)?;
    if ca.metadata != generated.metadata {
        return Err(PlatformError::InvalidCaShape.into());
    }
    Ok((ca.metadata, true))
}

pub(crate) fn trust_state(
    environment: &dyn Environment,
    metadata: Option<&LocalCaMetadata>,
) -> TrustDomainState {
    platform::inspect_system_ca_trust(metadata, || environment.trusted_ca_certificates())
}

#[cfg(target_os = "macos")]
fn openssl_ca_issue(
    environment: &dyn Environment,
    paths: &PvPaths,
    fingerprint: &str,
) -> Option<String> {
    let directory = environment.openssl_ca_directory()?;
    match platform::openssl_ca_is_installed(directory, &paths.ca_certificate(), fingerprint) {
        Ok(true) => None,
        Ok(false) => Some(format!("PV local CA is missing or differs in {directory}")),
        Err(error) => Some(format!("OpenSSL CA directory needs repair: {error}")),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn openssl_ca_drift(
    environment: &dyn Environment,
    paths: &PvPaths,
    trust: &TrustDomainState,
) -> Option<(String, Option<&'static str>)> {
    let directory = environment.openssl_ca_directory()?;
    let fingerprint = match trust {
        TrustDomainState::Current { fingerprint }
        | TrustDomainState::NotTrusted { fingerprint }
        | TrustDomainState::Stale {
            expected_fingerprint: fingerprint,
            ..
        }
        | TrustDomainState::Denied { fingerprint } => Some(fingerprint),
        _ => None,
    };
    let fingerprints = match platform::openssl_ca_fingerprints(directory) {
        Ok(fingerprints) => fingerprints,
        Err(error) => {
            let repair = if matches!(trust, TrustDomainState::Current { .. }) {
                "pv ca:trust"
            } else {
                "pv ca:untrust"
            };
            return Some((
                format!("OpenSSL CA directory needs repair: {error}"),
                Some(repair),
            ));
        }
    };
    if fingerprints
        .iter()
        .any(|actual| Some(actual) != fingerprint)
    {
        return Some((
            format!("Stale PV local CA is still present in {directory}"),
            Some("pv ca:untrust"),
        ));
    }
    let fingerprint = fingerprint?;
    let custom = match environment.has_custom_macos_ca_trust(fingerprint) {
        Ok(custom) => custom,
        Err(error) => {
            return Some((
                format!("System keychain trust could not be inspected: {error}"),
                None,
            ));
        }
    };
    if !custom && matches!(trust, TrustDomainState::Current { .. }) {
        return openssl_ca_issue(environment, paths, fingerprint)
            .map(|issue| (issue, Some("pv ca:trust")));
    }
    let issue = match (fingerprints.contains(fingerprint), custom) {
        (false, true) => "PV local CA has custom System keychain trust".to_owned(),
        (false, false) => return None,
        (true, true) => format!(
            "PV local CA is still present in {directory} without unrestricted SSL server trust in the System keychain"
        ),
        (true, false) => {
            format!("PV local CA is still present in {directory} without System keychain trust")
        }
    };
    Some((issue, Some("pv ca:untrust")))
}

fn write_local_ca_state(
    output: &mut Output<'_>,
    paths: &PvPaths,
    state: &CaFileState,
) -> io::Result<()> {
    match state {
        CaFileState::Missing => {
            output.note("Local CA files: missing")?;
            write_ca_paths(output, paths)
        }
        CaFileState::Current(metadata) => {
            output.success("Local CA files: current")?;
            write_ca_paths(output, paths)?;
            output.detail(Line::field("common name: ", &metadata.common_name))?;
            output.detail(Line::field("fingerprint: ", &metadata.fingerprint))
        }
        CaFileState::RepairRequired(reason) => {
            output.failure("Local CA files: repair required")?;
            write_ca_paths(output, paths)?;
            output.detail(format!("reason: {reason}"))
        }
        CaFileState::Unreadable { path, message } => {
            output.failure("Local CA files: unreadable")?;
            output.detail(Line::field("path: ", path))?;
            output.detail(message)
        }
    }
}

fn write_ca_paths(output: &mut Output<'_>, paths: &PvPaths) -> io::Result<()> {
    output.detail(Line::field("root certificate: ", paths.ca_certificate()))?;
    output.detail(Line::field(
        "intermediate: ",
        paths.ca_intermediate_certificate(),
    ))?;
    output.detail(Line::field("signing key: ", paths.ca_intermediate_key()))
}

pub(crate) fn trust_state_text(state: &TrustDomainState) -> (Mark, &'static str) {
    match state {
        TrustDomainState::Current { .. } => (Mark::Success, "current"),
        TrustDomainState::NotTrusted { .. } => (Mark::Warning, "not trusted"),
        TrustDomainState::Stale { .. } => (Mark::Warning, "stale"),
        TrustDomainState::Denied { .. } => (Mark::Warning, "denied"),
        TrustDomainState::Unknown { .. } => (Mark::Failure, "unknown"),
        TrustDomainState::Unreadable { .. } => (Mark::Failure, "unreadable"),
    }
}

fn write_trust_state(
    output: &mut Output<'_>,
    label: &str,
    state: &TrustDomainState,
) -> io::Result<()> {
    let (mark, status) = trust_state_text(state);
    output.status(mark, format!("{label}: {status}"))?;
    match state {
        TrustDomainState::Current { fingerprint }
        | TrustDomainState::NotTrusted { fingerprint }
        | TrustDomainState::Denied { fingerprint } => {
            output.detail(Line::field("fingerprint: ", fingerprint))
        }
        TrustDomainState::Stale {
            expected_fingerprint,
            actual_fingerprint,
        } => {
            output.detail(Line::field("expected fingerprint: ", expected_fingerprint))?;
            output.detail(Line::field("actual fingerprint: ", actual_fingerprint))
        }
        TrustDomainState::Unknown { reason } => output.detail(reason.to_string()),
        TrustDomainState::Unreadable { message } => output.detail(message),
    }
}

#[derive(Serialize)]
pub(crate) struct BrowserCaReport {
    pub database: Utf8PathBuf,
    pub state: TrustDomainState,
}

impl BrowserCaReport {
    pub fn detail(&self) -> Option<&str> {
        match &self.state {
            TrustDomainState::Unknown { reason } => Some(reason),
            TrustDomainState::Unreadable { message } => Some(message),
            _ => None,
        }
    }

    pub fn current(&self) -> bool {
        matches!(self.state, TrustDomainState::Current { .. })
    }
}

/// The system trust store PV's CA goes into, as PV names it in output.
pub(crate) const SYSTEM_STORE_LABEL: &str = if cfg!(target_os = "linux") {
    "System CA"
} else {
    "System keychain"
};

/// Browser databases trust PV's CA only once it exists, so there is nothing to report before.
pub(crate) fn browser_ca_reports(
    environment: &dyn Environment,
    paths: &PvPaths,
    metadata: Option<&LocalCaMetadata>,
) -> ExecuteResult<Vec<BrowserCaReport>> {
    let Some(metadata) = metadata else {
        return Ok(Vec::new());
    };
    Ok(environment
        .browser_ca_databases(paths.home())?
        .into_iter()
        .map(|database| BrowserCaReport {
            state: environment.inspect_browser_ca_trust(&database, metadata),
            database,
        })
        .collect())
}
