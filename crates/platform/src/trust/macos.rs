use std::ptr;

use camino::Utf8Path;
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use security_framework::base::Error;
use security_framework::certificate::SecCertificate;
use security_framework::policy::SecPolicy;
use security_framework::secure_transport::SslProtocolSide;
use security_framework::trust_settings::{Domain, TrustSettings};
use security_framework_sys::base::SecCertificateRef;
use security_framework_sys::base::{
    errSecItemNotFound as ERR_SEC_ITEM_NOT_FOUND,
    errSecNoTrustSettings as ERR_SEC_NO_TRUST_SETTINGS, errSecSuccess as ERR_SEC_SUCCESS,
};
use security_framework_sys::trust_settings::{
    SecTrustSettingsCopyTrustSettings, SecTrustSettingsDomain,
    kSecTrustSettingsResultTrustRoot as TRUST_ROOT,
};
use sha1::{Digest, Sha1};

use super::NativeSystemTrustInspector;
use crate::ca::{certificate_der_from_pem, is_pv_ca_metadata, pem_from_der};
use crate::command::run_system_command;
use crate::{LocalCaMetadata, PlatformError};

const SYSTEM_KEYCHAIN_PATH: &str = "/Library/Keychains/System.keychain";

unsafe extern "C" {
    fn SecTrustSettingsRemoveTrustSettings(
        certificate: SecCertificateRef,
        domain: SecTrustSettingsDomain,
    ) -> i32;
}

pub(super) enum AdminTrustSettings {
    Missing,
    Orphaned,
    Present(CFArray<CFType>),
}

pub(crate) trait SystemCaTrust {
    fn admin_settings(
        &self,
        certificate: &SecCertificate,
    ) -> Result<Option<CFArray<CFType>>, PlatformError>;
    fn admin_certificates(&self) -> Result<impl Iterator<Item = SecCertificate>, PlatformError>;
    fn remove_admin_settings(&self, certificate: &SecCertificate) -> Result<(), PlatformError>;
    fn delete_certificate(&self, fingerprint: &str) -> Result<(), PlatformError>;
    fn apply(&self, certificate: &Utf8Path) -> Result<(), PlatformError>;
}

impl SystemCaTrust for NativeSystemTrustInspector {
    fn admin_settings(
        &self,
        certificate: &SecCertificate,
    ) -> Result<Option<CFArray<CFType>>, PlatformError> {
        let mut settings: CFArrayRef = ptr::null();
        // SAFETY: certificate owns a valid reference for the call and settings is a writable
        // out-pointer. On success the API transfers ownership of the returned array.
        let result = unsafe {
            SecTrustSettingsCopyTrustSettings(
                certificate.as_concrete_TypeRef(),
                Domain::Admin.into(),
                &mut settings,
            )
        };
        match result {
            ERR_SEC_ITEM_NOT_FOUND | ERR_SEC_NO_TRUST_SETTINGS => return Ok(None),
            ERR_SEC_SUCCESS if !settings.is_null() => {}
            ERR_SEC_SUCCESS => {
                return Err(PlatformError::Keychain(
                    "admin trust settings returned no array for PV's CA".to_owned(),
                ));
            }
            error => return Err(keychain_error(Error::from_code(error))),
        }
        // SAFETY: the successful copy provided this non-null, retained CFArray.
        Ok(Some(unsafe { CFArray::wrap_under_create_rule(settings) }))
    }

    fn admin_certificates(&self) -> Result<impl Iterator<Item = SecCertificate>, PlatformError> {
        TrustSettings::new(Domain::Admin)
            .iter()
            .map_err(keychain_error)
    }

    fn remove_admin_settings(&self, certificate: &SecCertificate) -> Result<(), PlatformError> {
        // SAFETY: certificate owns a valid reference for the duration of the call.
        let result = unsafe {
            SecTrustSettingsRemoveTrustSettings(
                certificate.as_concrete_TypeRef(),
                Domain::Admin.into(),
            )
        };
        match result {
            ERR_SEC_SUCCESS | ERR_SEC_ITEM_NOT_FOUND | ERR_SEC_NO_TRUST_SETTINGS => Ok(()),
            error => Err(keychain_error(Error::from_code(error))),
        }
    }

    fn delete_certificate(&self, fingerprint: &str) -> Result<(), PlatformError> {
        run_system_command(
            "/usr/bin/security",
            &[
                "delete-certificate",
                "-Z",
                &fingerprint.to_ascii_uppercase(),
                SYSTEM_KEYCHAIN_PATH,
            ],
        )
    }

    fn apply(&self, certificate: &Utf8Path) -> Result<(), PlatformError> {
        run_system_command(
            "/usr/bin/security",
            &[
                "add-trusted-cert",
                "-d",
                "-r",
                "trustRoot",
                "-p",
                "ssl",
                "-k",
                SYSTEM_KEYCHAIN_PATH,
                certificate.as_str(),
            ],
        )
    }
}

pub(super) fn admin_ca_settings(
    keychain: &impl SystemCaTrust,
    certificate: &SecCertificate,
) -> Result<AdminTrustSettings, PlatformError> {
    let Some(settings) = keychain.admin_settings(certificate)? else {
        return Ok(AdminTrustSettings::Missing);
    };

    // Admin settings are indexed by SHA-1. Require the exact DER before using them and
    // refuse to clear a record if an installed certificate shares the SHA-1.
    let der = certificate.to_der();
    let digest = Sha1::digest(&der);
    let mut exact = false;
    for candidate in keychain.admin_certificates()? {
        let candidate_der = candidate.to_der();
        if candidate_der == der {
            exact = true;
        } else if Sha1::digest(&candidate_der) == digest {
            return Err(PlatformError::Keychain(
                "PV's CA shares an admin trust settings record with another certificate".to_owned(),
            ));
        }
    }
    Ok(if exact {
        AdminTrustSettings::Present(settings)
    } else {
        AdminTrustSettings::Orphaned
    })
}

pub(super) fn remove_ca_trust(
    fingerprint: &str,
    keychain: &impl SystemCaTrust,
) -> Result<(), PlatformError> {
    for certificate in keychain.admin_certificates()? {
        let pem = pem_from_der("CERTIFICATE", &certificate.to_der());
        if let Ok(metadata) = LocalCaMetadata::from_certificate_pem(&pem)
            && metadata.fingerprint == fingerprint
            && is_pv_ca_metadata(&metadata)
        {
            if matches!(
                admin_ca_settings(keychain, &certificate)?,
                AdminTrustSettings::Present(_)
            ) {
                keychain.remove_admin_settings(&certificate)?;
            }
            return keychain.delete_certificate(fingerprint);
        }
    }
    Ok(())
}

pub(super) fn certificate_from_der(der: &[u8]) -> Result<SecCertificate, PlatformError> {
    SecCertificate::from_der(der).map_err(keychain_error)
}

fn keychain_error(error: Error) -> PlatformError {
    PlatformError::Keychain(error.to_string())
}

/// Checks whether PV's certificate has admin settings outside its SSL server trust policy.
pub fn has_custom_macos_ca_trust(certificate: &Utf8Path) -> Result<bool, PlatformError> {
    let pem = state::fs::read_to_string(certificate)
        .map_err(|error| PlatformError::Keychain(error.to_string()))?;
    let der = certificate_der_from_pem(&pem)
        .map_err(|error| PlatformError::Keychain(error.to_string()))?;
    let settings = admin_ca_settings(&NativeSystemTrustInspector, &certificate_from_der(&der)?)?;
    Ok(
        matches!(settings, AdminTrustSettings::Present(ref settings) if !is_pv_ssl_server_trust(settings)),
    )
}

pub(super) fn is_pv_ssl_server_trust(settings: &CFArray<CFType>) -> bool {
    let Some(setting) = settings.get(0).filter(|_| settings.len() == 1) else {
        return false;
    };
    // The SSL server policy must be unconstrained. macOS may omit the default TrustRoot result.
    let pairs = [
        (
            CFString::from_static_string("kSecTrustSettingsPolicy"),
            SecPolicy::create_ssl(SslProtocolSide::SERVER, None).into_CFType(),
        ),
        (
            CFString::from_static_string("kSecTrustSettingsPolicyName"),
            CFString::from_static_string("sslServer").into_CFType(),
        ),
        (
            CFString::from_static_string("kSecTrustSettingsResult"),
            CFNumber::from(i64::from(TRUST_ROOT)).into_CFType(),
        ),
    ];
    [&pairs[..2], &pairs[..]]
        .into_iter()
        .any(|pairs| *setting == CFDictionary::from_CFType_pairs(pairs).as_CFType())
}
