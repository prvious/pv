use std::io;
use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use platform::{CaFileState, GeneratedLocalCa, LocalCaMetadata, TrustDomainState};
use resources::php_trust::INSPECTION_FAILURE_ADVICE;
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
    reconcile: bool,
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

    let exit_code = match trust_state {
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
    refresh_php_trust(environment, &paths, &mut streams.err)?;
    if reconcile {
        reconcile_php_trust(&paths, streams)?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn untrust(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let exit_code = untrust_system_and_browsers(environment, &paths, streams)?;
    if exit_code == ExitCode::SUCCESS {
        refresh_php_trust(environment, &paths, &mut streams.err)?;
        reconcile_php_trust(&paths, streams)?;
    }
    Ok(exit_code)
}

pub(super) fn untrust_system_and_browsers(
    environment: &impl Environment,
    paths: &PvPaths,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let system_store = SYSTEM_STORE_LABEL;
    let local_state =
        platform::inspect_local_ca_files(&paths.ca_certificate(), &paths.ca_private_key());
    let local_metadata = metadata_from_local_state(&local_state);
    let trust_state = trust_state(environment, local_metadata.as_ref());
    let output = &mut streams.out;
    let decorated = output.surface().decorated();

    output.success("Prepared PV local CA trust removal")?;
    write_local_ca_state(output, &local_state)?;
    write_trust_state(output, &format!("{system_store} trust"), &trust_state)?;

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
            actual_fingerprint, ..
        } => {
            environment.untrust_system_ca(&actual_fingerprint)?;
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

fn metadata_from_local_state(state: &CaFileState) -> Option<LocalCaMetadata> {
    match state {
        CaFileState::Current { metadata, .. } => Some(metadata.clone()),
        CaFileState::Missing { .. }
        | CaFileState::RepairRequired { .. }
        | CaFileState::Unreadable { .. } => None,
    }
}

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

fn trust_state(
    environment: &impl Environment,
    metadata: Option<&LocalCaMetadata>,
) -> TrustDomainState {
    platform::inspect_system_ca_trust(metadata, &EnvironmentTrustInspector { environment })
}

pub(super) fn refresh_php_trust(
    environment: &impl Environment,
    paths: &PvPaths,
    stderr: &mut Output<'_>,
) -> Result<bool, StateError> {
    let outcome = resources::php_trust::refresh(paths, &EnvironmentTrustInspector { environment })?;
    if let Some(error) = outcome.inspection_error {
        let _ = stderr.warning(&format!("{error}. {INSPECTION_FAILURE_ADVICE}"));
    }
    Ok(outcome.changed)
}

fn reconcile_php_trust(paths: &PvPaths, streams: &mut Streams<'_>) -> Result<(), ExecuteError> {
    if cfg!(target_os = "macos") && state::fs::path_entry_exists(&paths.daemon_socket())? {
        super::request_system_reconciliation(paths, streams)?;
    }
    Ok(())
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
