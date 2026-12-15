use std::io;
use std::io::Cursor;

use camino::{Utf8Path, Utf8PathBuf};
#[cfg(target_os = "macos")]
use pem::{EncodeConfig, LineEnding, Pem};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, PublicKeyData, date_time_ymd,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::FromDer;
use x509_parser::prelude::X509Certificate;

use crate::error::PlatformError;

pub(crate) const PV_CA_COMMON_NAME: &str = "PV Local Development CA";
pub(crate) const PV_CA_ORGANIZATION: &str = "PV";
const PROJECT_CERTIFICATE_MAX_VALIDITY: Duration = Duration::days(366);
const PROJECT_CERTIFICATE_MIN_REMAINING: Duration = Duration::days(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedLocalCa {
    pub certificate_pem: String,
    pub private_key_pem: String,
    pub metadata: LocalCaMetadata,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedProjectCertificate {
    pub certificate_pem: String,
    pub private_key_pem: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LocalCaMetadata {
    pub common_name: String,
    pub organization: Option<String>,
    pub fingerprint: String,
    pub is_ca: bool,
    pub can_sign_certificates: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CaFileState {
    Missing,
    Current(LocalCaMetadata),
    RepairRequired(CaRepairReason),
    Unreadable { path: Utf8PathBuf, message: String },
}

impl CaFileState {
    pub fn metadata(&self) -> Option<&LocalCaMetadata> {
        match self {
            Self::Current(metadata) => Some(metadata),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CaRepairReason {
    OneFileMissing,
    MalformedCertificate,
    MalformedPrivateKey,
    InvalidCaShape,
    KeyMismatch,
}

pub fn generate_local_ca() -> Result<GeneratedLocalCa, PlatformError> {
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut distinguished_name = DistinguishedName::new();
    distinguished_name.push(DnType::CommonName, PV_CA_COMMON_NAME);
    distinguished_name.push(DnType::OrganizationName, PV_CA_ORGANIZATION);
    let mut params = CertificateParams::default();
    params.not_before = date_time_ymd(2026, 1, 1);
    params.not_after = date_time_ymd(2036, 1, 1);
    params.distinguished_name = distinguished_name;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::CrlSign,
    ];
    let certificate = params.self_signed(&key_pair)?;
    let certificate_pem = certificate.pem();
    let private_key_pem = key_pair.serialize_pem();
    let metadata = LocalCaMetadata::from_pem_pair(&certificate_pem, &private_key_pem)?;

    Ok(GeneratedLocalCa {
        certificate_pem,
        private_key_pem,
        metadata,
    })
}

pub fn generate_project_certificate(
    primary_hostname: &str,
    ca_certificate_pem: &str,
    ca_private_key_pem: &str,
) -> Result<GeneratedProjectCertificate, PlatformError> {
    let now = OffsetDateTime::now_utc();
    sign_project_certificate(
        primary_hostname,
        ca_certificate_pem,
        ca_private_key_pem,
        now - Duration::days(1),
        now + Duration::days(365),
    )
}

pub fn sign_project_certificate(
    primary_hostname: &str,
    ca_certificate_pem: &str,
    ca_private_key_pem: &str,
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
) -> Result<GeneratedProjectCertificate, PlatformError> {
    let ca_key_pair = KeyPair::from_pem(ca_private_key_pem)
        .map_err(PlatformError::ProjectCertificateGeneration)?;
    let issuer = Issuer::from_ca_cert_pem(ca_certificate_pem, ca_key_pair)
        .map_err(PlatformError::ProjectCertificateGeneration)?;
    let mut params = CertificateParams::new(vec![primary_hostname.to_string()])
        .map_err(PlatformError::ProjectCertificateGeneration)?;
    params.not_before = not_before;
    params.not_after = not_after;
    params
        .distinguished_name
        .push(DnType::CommonName, primary_hostname);
    params.use_authority_key_identifier_extension = true;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(PlatformError::ProjectCertificateGeneration)?;
    let certificate = params
        .signed_by(&key_pair, &issuer)
        .map_err(PlatformError::ProjectCertificateGeneration)?;

    Ok(GeneratedProjectCertificate {
        certificate_pem: certificate.pem(),
        private_key_pem: key_pair.serialize_pem(),
    })
}

pub fn project_certificate_matches(
    certificate_chain_pem: &str,
    private_key_pem: &str,
    primary_hostname: &str,
    ca_certificate_pem: &str,
) -> bool {
    let Ok(certificate_der) = first_certificate_der_from_pem(certificate_chain_pem) else {
        return false;
    };
    let Ok(ca_certificate_der) = certificate_der_from_pem(ca_certificate_pem) else {
        return false;
    };
    let Ok(key_pair) = KeyPair::from_pem(private_key_pem) else {
        return false;
    };
    let Ok((_remaining, certificate)) = X509Certificate::from_der(&certificate_der) else {
        return false;
    };
    let Ok((_remaining, ca_certificate)) = X509Certificate::from_der(&ca_certificate_der) else {
        return false;
    };

    if certificate.public_key().raw != key_pair.subject_public_key_info().as_slice() {
        return false;
    }
    if certificate
        .verify_signature(Some(&ca_certificate.tbs_certificate.subject_pki))
        .is_err()
    {
        return false;
    }

    let now = OffsetDateTime::now_utc();
    let validity = certificate.validity();
    let not_before = validity.not_before.to_datetime();
    let not_after = validity.not_after.to_datetime();

    if not_before > now || not_after < now {
        return false;
    }
    if not_after - not_before > PROJECT_CERTIFICATE_MAX_VALIDITY {
        return false;
    }
    if not_after - now <= PROJECT_CERTIFICATE_MIN_REMAINING {
        return false;
    }

    certificate_has_dns_name(&certificate, primary_hostname)
}

impl LocalCaMetadata {
    pub fn from_pem_pair(
        certificate_pem: &str,
        private_key_pem: &str,
    ) -> Result<Self, PlatformError> {
        let certificate_der =
            certificate_der_from_pem(certificate_pem).map_err(|_| PlatformError::X509)?;
        let key_pair =
            KeyPair::from_pem(private_key_pem).map_err(|_| PlatformError::MalformedPrivateKey)?;
        let (_remaining, certificate) =
            X509Certificate::from_der(&certificate_der).map_err(|_| PlatformError::X509)?;
        let metadata = Self::from_certificate(&certificate, &certificate_der)?;
        if !is_pv_ca_metadata(&metadata) {
            return Err(PlatformError::InvalidCaShape);
        }
        if certificate.public_key().raw != key_pair.subject_public_key_info().as_slice() {
            return Err(PlatformError::KeyMismatch);
        }
        Ok(metadata)
    }

    pub fn from_certificate_pem(certificate_pem: &str) -> Result<Self, PlatformError> {
        let certificate_der =
            certificate_der_from_pem(certificate_pem).map_err(|_| PlatformError::X509)?;
        Self::from_certificate_der(&certificate_der)
    }

    pub(crate) fn from_certificate_der(der: &[u8]) -> Result<Self, PlatformError> {
        let (_, certificate) = X509Certificate::from_der(der).map_err(|_| PlatformError::X509)?;
        Self::from_certificate(&certificate, der)
    }

    fn from_certificate(
        certificate: &X509Certificate<'_>,
        der: &[u8],
    ) -> Result<Self, PlatformError> {
        let common_name = certificate
            .subject()
            .iter_common_name()
            .next()
            .and_then(|name| name.as_str().ok())
            .ok_or(PlatformError::InvalidCaShape)?
            .to_string();
        let organization = certificate
            .subject()
            .iter_organization()
            .next()
            .and_then(|name| name.as_str().ok())
            .map(ToString::to_string);
        let basic_constraints = certificate
            .basic_constraints()
            .map_err(|_| PlatformError::InvalidCaShape)?
            .ok_or(PlatformError::InvalidCaShape)?;
        let key_usage = certificate
            .key_usage()
            .map_err(|_| PlatformError::InvalidCaShape)?
            .ok_or(PlatformError::InvalidCaShape)?;

        Ok(Self {
            common_name,
            organization,
            fingerprint: format!("{:x}", Sha256::digest(der)),
            is_ca: basic_constraints.value.ca,
            can_sign_certificates: key_usage.value.key_cert_sign(),
        })
    }
}

pub fn inspect_local_ca_files(
    certificate_path: &Utf8Path,
    private_key_path: &Utf8Path,
) -> CaFileState {
    let read_pair = || {
        Ok::<_, pv_fs::Error>((
            pv_fs::read_optional_to_string(certificate_path)?,
            pv_fs::read_optional_to_string(private_key_path)?,
        ))
    };
    match read_pair() {
        Ok((None, None)) => CaFileState::Missing,
        Ok((Some(certificate), Some(key))) => {
            match LocalCaMetadata::from_pem_pair(&certificate, &key) {
                Ok(metadata) => CaFileState::Current(metadata),
                Err(error) => CaFileState::RepairRequired(repair_reason_from_ca_error(error)),
            }
        }
        Ok(_) => CaFileState::RepairRequired(CaRepairReason::OneFileMissing),
        Err(error) => CaFileState::Unreadable {
            message: error.to_string(),
            path: error.path,
        },
    }
}

pub(crate) fn is_pv_ca_metadata(metadata: &LocalCaMetadata) -> bool {
    metadata.common_name == PV_CA_COMMON_NAME
        && metadata.organization.as_deref() == Some(PV_CA_ORGANIZATION)
        && metadata.is_ca
        && metadata.can_sign_certificates
}

#[cfg(target_os = "macos")]
pub(crate) fn certificate_pem(der: Vec<u8>) -> String {
    pem::encode_config(
        &Pem::new("CERTIFICATE", der),
        EncodeConfig::new().set_line_ending(LineEnding::LF),
    )
}

pub(crate) fn certificate_der_from_pem(certificate_pem: &str) -> Result<Vec<u8>, io::Error> {
    let mut reader = Cursor::new(certificate_pem.as_bytes());
    let certificates = rustls_pemfile::certs(&mut reader).collect::<Result<Vec<_>, _>>()?;

    match certificates.as_slice() {
        [certificate] => Ok(certificate.as_ref().to_vec()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected exactly one certificate PEM block",
        )),
    }
}

fn first_certificate_der_from_pem(certificate_pem: &str) -> Result<Vec<u8>, io::Error> {
    let mut reader = Cursor::new(certificate_pem.as_bytes());
    let mut certificates = rustls_pemfile::certs(&mut reader);

    match certificates.next().transpose()? {
        Some(certificate) => Ok(certificate.as_ref().to_vec()),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected at least one certificate PEM block",
        )),
    }
}

fn certificate_has_dns_name(certificate: &X509Certificate<'_>, primary_hostname: &str) -> bool {
    let Ok(Some(subject_alternative_name)) = certificate.subject_alternative_name() else {
        return false;
    };

    subject_alternative_name
        .value
        .general_names
        .iter()
        .any(|name| matches!(name, GeneralName::DNSName(hostname) if *hostname == primary_hostname))
}

fn repair_reason_from_ca_error(error: PlatformError) -> CaRepairReason {
    match error {
        PlatformError::X509 => CaRepairReason::MalformedCertificate,
        PlatformError::MalformedPrivateKey => CaRepairReason::MalformedPrivateKey,
        PlatformError::InvalidCaShape => CaRepairReason::InvalidCaShape,
        PlatformError::KeyMismatch => CaRepairReason::KeyMismatch,
        _ => CaRepairReason::InvalidCaShape,
    }
}
