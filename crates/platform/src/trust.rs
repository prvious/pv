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

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use crate::PlatformCapability;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use crate::capability::unsupported;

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

pub trait SystemTrustInspector {
    fn trusted_certificates(&self) -> Result<Vec<KeychainCertificate>, PlatformError>;
}

#[derive(Debug, Default)]
pub struct NativeSystemTrustInspector;

pub fn inspect_system_ca_trust(
    local: Option<&LocalCaMetadata>,
    inspector: &(impl SystemTrustInspector + ?Sized),
) -> TrustDomainState {
    let Some(local) = local else {
        return TrustDomainState::Unknown {
            reason: "local CA is unavailable".to_string(),
        };
    };
    let certificates = match inspector.trusted_certificates() {
        Ok(certificates) => certificates,
        Err(error) => {
            return TrustDomainState::Unreadable {
                message: error.to_string(),
            };
        }
    };
    let mut stale_fingerprint = None;
    let mut exact_trust = None;

    for certificate in certificates {
        let same_fingerprint = certificate.metadata.fingerprint == local.fingerprint;
        let pv_looking_ca = is_pv_ca_metadata(&certificate.metadata);

        if same_fingerprint {
            exact_trust = Some(certificate.trust);
            continue;
        }

        if pv_looking_ca
            && matches!(
                certificate.trust,
                KeychainTrustResult::TrustRoot | KeychainTrustResult::TrustAsRoot
            )
        {
            stale_fingerprint = Some(certificate.metadata.fingerprint);
        }
    }

    match exact_trust {
        Some(KeychainTrustResult::TrustRoot | KeychainTrustResult::TrustAsRoot) => {
            TrustDomainState::Current {
                fingerprint: local.fingerprint.clone(),
            }
        }
        Some(KeychainTrustResult::Deny) => TrustDomainState::Denied {
            fingerprint: local.fingerprint.clone(),
        },
        Some(KeychainTrustResult::Unspecified) | None => match stale_fingerprint {
            Some(actual_fingerprint) => TrustDomainState::Stale {
                expected_fingerprint: local.fingerprint.clone(),
                actual_fingerprint,
            },
            None => TrustDomainState::NotTrusted {
                fingerprint: local.fingerprint.clone(),
            },
        },
    }
}

pub fn trusted_pv_ca_fingerprints(
    inspector: &impl SystemTrustInspector,
) -> Result<Vec<String>, PlatformError> {
    let certificates = inspector.trusted_certificates()?;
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

    Ok(fingerprints.into_iter().collect())
}

pub fn trust_system_ca(certificate_path: &Utf8Path) -> Result<(), PlatformError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let certificate_pem = state::fs::read_to_string(certificate_path)
            .map_err(|error| PlatformError::SystemIntegration(error.to_string()))?;
        let metadata = LocalCaMetadata::from_certificate_pem(&certificate_pem)?;
        crate::PrivilegedHelperClient.apply_ca(&metadata.fingerprint)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = certificate_path;
        Err(unsupported(PlatformCapability::TrustStore)?)
    }
}

pub fn untrust_system_ca(fingerprint: &str) -> Result<(), PlatformError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        crate::PrivilegedHelperClient.remove_ca(fingerprint)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = fingerprint;
        Err(unsupported(PlatformCapability::TrustStore)?)
    }
}

impl SystemTrustInspector for NativeSystemTrustInspector {
    fn trusted_certificates(&self) -> Result<Vec<KeychainCertificate>, PlatformError> {
        #[cfg(target_os = "macos")]
        {
            let trust_settings = TrustSettings::new(Domain::Admin);
            let mut certificates = Vec::new();

            for certificate in trust_settings
                .iter()
                .map_err(|error| PlatformError::Keychain(error.to_string()))?
            {
                let trust = match trust_settings.tls_trust_settings_for_certificate(&certificate) {
                    Ok(Some(TrustSettingsForCertificate::TrustRoot)) => {
                        KeychainTrustResult::TrustRoot
                    }
                    Ok(Some(TrustSettingsForCertificate::TrustAsRoot)) => {
                        KeychainTrustResult::TrustAsRoot
                    }
                    Ok(Some(TrustSettingsForCertificate::Deny)) => KeychainTrustResult::Deny,
                    Ok(Some(TrustSettingsForCertificate::Unspecified)) | Ok(None) => {
                        KeychainTrustResult::Unspecified
                    }
                    Ok(Some(TrustSettingsForCertificate::Invalid)) => {
                        KeychainTrustResult::Unspecified
                    }
                    Err(error) => return Err(PlatformError::Keychain(error.to_string())),
                };
                let certificate_pem = pem_from_der("CERTIFICATE", &certificate.to_der());
                if let Ok(metadata) = LocalCaMetadata::from_certificate_pem(&certificate_pem) {
                    certificates.push(KeychainCertificate { metadata, trust });
                }
            }

            Ok(certificates)
        }

        #[cfg(target_os = "linux")]
        {
            linux::trusted_certificates()
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Err(unsupported(PlatformCapability::TrustStore)?)
        }
    }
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
    #[cfg(not(target_os = "linux"))]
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
    #[cfg(not(target_os = "linux"))]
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
    #[cfg(not(target_os = "linux"))]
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
    #[cfg(not(target_os = "linux"))]
    {
        let _ = database;
        Ok(())
    }
}
