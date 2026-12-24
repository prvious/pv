#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::has_custom_macos_ca_trust;
#[cfg(target_os = "macos")]
pub(crate) mod openssl;

use std::collections::BTreeSet;

use camino::Utf8Path;
use serde::{Deserialize, Serialize};

use crate::LocalCaMetadata;
#[cfg(target_os = "macos")]
use crate::PlatformError;
use crate::Result;
use crate::ca::is_pv_ca_metadata;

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
    inspect: impl FnOnce() -> Result<Vec<KeychainCertificate>>,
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
    local.system_trust(&certificates)
}

impl LocalCaMetadata {
    pub fn system_trust(&self, certificates: &[KeychainCertificate]) -> TrustDomainState {
        let fingerprint = self.fingerprint.clone();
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
                stale = Some(certificate.metadata.fingerprint.clone());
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
}

pub fn installed_pv_ca_fingerprints(
    certificates: impl IntoIterator<Item = KeychainCertificate>,
) -> Vec<String> {
    let fingerprints = certificates
        .into_iter()
        .filter(|certificate| {
            is_pv_ca_metadata(&certificate.metadata)
                // An unindexed Linux anchor becomes trusted again on the next
                // system bundle rebuild. Keep those in the removal set too.
                && (cfg!(target_os = "linux") || certificate.trust != KeychainTrustResult::Unspecified)
        })
        .map(|certificate| certificate.metadata.fingerprint)
        .collect::<BTreeSet<_>>();

    fingerprints.into_iter().collect()
}

pub fn trust_system_ca(certificate_path: &Utf8Path) -> Result<()> {
    let certificate_pem = state::fs::read_to_string(certificate_path)?;
    let metadata = LocalCaMetadata::from_certificate_pem(&certificate_pem)?;
    crate::PrivilegedHelperClient.apply_ca(&metadata.fingerprint)
}

pub fn untrust_system_ca(fingerprint: &str) -> Result<()> {
    crate::PrivilegedHelperClient.remove_ca(fingerprint)
}

#[cfg(target_os = "macos")]
pub fn trusted_ca_certificates() -> Result<Vec<KeychainCertificate>> {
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
        if let Ok(metadata) = LocalCaMetadata::from_certificate_der(&certificate.to_der()) {
            certificates.push(KeychainCertificate { metadata, trust });
        }
    }

    Ok(certificates)
}

// macOS browsers use the system store. There is no separate database to update.
#[cfg(target_os = "macos")]
pub fn inspect_browser_ca_trust(_: &Utf8Path, _: &LocalCaMetadata) -> TrustDomainState {
    TrustDomainState::Unknown {
        reason: "browser trust uses the system store on this platform".to_owned(),
    }
}

#[cfg(target_os = "macos")]
pub fn trust_browser_ca(_: &Utf8Path, _: &Utf8Path) -> Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn untrust_browser_ca(_: &Utf8Path) -> Result<()> {
    Ok(())
}
