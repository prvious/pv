use std::io;

use data_encoding::BASE64;

use super::system;
use crate::ca::is_pv_ca_metadata;
use crate::{KeychainCertificate, KeychainTrustResult, LocalCaMetadata};

const SCRIPT: &str = include_str!("roots.ps1");

pub(super) async fn inspect() -> io::Result<Vec<KeychainCertificate>> {
    let response = system::run(SCRIPT, &[("PV_ROOT_ACTION", "inspect")]).await?;
    let mut certificates = Vec::new();
    for line in response.lines() {
        let (store, encoded) = line
            .split_once(' ')
            .ok_or_else(|| io::Error::other("invalid Windows certificate store response"))?;
        let der = BASE64
            .decode(encoded.as_bytes())
            .map_err(io::Error::other)?;
        let Ok(metadata) = LocalCaMetadata::from_certificate_der(&der) else {
            continue;
        };
        if !is_pv_ca_metadata(&metadata) {
            continue;
        }
        let trust = match store {
            "Root" => KeychainTrustResult::TrustRoot,
            "Disallowed" => KeychainTrustResult::Deny,
            _ => return Err(io::Error::other("invalid Windows certificate store")),
        };
        certificates.push(KeychainCertificate { metadata, trust });
    }
    Ok(certificates)
}

pub(super) async fn trust(encoded: &str, fingerprint: &str) -> io::Result<()> {
    let der = BASE64
        .decode(encoded.as_bytes())
        .map_err(io::Error::other)?;
    let metadata = LocalCaMetadata::from_certificate_der(&der).map_err(io::Error::other)?;
    if !is_pv_ca_metadata(&metadata) || metadata.fingerprint != fingerprint {
        return Err(io::Error::other(
            "expected a PV root certificate with the requested fingerprint",
        ));
    }
    system::run(
        SCRIPT,
        &[
            ("PV_ROOT_ACTION", "trust"),
            ("PV_ROOT_DER", encoded),
            ("PV_ROOT_SHA256", fingerprint),
        ],
    )
    .await?;
    Ok(())
}

pub(super) async fn remove(fingerprint: &str) -> io::Result<()> {
    if inspect().await?.iter().any(|certificate| {
        certificate.metadata.fingerprint == fingerprint
            && certificate.trust == KeychainTrustResult::TrustRoot
    }) {
        system::run(
            SCRIPT,
            &[
                ("PV_ROOT_ACTION", "remove"),
                ("PV_ROOT_SHA256", fingerprint),
            ],
        )
        .await?;
    }
    Ok(())
}

pub fn trusted_ca_certificates() -> crate::Result<Vec<KeychainCertificate>> {
    crate::current_thread_runtime()
        .map_err(crate::error::integration_error)?
        .block_on(inspect())
        .map_err(crate::error::integration_error)
}
