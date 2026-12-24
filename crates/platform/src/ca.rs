use std::{fmt, io};

use camino::Utf8PathBuf;
use pem::{EncodeConfig, LineEnding, Pem};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, CidrSubnet, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    NameConstraints, PKCS_ECDSA_P256_SHA256, PublicKeyData,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use state::{PvPaths, fs, identity};
use time::{Duration, OffsetDateTime};
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::FromDer;
use x509_parser::prelude::X509Certificate;

use crate::error::{PlatformError, Result};

pub(crate) const PV_CA_COMMON_NAME: &str = "PV Local Development CA";
pub(crate) const PV_CA_ORGANIZATION: &str = "PV";
const INTERMEDIATE_COMMON_NAME: &str = "PV .test Intermediate CA";
const DNS_CONSTRAINT: &str = ".test";
const CA_LIFETIME: Duration = Duration::days(3650);
const CA_RENEWAL_MARGIN: Duration = Duration::days(30);
const PROJECT_CERTIFICATE_MAX_VALIDITY: Duration = Duration::days(366);
const PROJECT_CERTIFICATE_MIN_REMAINING: Duration = Duration::days(30);

/// PV trusts only the root. The only persisted signing key belongs to the intermediate.
pub struct LocalCa {
    pub certificate_pem: String,
    pub intermediate_pem: String,
    pub intermediate_key_pem: String,
    pub metadata: LocalCaMetadata,
    not_after: OffsetDateTime,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectCertificate {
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
    /// Even if the signing key or intermediate is lost, the public root can
    /// still identify the trust record to inspect or remove.
    pub fn root_metadata(&self, paths: &PvPaths) -> Option<LocalCaMetadata> {
        match self {
            Self::Current(metadata) => Some(metadata.clone()),
            Self::Missing => None,
            _ => {
                let pem = fs::read_to_string(&paths.ca_certificate()).ok()?;
                LocalCaMetadata::from_certificate_pem(&pem)
                    .ok()
                    .filter(is_pv_ca_metadata)
            }
        }
    }
}

impl fmt::Display for CaFileState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => formatter.write_str("missing files"),
            Self::Current(_) => formatter.write_str("current"),
            Self::RepairRequired(reason) => reason.fmt(formatter),
            Self::Unreadable { path, message } => write!(formatter, "{path}: {message}"),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CaRepairReason {
    #[error("incomplete certificate chain or missing signing key")]
    Incomplete,
    #[error("the CA expires within 30 days")]
    Expiring,
    #[error("malformed certificate")]
    MalformedCertificate,
    #[error("malformed signing key")]
    MalformedPrivateKey,
    #[error("the CA is invalid or does not match PV’s .test policy")]
    InvalidCaShape,
    #[error("the signing key does not match the intermediate")]
    KeyMismatch,
}

pub fn generate_local_ca() -> Result<LocalCa> {
    issue_local_ca(OffsetDateTime::now_utc())
}

fn issue_local_ca(now: OffsetDateTime) -> Result<LocalCa> {
    // The root key never leaves this function, even for a renewal.
    let root = CertifiedIssuer::self_signed(
        ca_params(PV_CA_COMMON_NAME, 1, now),
        KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?,
    )?;
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = ca_params(INTERMEDIATE_COMMON_NAME, 0, now);
    params.use_authority_key_identifier_extension = true;
    let intermediate = params.signed_by(&key, &root)?;
    LocalCa::from_pem(root.pem(), intermediate.pem(), key.serialize_pem())
}

fn ca_params(name: &str, path_length: u8, now: OffsetDateTime) -> CertificateParams {
    let mut distinguished_name = DistinguishedName::new();
    distinguished_name.push(DnType::CommonName, name);
    distinguished_name.push(DnType::OrganizationName, PV_CA_ORGANIZATION);
    let mut params = CertificateParams::default();
    params.not_before = now - Duration::days(1);
    params.not_after = now + CA_LIFETIME;
    params.distinguished_name = distinguished_name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(path_length));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    // Some clients ignore constraints on a trust anchor. Repeat them on the issuer.
    // Restricting DNS names alone leaves IP addresses unrestricted.
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![GeneralSubtree::DnsName(DNS_CONSTRAINT.to_owned())],
        excluded_subtrees: vec![
            GeneralSubtree::IpAddress(CidrSubnet::from_v4_prefix([0; 4], 0)),
            GeneralSubtree::IpAddress(CidrSubnet::from_v6_prefix([0; 16], 0)),
        ],
    });
    params
}

impl LocalCa {
    fn from_pem(
        certificate_pem: String,
        intermediate_pem: String,
        intermediate_key_pem: String,
    ) -> Result<Self> {
        let root_der = public_certificate_der(&certificate_pem)?;
        let root = parse_certificate(&root_der)?;
        let metadata = validate_root(&root, &root_der)?;
        let intermediate_der = public_certificate_der(&intermediate_pem)?;
        let intermediate = parse_certificate(&intermediate_der)?;
        let issuer = LocalCaMetadata::from_certificate(&intermediate, &intermediate_der)?;
        if issuer.common_name != INTERMEDIATE_COMMON_NAME
            || issuer.organization.as_deref() != Some(PV_CA_ORGANIZATION)
            || !issuer.can_sign_certificates
            || !has_ca_profile(&intermediate, 0)
            || intermediate.issuer() != root.subject()
            || intermediate.public_key() == root.public_key()
            || intermediate
                .verify_signature(Some(root.public_key()))
                .is_err()
        {
            return Err(PlatformError::InvalidCaShape);
        }
        let key = KeyPair::from_pem(&intermediate_key_pem)
            .map_err(|_| PlatformError::MalformedPrivateKey)?;
        if intermediate.public_key().raw != key.subject_public_key_info().as_slice() {
            return Err(PlatformError::KeyMismatch);
        }
        let not_after = intermediate
            .validity()
            .not_after
            .to_datetime()
            .min(root.validity().not_after.to_datetime());
        Ok(Self {
            certificate_pem,
            intermediate_pem,
            intermediate_key_pem,
            metadata,
            not_after,
        })
    }

    /// Publish the root last. An interrupted write leaves an incomplete or mismatched
    /// chain that the next trust operation can identify before changing trust.
    pub fn write(&self, paths: &PvPaths) -> state::Result<()> {
        fs::write_sensitive_file(&paths.ca_intermediate_key(), &self.intermediate_key_pem)?;
        fs::write_sensitive_file(&paths.ca_intermediate_certificate(), &self.intermediate_pem)?;
        fs::write_sensitive_file(&paths.ca_certificate(), &self.certificate_pem)
    }

    /// Keep valid chains usable during the renewal window until a foreground command
    /// can replace system and browser trust together.
    pub fn read(paths: &PvPaths) -> Result<Self> {
        Self::load(paths).map_err(|state| PlatformError::LocalCaUnavailable { state })
    }

    fn load(paths: &PvPaths) -> std::result::Result<Self, CaFileState> {
        let read = |path: Utf8PathBuf| {
            fs::read_optional_to_string(&path).map_err(|error| CaFileState::Unreadable {
                message: error.to_string(),
                path: error.path,
            })
        };
        match (
            read(paths.ca_certificate())?,
            read(paths.ca_intermediate_certificate())?,
            read(paths.ca_intermediate_key())?,
        ) {
            (None, None, None) => Err(CaFileState::Missing),
            (Some(root), Some(intermediate), Some(key)) => Self::from_pem(root, intermediate, key)
                .map_err(|error| CaFileState::RepairRequired(repair_reason_from_ca_error(error))),
            _ => Err(CaFileState::RepairRequired(CaRepairReason::Incomplete)),
        }
    }

    pub fn generate_project_certificate(
        &self,
        primary_hostname: &str,
    ) -> Result<ProjectCertificate> {
        let now = OffsetDateTime::now_utc();
        self.sign_project_certificate(
            primary_hostname,
            now - Duration::days(1),
            (now + Duration::days(365)).min(self.not_after),
        )
    }

    pub fn sign_project_certificate(
        &self,
        primary_hostname: &str,
        not_before: OffsetDateTime,
        not_after: OffsetDateTime,
    ) -> Result<ProjectCertificate> {
        identity::validate_hostname(primary_hostname)
            .map_err(|_| PlatformError::InvalidProjectHostname)?;
        let ca_key_pair = KeyPair::from_pem(&self.intermediate_key_pem)
            .map_err(PlatformError::ProjectCertificateGeneration)?;
        let issuer = Issuer::from_ca_cert_pem(&self.intermediate_pem, ca_key_pair)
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

        Ok(ProjectCertificate {
            certificate_pem: format!("{}{}", certificate.pem(), self.intermediate_pem),
            private_key_pem: key_pair.serialize_pem(),
        })
    }
}

impl ProjectCertificate {
    pub fn matches(&self, primary_hostname: &str, ca: &LocalCa) -> bool {
        let Some(leaf) = self.certificate_pem.strip_suffix(&ca.intermediate_pem) else {
            return false;
        };
        let Ok(certificate_der) = public_certificate_der(leaf) else {
            return false;
        };
        let Ok(ca_certificate_der) = certificate_der_from_pem(&ca.intermediate_pem) else {
            return false;
        };
        let Ok(key_pair) = KeyPair::from_pem(&self.private_key_pem) else {
            return false;
        };
        let Ok(certificate) = parse_certificate(&certificate_der) else {
            return false;
        };
        let Ok(ca_certificate) = parse_certificate(&ca_certificate_der) else {
            return false;
        };

        if certificate.issuer() != ca_certificate.subject()
            || certificate.public_key().raw != key_pair.subject_public_key_info().as_slice()
        {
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

        not_before <= now
            && not_after > now
            && (not_after - now > PROJECT_CERTIFICATE_MIN_REMAINING || not_after == ca.not_after)
            && not_after - not_before <= PROJECT_CERTIFICATE_MAX_VALIDITY
            && certificate_has_dns_name(&certificate, primary_hostname)
    }
}

impl LocalCaMetadata {
    pub fn from_certificate_pem(certificate_pem: &str) -> Result<Self> {
        let certificate_der =
            certificate_der_from_pem(certificate_pem).map_err(|_| PlatformError::X509)?;
        Self::from_certificate_der(&certificate_der)
    }

    pub(crate) fn from_certificate_der(der: &[u8]) -> Result<Self> {
        let certificate = parse_certificate(der)?;
        Self::from_certificate(&certificate, der)
    }

    fn from_certificate(certificate: &X509Certificate<'_>, der: &[u8]) -> Result<Self> {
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

pub fn inspect_local_ca_files(paths: &PvPaths) -> CaFileState {
    match LocalCa::load(paths) {
        Ok(ca) if ca.not_after - OffsetDateTime::now_utc() <= CA_RENEWAL_MARGIN => {
            CaFileState::RepairRequired(CaRepairReason::Expiring)
        }
        Ok(ca) => CaFileState::Current(ca.metadata),
        Err(state) => state,
    }
}

fn parse_certificate(der: &[u8]) -> Result<X509Certificate<'_>> {
    match X509Certificate::from_der(der) {
        Ok(([], certificate)) => Ok(certificate),
        _ => Err(PlatformError::X509),
    }
}

/// The privileged helper only installs a constrained, self-signed PV root.
/// Discovery and removal must still recognize roots from older installations.
pub(crate) fn local_root_metadata(der: &[u8]) -> Result<LocalCaMetadata> {
    validate_root(&parse_certificate(der)?, der)
}

fn validate_root(root: &X509Certificate<'_>, der: &[u8]) -> Result<LocalCaMetadata> {
    let metadata = LocalCaMetadata::from_certificate(root, der)?;
    if !is_pv_ca_metadata(&metadata)
        || !has_ca_profile(root, 1)
        || root.issuer() != root.subject()
        || root.verify_signature(None).is_err()
    {
        return Err(PlatformError::InvalidCaShape);
    }
    Ok(metadata)
}

fn has_ca_profile(certificate: &X509Certificate<'_>, path_length: u32) -> bool {
    let (Ok(Some(basic)), Ok(Some(names)), Ok(Some(usage))) = (
        certificate.basic_constraints(),
        certificate.name_constraints(),
        certificate.extended_key_usage(),
    ) else {
        return false;
    };
    let usage = usage.value;
    let (Some([dns]), Some([v4, v6])) = (
        names.value.permitted_subtrees.as_deref(),
        names.value.excluded_subtrees.as_deref(),
    ) else {
        return false;
    };
    certificate.validity().is_valid()
        && basic.critical
        && basic.value.ca
        && basic.value.path_len_constraint == Some(path_length)
        && names.critical
        && dns.base == GeneralName::DNSName(DNS_CONSTRAINT)
        && v4.base == GeneralName::IPAddress(&[0; 8])
        && v6.base == GeneralName::IPAddress(&[0; 32])
        && usage.server_auth
        && !usage.any
        && !usage.client_auth
        && !usage.code_signing
        && !usage.email_protection
        && !usage.time_stamping
        && !usage.ocsp_signing
        && usage.other.is_empty()
}

pub(crate) fn is_pv_ca_metadata(metadata: &LocalCaMetadata) -> bool {
    metadata.common_name == PV_CA_COMMON_NAME
        && metadata.organization.as_deref() == Some(PV_CA_ORGANIZATION)
        && metadata.is_ca
        && metadata.can_sign_certificates
}

pub(crate) fn certificate_pem(der: Vec<u8>) -> String {
    pem::encode_config(
        &Pem::new("CERTIFICATE", der),
        EncodeConfig::new().set_line_ending(LineEnding::LF),
    )
}

// PV exposes the root and copies the intermediate into Project certificate chains.
// A PEM parser can silently skip other material, including a private key.
fn public_certificate_der(pem: &str) -> Result<Vec<u8>> {
    let der = certificate_der_from_pem(pem).map_err(|_| PlatformError::X509)?;
    if certificate_pem(der.clone()) != pem {
        return Err(PlatformError::X509);
    }
    Ok(der)
}

pub(crate) fn certificate_der_from_pem(certificate_pem: &str) -> io::Result<Vec<u8>> {
    let mut reader = certificate_pem.as_bytes();
    let certificates = rustls_pemfile::certs(&mut reader).collect::<io::Result<Vec<_>>>()?;

    match certificates.as_slice() {
        [certificate] => Ok(certificate.as_ref().to_vec()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected exactly one certificate PEM block",
        )),
    }
}

fn certificate_has_dns_name(certificate: &X509Certificate<'_>, primary_hostname: &str) -> bool {
    let Ok(Some(subject_alternative_name)) = certificate.subject_alternative_name() else {
        return false;
    };

    subject_alternative_name.value.general_names == [GeneralName::DNSName(primary_hostname)]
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

#[cfg(test)]
mod tests {
    use super::*;
    use camino_tempfile::tempdir;

    #[test]
    fn previous_roots_can_be_removed_but_cannot_be_installed() -> anyhow::Result<()> {
        let mut params = ca_params(PV_CA_COMMON_NAME, 1, OffsetDateTime::now_utc());
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.name_constraints = None;
        params.extended_key_usages.clear();
        let old = params.self_signed(&KeyPair::generate()?)?;
        let metadata = LocalCaMetadata::from_certificate_der(old.der())?;
        assert!(is_pv_ca_metadata(&metadata));
        assert!(matches!(
            local_root_metadata(old.der()),
            Err(PlatformError::InvalidCaShape)
        ));
        Ok(())
    }

    #[test]
    fn renewal_keeps_the_current_chain_usable_until_the_foreground_can_replace_it()
    -> anyhow::Result<()> {
        let directory = tempdir()?;
        let paths = PvPaths::for_home(directory.path());
        let now = OffsetDateTime::now_utc();
        let issued = now - CA_LIFETIME + Duration::days(15);
        let ca = issue_local_ca(issued)?;
        ca.write(&paths)?;
        assert_eq!(
            inspect_local_ca_files(&paths),
            CaFileState::RepairRequired(CaRepairReason::Expiring)
        );
        let ca = LocalCa::read(&paths)?;
        let project = ca.generate_project_certificate("app.test")?;
        assert!(project.matches("app.test", &ca));
        let leaf = certificate_der_from_pem(
            project
                .certificate_pem
                .strip_suffix(&ca.intermediate_pem)
                .unwrap(),
        )?;
        assert_eq!(
            parse_certificate(&leaf)?.validity().not_after.to_datetime(),
            ca.not_after
        );
        assert!(issue_local_ca(now - CA_LIFETIME - Duration::days(1)).is_err());
        Ok(())
    }
}
