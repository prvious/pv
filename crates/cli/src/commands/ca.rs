use std::io;
use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use platform::{CaFileState, GeneratedLocalCa, LocalCaMetadata, TrustDomainState};
use serde::Serialize;
use state::{PvPaths, StateError};

use crate::environment::Environment;
use crate::error::ExecuteError;
use crate::output::{Line, Mark, Output, Streams};

pub(crate) fn status(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let system_store = SYSTEM_STORE_LABEL;
    let paths = pv_paths(environment)?;
    let local_state =
        platform::inspect_local_ca_files(&paths.ca_certificate(), &paths.ca_private_key());
    let local_metadata = metadata_from_local_state(&local_state);
    let trust_state = trust_state(environment, local_metadata.as_ref());
    let output = &mut streams.out;

    output.heading("ca:status", Some("CA trust status"))?;
    write_local_ca_state(output, &local_state)?;
    write_trust_state(output, &format!("{system_store} trust"), &trust_state)?;

    for report in browser_ca_reports(environment, &paths, local_metadata.as_ref())? {
        write_trust_state(
            output,
            &format!("Browser CA trust: {}", report.database),
            &report.state,
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn trust(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let system_store = SYSTEM_STORE_LABEL;
    let paths = pv_paths(environment)?;
    let initial_state =
        platform::inspect_local_ca_files(&paths.ca_certificate(), &paths.ca_private_key());
    let (local_state, generated) = ensure_local_ca(&paths, initial_state)?;
    let local_metadata = metadata_from_local_state(&local_state);
    let trust_state = trust_state(environment, local_metadata.as_ref());
    let output = &mut streams.out;
    let decorated = output.surface().decorated();

    output.success("Prepared PV local CA")?;
    match generated {
        Some(generated) => {
            write_ca_paths(output, &paths.ca_certificate(), &paths.ca_private_key())?;
            output.detail(Line::field(
                "fingerprint: ",
                &generated.metadata.fingerprint,
            ))?;
        }
        None => output.detail("existing local CA is current")?,
    }
    write_trust_state(output, &format!("{system_store} trust"), &trust_state)?;

    #[cfg(target_os = "macos")]
    if matches!(
        trust_state,
        TrustDomainState::Current { .. }
            | TrustDomainState::NotTrusted { .. }
            | TrustDomainState::Stale { .. }
    ) && environment.has_custom_macos_ca_trust(&paths.ca_certificate())?
    {
        output.failure("System keychain trust has custom settings. Run `pv ca:untrust` to clear those settings before trusting PV's CA.")?;
        return Ok(ExitCode::FAILURE);
    }

    let exit_code = match trust_state {
        #[cfg(target_os = "macos")]
        TrustDomainState::Current { ref fingerprint }
            if openssl_ca_issue(environment, &paths, fingerprint).is_some() =>
        {
            environment.repair_openssl_ca(fingerprint)?;
            output.success("Repaired PV local CA in the OpenSSL certificate directory.")?;
            ExitCode::SUCCESS
        }
        TrustDomainState::Current { .. } => {
            output.note(if decorated {
                "PV’s local HTTPS certificate is already trusted".to_owned()
            } else {
                format!("{system_store} trust already matches PV.")
            })?;
            ExitCode::SUCCESS
        }
        TrustDomainState::NotTrusted { .. } => {
            environment.trust_system_ca(&paths.ca_certificate())?;
            output.success(if decorated {
                "PV’s local HTTPS certificate is trusted".to_owned()
            } else {
                format!("Trusted PV local CA in the {system_store}.")
            })?;
            ExitCode::SUCCESS
        }
        #[cfg(target_os = "macos")]
        TrustDomainState::Denied { .. } => {
            output.failure("System keychain trust is denied. Run `pv ca:untrust` to clear those settings before trusting PV's CA.")?;
            ExitCode::FAILURE
        }
        #[cfg(not(target_os = "macos"))]
        TrustDomainState::Denied { fingerprint } => {
            environment.untrust_system_ca(&fingerprint)?;
            environment.trust_system_ca(&paths.ca_certificate())?;
            output.success(format!(
                "Removed denied PV local CA trust from the {system_store}."
            ))?;
            output.success(if decorated {
                "PV’s local HTTPS certificate is trusted".to_owned()
            } else {
                format!("Trusted PV local CA in the {system_store}.")
            })?;
            ExitCode::SUCCESS
        }
        TrustDomainState::Stale {
            actual_fingerprint, ..
        } => {
            environment.untrust_system_ca(&actual_fingerprint)?;
            environment.trust_system_ca(&paths.ca_certificate())?;
            output.success(format!(
                "Removed stale PV local CA trust from the {system_store}."
            ))?;
            output.success(if decorated {
                "PV’s local HTTPS certificate is trusted".to_owned()
            } else {
                format!("Trusted PV local CA in the {system_store}.")
            })?;
            ExitCode::SUCCESS
        }
        TrustDomainState::Unknown { .. } | TrustDomainState::Unreadable { .. } => ExitCode::FAILURE,
    };
    if exit_code != ExitCode::SUCCESS {
        return Ok(exit_code);
    }
    for database in environment.browser_ca_databases(paths.home())? {
        environment.trust_browser_ca(&database, &paths.ca_certificate())?;
        output.success(Line::field("Trusted PV browser CA: ", &database))?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn untrust(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    untrust_ca(environment, streams, cfg!(target_os = "macos"))
}

pub(crate) fn untrust_for_uninstall(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    untrust_ca(environment, streams, true)
}

fn untrust_ca(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
    remove_without_local_ca: bool,
) -> Result<ExitCode, ExecuteError> {
    let system_store = SYSTEM_STORE_LABEL;
    let paths = pv_paths(environment)?;
    let local_state =
        platform::inspect_local_ca_files(&paths.ca_certificate(), &paths.ca_private_key());
    if remove_without_local_ca && matches!(local_state, CaFileState::Missing { .. }) {
        return untrust_without_local_ca(environment, &paths, streams);
    }
    let local_metadata = metadata_from_local_state(&local_state);
    #[cfg(target_os = "macos")]
    let local_metadata = local_metadata.or_else(|| {
        // Removing trust only needs the public certificate.
        let pem = state::fs::read_to_string(&paths.ca_certificate()).ok()?;
        LocalCaMetadata::from_certificate_pem(&pem).ok()
    });
    let trust_state = trust_state(environment, local_metadata.as_ref());
    let output = &mut streams.out;
    let decorated = output.surface().decorated();

    output.success("Prepared PV local CA trust removal")?;
    write_local_ca_state(output, &local_state)?;
    write_trust_state(output, &format!("{system_store} trust"), &trust_state)?;

    #[cfg(target_os = "macos")]
    if !matches!(
        trust_state,
        TrustDomainState::Current { .. }
            | TrustDomainState::Denied { .. }
            | TrustDomainState::Stale { .. }
    ) {
        remove_openssl_ca_if_needed(
            environment,
            &paths,
            local_metadata
                .as_ref()
                .map(|metadata| metadata.fingerprint.as_str()),
        )?;
    }

    let exit_code = match trust_state {
        TrustDomainState::NotTrusted { .. } => {
            output.note(if decorated {
                "PV’s local HTTPS certificate is already untrusted".to_owned()
            } else {
                format!("{system_store} trust is already absent.")
            })?;
            ExitCode::SUCCESS
        }
        TrustDomainState::Current { fingerprint } | TrustDomainState::Denied { fingerprint } => {
            environment.untrust_system_ca(&fingerprint)?;
            output.success(if decorated {
                "Removed trust for PV’s local HTTPS certificate".to_owned()
            } else {
                format!("Removed PV local CA trust from the {system_store}.")
            })?;
            ExitCode::SUCCESS
        }
        TrustDomainState::Stale {
            expected_fingerprint,
            actual_fingerprint,
        } => {
            environment.untrust_system_ca(&actual_fingerprint)?;
            #[cfg(target_os = "macos")]
            if environment.has_custom_macos_ca_trust(&paths.ca_certificate())? {
                environment.untrust_system_ca(&expected_fingerprint)?;
            }
            #[cfg(not(target_os = "macos"))]
            let _ = expected_fingerprint;
            output.success(format!(
                "Removed stale PV local CA trust from the {system_store}."
            ))?;
            ExitCode::SUCCESS
        }
        TrustDomainState::Unknown { .. } | TrustDomainState::Unreadable { .. } => ExitCode::FAILURE,
    };
    if exit_code != ExitCode::SUCCESS {
        return Ok(exit_code);
    }
    for database in environment.browser_ca_databases(paths.home())? {
        environment.untrust_browser_ca(&database)?;
        output.success(Line::field("Removed PV browser CA trust: ", &database))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn untrust_without_local_ca(
    environment: &impl Environment,
    paths: &PvPaths,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let system_store = SYSTEM_STORE_LABEL;
    let fingerprints =
        platform::trusted_pv_ca_fingerprints(&EnvironmentTrustInspector(environment));
    #[cfg(target_os = "macos")]
    if fingerprints.as_ref().map_or(true, Vec::is_empty) {
        remove_openssl_ca_if_needed(environment, paths, None)?;
    }
    let fingerprints = fingerprints?;
    let output = &mut streams.out;
    if fingerprints.is_empty() {
        output.note(format!(
            "PV local CA files are absent; {system_store} trust is already absent."
        ))?;
    }
    for fingerprint in fingerprints {
        environment.untrust_system_ca(&fingerprint)?;
        output.success(Line::field(
            &format!("Removed stale PV local CA trust from the {system_store}: "),
            &fingerprint,
        ))?;
    }
    for database in environment.browser_ca_databases(paths.home())? {
        environment.untrust_browser_ca(&database)?;
        output.success(Line::field("Removed PV browser CA trust: ", &database))?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(target_os = "macos")]
fn remove_openssl_ca_if_needed(
    environment: &impl Environment,
    paths: &PvPaths,
    fingerprint: Option<&str>,
) -> Result<(), platform::PlatformError> {
    let openssl_ca_present = match environment.openssl_ca_directory() {
        Some(directory) => !platform::openssl_ca_fingerprints(directory)?.is_empty(),
        None => false,
    };
    if openssl_ca_present
        || (fingerprint.is_some()
            && environment.has_custom_macos_ca_trust(&paths.ca_certificate())?)
    {
        return match fingerprint {
            Some(fingerprint) => environment.untrust_system_ca(fingerprint),
            None => environment.remove_openssl_ca(),
        };
    }
    Ok(())
}

fn ensure_local_ca(
    paths: &PvPaths,
    initial_state: CaFileState,
) -> Result<(CaFileState, Option<GeneratedLocalCa>), ExecuteError> {
    ensure_local_ca_with_generator(paths, initial_state, platform::generate_local_ca)
}

fn ensure_local_ca_with_generator(
    paths: &PvPaths,
    initial_state: CaFileState,
    generate: impl FnOnce() -> Result<GeneratedLocalCa, platform::PlatformError>,
) -> Result<(CaFileState, Option<GeneratedLocalCa>), ExecuteError> {
    if matches!(initial_state, CaFileState::Current { .. }) {
        return Ok((initial_state, None));
    }

    let generated = generate()?;
    state::fs::write_sensitive_file(&paths.ca_certificate(), &generated.certificate_pem)?;
    state::fs::write_sensitive_file(&paths.ca_private_key(), &generated.private_key_pem)?;
    let repaired_state =
        platform::inspect_local_ca_files(&paths.ca_certificate(), &paths.ca_private_key());

    match &repaired_state {
        CaFileState::Current { .. } => Ok((repaired_state, Some(generated))),
        CaFileState::Missing { .. } => Err(platform::PlatformError::LocalCaPostWriteMissing.into()),
        CaFileState::RepairRequired { reason, .. } => {
            Err(platform::PlatformError::LocalCaPostWriteRepairRequired { reason: *reason }.into())
        }
        CaFileState::Unreadable { path, message } => {
            Err(platform::PlatformError::LocalCaPostWriteUnreadable {
                path: path.clone(),
                message: message.clone(),
            }
            .into())
        }
    }
}

pub(crate) fn metadata_from_local_state(state: &CaFileState) -> Option<LocalCaMetadata> {
    match state {
        CaFileState::Current { metadata, .. } => Some(metadata.clone()),
        CaFileState::Missing { .. }
        | CaFileState::RepairRequired { .. }
        | CaFileState::Unreadable { .. } => None,
    }
}

pub(crate) fn trust_state(
    environment: &impl Environment,
    metadata: Option<&LocalCaMetadata>,
) -> TrustDomainState {
    platform::inspect_system_ca_trust(metadata, &EnvironmentTrustInspector(environment))
}

struct EnvironmentTrustInspector<'environment, E>(&'environment E);

impl<E: Environment> platform::SystemTrustInspector for EnvironmentTrustInspector<'_, E> {
    fn trusted_certificates(
        &self,
    ) -> Result<Vec<platform::KeychainCertificate>, platform::PlatformError> {
        self.0.trusted_ca_certificates()
    }
}

#[cfg(target_os = "macos")]
fn openssl_ca_issue(
    environment: &impl Environment,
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
    environment: &impl Environment,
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
    let custom = match environment.has_custom_macos_ca_trust(&paths.ca_certificate()) {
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

fn write_local_ca_state(output: &mut Output<'_>, state: &CaFileState) -> io::Result<()> {
    match state {
        CaFileState::Missing {
            certificate_path,
            private_key_path,
        } => {
            output.note("Local CA files: missing")?;
            write_ca_paths(output, certificate_path, private_key_path)
        }
        CaFileState::Current {
            certificate_path,
            private_key_path,
            metadata,
        } => {
            output.success("Local CA files: current")?;
            write_ca_paths(output, certificate_path, private_key_path)?;
            output.detail(Line::field("common name: ", &metadata.common_name))?;
            output.detail(Line::field("fingerprint: ", &metadata.fingerprint))
        }
        CaFileState::RepairRequired {
            certificate_path,
            private_key_path,
            reason,
        } => {
            output.failure("Local CA files: repair required")?;
            write_ca_paths(output, certificate_path, private_key_path)?;
            output.detail(format!("reason: {reason:?}"))
        }
        CaFileState::Unreadable { path, message } => {
            output.failure("Local CA files: unreadable")?;
            output.detail(Line::field("path: ", path))?;
            output.detail(message)
        }
    }
}

fn write_ca_paths(
    output: &mut Output<'_>,
    certificate_path: &Utf8Path,
    private_key_path: &Utf8Path,
) -> io::Result<()> {
    output.detail(Line::field("certificate: ", certificate_path))?;
    output.detail(Line::field("private key: ", private_key_path))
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

fn pv_paths(environment: &impl Environment) -> Result<PvPaths, ExecuteError> {
    let home = environment.home_dir().ok_or(StateError::MissingHome)?;
    let home = Utf8PathBuf::from_path_buf(home).map_err(|path| StateError::NonUtf8Home { path })?;

    Ok(PvPaths::for_home(home))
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
    environment: &impl Environment,
    paths: &PvPaths,
    metadata: Option<&LocalCaMetadata>,
) -> Result<Vec<BrowserCaReport>, ExecuteError> {
    let Some(metadata) = metadata else {
        return Ok(Vec::new());
    };
    Ok(environment
        .browser_ca_databases(paths.home())?
        .into_iter()
        .map(|database| BrowserCaReport {
            state: environment.inspect_browser_ca_trust(&database, Some(metadata)),
            database,
        })
        .collect())
}
