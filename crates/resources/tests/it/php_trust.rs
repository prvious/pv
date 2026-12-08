#[cfg(target_os = "macos")]
use std::os::unix::fs::MetadataExt as _;

#[cfg(target_os = "macos")]
use anyhow::Context;
use anyhow::Result;
use camino_tempfile::tempdir;
use platform::{KeychainCertificate, PlatformError, SystemTrustInspector};
#[cfg(target_os = "macos")]
use platform::{KeychainTrustResult, generate_local_ca};
use resources::php_trust::refresh;
#[cfg(target_os = "macos")]
use sha2::{Digest, Sha256};
use state::{PvPaths, fs};
#[cfg(target_os = "macos")]
use webpki_root_certs::TLS_SERVER_ROOT_CERTS;

#[derive(Default)]
struct TrustStore {
    certificates: Vec<KeychainCertificate>,
    error: Option<&'static str>,
}

impl SystemTrustInspector for TrustStore {
    fn trusted_certificates(&self) -> Result<Vec<KeychainCertificate>, PlatformError> {
        match self.error {
            Some(error) => Err(PlatformError::Keychain(error.to_owned())),
            None => Ok(self.certificates.clone()),
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn php_trust_refreshes_the_bundle_only_when_its_certificates_change() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path());
    let ca = generate_local_ca()?;
    let extra_certificate = generate_local_ca()?
        .certificate_pem
        .replace("CERTIFICATE-----", "TRUSTED CERTIFICATE-----");
    fs::write_sensitive_file(
        &paths.ca_certificate(),
        &format!("{}{extra_certificate}", ca.certificate_pem),
    )?;
    let trusted = TrustStore {
        certificates: vec![KeychainCertificate {
            metadata: ca.metadata,
            trust: KeychainTrustResult::TrustRoot,
        }],
        ..TrustStore::default()
    };
    let untrusted = TrustStore::default();
    let directory = paths.config().join("php-trust");
    let bundle_path = directory.join("ca-bundle.pem");
    let active_path = directory.join("active");

    assert!(refresh(&paths, &untrusted)?.changed);
    let mozilla = fs::read_to_string(&bundle_path)?;
    let actual_roots = pem::parse_many(&mozilla)?;
    let mut expected_roots: Vec<&[u8]> = TLS_SERVER_ROOT_CERTS.iter().map(AsRef::as_ref).collect();
    expected_roots.sort_unstable();
    assert_eq!(
        actual_roots
            .iter()
            .map(pem::Pem::contents)
            .collect::<Vec<_>>(),
        expected_roots
    );

    let mozilla_digest = fs::read_to_string(&active_path)?;
    assert!(!refresh(&paths, &trusted)?.changed);
    assert_eq!(fs::read_to_string(&bundle_path)?, mozilla);
    fs::write_sensitive_file(&paths.ca_private_key(), &ca.private_key_pem)?;
    assert!(refresh(&paths, &trusted)?.changed);
    let with_ca = format!("{mozilla}{}", ca.certificate_pem);
    assert_eq!(fs::read_to_string(&bundle_path)?, with_ca);
    let digest = format!("{:x}", Sha256::digest(with_ca.as_bytes()));
    assert_eq!(fs::read_to_string(&active_path)?, digest);
    let ini = directory.join(digest).join("conf.d/60-pv-trust.ini");
    let before = [&bundle_path, &ini, &active_path]
        .map(|path| fs::open_read_file(path)?.context("expected prepared PHP trust file"));
    assert!(!refresh(&paths, &trusted)?.changed);
    for file in before {
        assert_eq!(file?.metadata()?.nlink(), 1);
    }

    let unreadable = TrustStore {
        error: Some("fixture keychain failure"),
        ..TrustStore::default()
    };
    for (inspector, expected_error) in [
        (&untrusted, None),
        (
            &unreadable,
            Some("macOS keychain inspection failed: fixture keychain failure"),
        ),
    ] {
        refresh(&paths, &trusted)?;
        let outcome = refresh(&paths, inspector)?;
        assert!(outcome.changed);
        assert_eq!(outcome.inspection_error.as_deref(), expected_error);
        assert_eq!(fs::read_to_string(&bundle_path)?, mozilla);
        assert_eq!(fs::read_to_string(&active_path)?, mozilla_digest);
        assert!(fs::path_is_file(&ini)?);
    }

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn php_trust_publishes_the_bundle_before_the_ini() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path());
    let directory = paths.config().join("php-trust");
    let bundle_path = directory.join("ca-bundle.pem");
    let active_path = directory.join("active");
    let inspector = TrustStore::default();
    fs::ensure_user_dir(&bundle_path)?;

    assert!(refresh(&paths, &inspector).is_err());
    assert!(
        fs::read_dir_paths(&directory)?
            .iter()
            .all(|path| { path == &bundle_path || path == &directory.join("write.lock") })
    );

    fs::rename(&bundle_path, &tempdir.path().join("blocking-directory"))?;
    refresh(&paths, &inspector)?;
    let digest = fs::read_to_string(&active_path)?;
    let ini = directory.join(digest).join("conf.d/60-pv-trust.ini");
    assert_eq!(
        fs::read_to_string(&ini)?,
        format!("openssl.cafile = ${{openssl.cafile:-${{curl.cainfo:-\"{bundle_path}\"}}}}\n")
    );

    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn php_trust_leaves_system_bundle_configuration_alone_on_linux() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path());
    assert!(!refresh(&paths, &TrustStore::default())?.changed);
    let environment =
        resources::php_runtime_environment(&paths, "8.4", "8.4", tempdir.path(), &[])?;
    assert_eq!(
        environment,
        resources::php_track_environment(&paths, "8.4")?
    );
    assert!(!fs::path_entry_exists(paths.config())?);
    Ok(())
}
