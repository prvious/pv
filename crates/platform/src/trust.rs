#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::has_custom_macos_ca_trust;
#[cfg(target_os = "macos")]
pub(crate) mod openssl;

use std::collections::BTreeSet;

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};

use crate::LocalCaMetadata;
use crate::ca::is_pv_ca_metadata;
use crate::error::PlatformError;

#[cfg(target_os = "macos")]
use crate::ca::pem_from_der;
#[cfg(target_os = "macos")]
use security_framework::trust_settings::{Domain, TrustSettings, TrustSettingsForCertificate};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct KeychainCertificate {
    pub metadata: LocalCaMetadata,
    pub trust: KeychainTrustResult,
}

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum KeychainTrustResult {
    TrustRoot,
    TrustAsRoot,
    Deny,
    Unspecified,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum TrustDomainState {
    Current {
        fingerprint: String,
    },
    NotTrusted {
        fingerprint: String,
    },
    Stale {
        expected_fingerprint: String,
        actual_fingerprint: String,
    },
    Denied {
        fingerprint: String,
    },
    Unknown {
        reason: String,
    },
    Unreadable {
        message: String,
    },
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
pub struct NativeSystemTrustInspector;

pub fn inspect_system_ca_trust(
    local: Option<&LocalCaMetadata>,
    inspect: impl FnOnce() -> Result<Vec<KeychainCertificate>, PlatformError>,
) -> TrustDomainState {
    let Some(local) = local else {
        return TrustDomainState::Unknown {
            reason: "local CA is unavailable".to_string(),
        };
    };
    let certificates = match inspect() {
        Ok(certificates) => certificates,
        Err(error) => {
            return TrustDomainState::Unreadable {
                message: error.to_string(),
            };
        }
    };
    let fingerprint = local.fingerprint.clone();
    let mut stale = None;
    let mut exact = None;
    for certificate in certificates {
        if certificate.metadata.fingerprint == fingerprint {
            exact = Some(certificate.trust);
        } else if is_pv_ca_metadata(&certificate.metadata)
            && matches!(
                certificate.trust,
                KeychainTrustResult::TrustRoot | KeychainTrustResult::TrustAsRoot
            )
        {
            stale = Some(certificate.metadata.fingerprint);
        }
    }
    match (exact, stale) {
        (Some(KeychainTrustResult::TrustRoot | KeychainTrustResult::TrustAsRoot), _) => {
            TrustDomainState::Current { fingerprint }
        }
        (Some(KeychainTrustResult::Deny), _) => TrustDomainState::Denied { fingerprint },
        (Some(KeychainTrustResult::Unspecified) | None, Some(actual_fingerprint)) => {
            TrustDomainState::Stale {
                expected_fingerprint: fingerprint,
                actual_fingerprint,
            }
        }
        (Some(KeychainTrustResult::Unspecified) | None, None) => {
            TrustDomainState::NotTrusted { fingerprint }
        }
    }
}

pub fn trusted_pv_ca_fingerprints(certificates: Vec<KeychainCertificate>) -> Vec<String> {
    let fingerprints = certificates
        .into_iter()
        .filter(|certificate| {
            is_pv_ca_metadata(&certificate.metadata)
                && matches!(
                    certificate.trust,
                    KeychainTrustResult::TrustRoot
                        | KeychainTrustResult::TrustAsRoot
                        | KeychainTrustResult::Deny
                )
        })
        .map(|certificate| certificate.metadata.fingerprint)
        .collect::<BTreeSet<_>>();

    fingerprints.into_iter().collect()
}

pub fn trust_system_ca(certificate_path: &Utf8Path) -> Result<(), PlatformError> {
    let certificate_pem = state::fs::read_to_string(certificate_path)
        .map_err(|error| PlatformError::SystemIntegration(error.to_string()))?;
    let metadata = LocalCaMetadata::from_certificate_pem(&certificate_pem)?;
    crate::PrivilegedHelperClient.apply_ca(&metadata.fingerprint)
}

pub fn untrust_system_ca(fingerprint: &str) -> Result<(), PlatformError> {
    crate::PrivilegedHelperClient.remove_ca(fingerprint)
}

#[cfg(target_os = "macos")]
pub fn trusted_ca_certificates() -> Result<Vec<KeychainCertificate>, PlatformError> {
    let trust_settings = TrustSettings::new(Domain::Admin);
    let mut certificates = Vec::new();

    for certificate in trust_settings
        .iter()
        .map_err(|error| PlatformError::Keychain(error.to_string()))?
    {
        let trust = match trust_settings.tls_trust_settings_for_certificate(&certificate) {
            Ok(Some(TrustSettingsForCertificate::TrustRoot)) => KeychainTrustResult::TrustRoot,
            Ok(Some(TrustSettingsForCertificate::TrustAsRoot)) => KeychainTrustResult::TrustAsRoot,
            Ok(Some(TrustSettingsForCertificate::Deny)) => KeychainTrustResult::Deny,
            Ok(
                Some(
                    TrustSettingsForCertificate::Unspecified | TrustSettingsForCertificate::Invalid,
                )
                | None,
            ) => KeychainTrustResult::Unspecified,
            Err(error) => return Err(PlatformError::Keychain(error.to_string())),
        };
        let certificate_pem = pem_from_der("CERTIFICATE", &certificate.to_der());
        if let Ok(metadata) = LocalCaMetadata::from_certificate_pem(&certificate_pem) {
            certificates.push(KeychainCertificate { metadata, trust });
        }
    }

    Ok(certificates)
}

/// Browser certificate databases prescribed by the Linux integration.
pub fn browser_ca_databases(
    home: &Utf8Path,
    config_home: &Utf8Path,
) -> Result<Vec<Utf8PathBuf>, PlatformError> {
    #[cfg(target_os = "linux")]
    {
        linux::browser_databases(home, config_home)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (home, config_home);
        Ok(Vec::new())
    }
}

pub fn inspect_browser_ca_trust(
    database: &Utf8Path,
    metadata: Option<&LocalCaMetadata>,
) -> TrustDomainState {
    #[cfg(target_os = "linux")]
    {
        linux::inspect_browser_ca(database, metadata)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (database, metadata);
        TrustDomainState::Unknown {
            reason: "browser trust uses the system store on this platform".to_owned(),
        }
    }
}

pub fn trust_browser_ca(database: &Utf8Path, certificate: &Utf8Path) -> Result<(), PlatformError> {
    #[cfg(target_os = "linux")]
    {
        linux::trust_browser_ca(database, certificate)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (database, certificate);
        Ok(())
    }
}

pub fn untrust_browser_ca(database: &Utf8Path) -> Result<(), PlatformError> {
    #[cfg(target_os = "linux")]
    {
        linux::untrust_browser_ca(database)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = database;
        Ok(())
    }
}
