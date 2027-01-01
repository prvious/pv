use std::sync::Arc;

use anyhow::{Context, Result};
use camino_tempfile::tempdir;
use insta::{Settings, assert_debug_snapshot};
use platform::{
    KeychainCertificate, KeychainTrustResult, LocalCaMetadata, ResolverConfig, TrustDomainState,
    generate_local_ca, inspect_local_ca_files, inspect_system_ca_trust,
    installed_pv_ca_fingerprints,
};
use rcgen::{CertificateParams, Issuer, KeyPair};
use rustls::RootCertStore;
use rustls::client::{WebPkiServerVerifier, danger::ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use state::{PvPaths, fs};
use time::{Duration, OffsetDateTime};

use crate::file_state;

#[test]
fn resolver_config_renders_pv_owned_test_resolver_file() {
    let config = ResolverConfig::new(35353);
    let rendered = config.render();
    let duplicate_port = format!("{rendered}port 35353\n");
    let duplicate_nameserver =
        rendered.replacen("port 35353\n", "nameserver 127.0.0.1\nport 35353\n", 1);
    let unexpected_active_line = format!("{rendered}search test\n");

    assert_debug_snapshot!(&rendered);
    assert_eq!(ResolverConfig::parse(&rendered), Some(config));
    assert_eq!(ResolverConfig::parse(&duplicate_port), None);
    assert_eq!(ResolverConfig::parse(&duplicate_nameserver), None);
    assert_eq!(ResolverConfig::parse(&unexpected_active_line), None);
}

#[test]
fn local_ca_generation_persists_only_the_constrained_intermediate_key() -> Result<()> {
    let directory = tempdir()?;
    let paths = PvPaths::for_home(directory.path());
    let generated = generate_local_ca()?;
    generated.write(&paths)?;
    let metadata = LocalCaMetadata::from_certificate_pem(&generated.certificate_pem)?;
    assert_eq!(metadata, generated.metadata);
    assert!(!fs::path_entry_exists(
        &paths.certificates().join("ca-key.pem")
    )?);
    assert!(
        generated
            .generate_project_certificate("example.com")
            .is_err()
    );
    assert!(generated.generate_project_certificate("127.0.0.1").is_err());
    assert_eq!(metadata.common_name, "PV Local Development CA");
    assert_eq!(metadata.organization, Some("PV".to_string()));
    assert!(metadata.is_ca);
    assert!(metadata.can_sign_certificates);
    assert!(!metadata.fingerprint.is_empty());

    Ok(())
}

#[test]
fn tls_clients_enforce_the_persisted_signers_test_boundary() -> Result<()> {
    let ca = generate_local_ca()?;
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(
        ca.certificate_pem.as_bytes(),
    )?)?;
    let verifier =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::new(default_provider()))
            .build()?;
    let chain = [CertificateDer::from_pem_slice(
        ca.intermediate_pem.as_bytes(),
    )?];
    // Sign fixtures directly with the persisted key. This tests the client's
    // certificate path validation independently of PV's hostname checks.
    let issuer = Issuer::from_ca_cert_pem(
        &ca.intermediate_pem,
        KeyPair::from_pem(&ca.intermediate_key_pem)?,
    )?;
    let key = KeyPair::generate()?;
    for (names, host, allowed) in [
        ("app.test", "app.test", true),
        ("*.app.test", "tenant.app.test", true),
        ("api.shop.test", "api.shop.test", true),
        ("test", "test", false),
        ("notatest", "notatest", false),
        ("app.test.example", "app.test.example", false),
        ("app.localhost", "app.localhost", false),
        ("example.com", "example.com", false),
        ("127.0.0.1", "127.0.0.1", false),
        ("::1", "::1", false),
        ("app.test,example.com", "app.test", false),
        ("app.test,192.0.2.1", "app.test", false),
    ] {
        let params =
            CertificateParams::new(names.split(',').map(str::to_owned).collect::<Vec<_>>())?;
        let leaf = params.signed_by(&key, &issuer)?;
        let verified = verifier.verify_server_cert(
            leaf.der(),
            &chain,
            &ServerName::try_from(host)?,
            &[],
            UnixTime::now(),
        );
        assert_eq!(
            verified.is_ok(),
            allowed,
            "{names} for {host}: {verified:?}"
        );
    }
    Ok(())
}

#[test]
fn project_certificate_matches_the_hostname_and_local_ca_and_is_valid_for_366_days() -> Result<()> {
    let local = generate_local_ca()?;
    let stale = generate_local_ca()?;
    let before_generation = OffsetDateTime::now_utc();
    let mut generated = local.generate_project_certificate("acme.test")?;
    let after_generation = OffsetDateTime::now_utc();
    assert!(generated.matches("acme.test", &local));
    assert!(!generated.matches("api.acme.test", &local));
    assert!(!generated.matches("acme.test", &stale));
    generated.certificate_pem = generated
        .certificate_pem
        .replace(&local.intermediate_pem, &stale.intermediate_pem);
    assert!(!generated.matches("acme.test", &local));

    let mut pem = generated.certificate_pem.as_bytes();
    let certificate_der = rustls_pemfile::certs(&mut pem)
        .next()
        .context("missing certificate")??;
    let (_remaining, certificate) = x509_parser::parse_x509_certificate(&certificate_der)?;
    let validity = certificate.validity();

    assert_time_is_near(
        validity.not_before.to_datetime(),
        before_generation - Duration::days(1),
    );
    assert_time_is_near(
        validity.not_after.to_datetime(),
        after_generation + Duration::days(365),
    );

    Ok(())
}

#[test]
fn project_certificate_match_requires_current_validity_renewal_margin_and_maximum_span()
-> Result<()> {
    let local = generate_local_ca()?;
    let now = OffsetDateTime::now_utc();
    let yesterday = -Duration::days(1);
    for (start, end, expected) in [
        (Duration::hours(1), Duration::days(365), false),
        (-Duration::days(365), -Duration::seconds(1), false),
        (yesterday, Duration::days(30), false),
        (yesterday, Duration::days(31), true),
        (yesterday, Duration::days(365), true),
        (yesterday, Duration::days(366), false),
    ] {
        let certificate = local.sign_project_certificate("acme.test", now + start, now + end)?;
        assert_eq!(
            certificate.matches("acme.test", &local),
            expected,
            "validity offsets {start} to {end}",
        );
    }

    Ok(())
}

fn assert_time_is_near(actual: OffsetDateTime, expected: OffsetDateTime) {
    assert!((actual - expected).abs() <= Duration::seconds(2));
}

#[test]
fn local_ca_file_inspection_reports_missing_current_repair_required_and_unreadable() -> Result<()> {
    let tempdir = tempdir()?;
    let first = generate_local_ca()?;
    let second = generate_local_ca()?;

    let paths = PvPaths::for_home(tempdir.path());
    let inspect = || file_state(tempdir.path(), inspect_local_ca_files(&paths));
    let mut normalized_states = vec![inspect()];
    first.write(&paths)?;
    normalized_states.push(inspect());
    let root = paths.ca_certificate();
    let intermediate = paths.ca_intermediate_certificate();
    let key = paths.ca_intermediate_key();
    for path in [&root, &intermediate, &key] {
        fs::remove_file(path)?;
        normalized_states.push(inspect());
        fs::write_sensitive_file(path, "not PEM")?;
        normalized_states.push(inspect());
        fs::remove_file(path)?;
        fs::write_sensitive_file(&path.join("child"), "child")?;
        normalized_states.push(inspect());
        fs::delete_dir_all(path)?;
        first.write(&paths)?;
    }
    fs::write_sensitive_file(
        &intermediate,
        &format!("{}{}", first.intermediate_pem, first.intermediate_key_pem),
    )?;
    normalized_states.push(inspect());
    first.write(&paths)?;
    fs::write_sensitive_file(&key, &second.intermediate_key_pem)?;
    normalized_states.push(inspect());
    fs::write_sensitive_file(&intermediate, &second.intermediate_pem)?;
    normalized_states.push(inspect());
    fs::write_sensitive_file(&intermediate, &first.certificate_pem)?;
    normalized_states.push(inspect());
    with_normalized_fingerprint_snapshots(|| assert_debug_snapshot!(normalized_states));

    Ok(())
}

#[test]
fn system_ca_trust_classification_reports_current_missing_stale_denied_unspecified_and_unknown()
-> Result<()> {
    let local = generate_local_ca()?.metadata;
    let inspect = |metadata: &LocalCaMetadata, trust| {
        inspect_system_ca_trust(Some(&local), || Ok(vec![certificate(metadata, trust)]))
    };
    let other = generate_local_ca()?.metadata;
    let fingerprint = local.fingerprint.clone();
    let not_trusted = TrustDomainState::NotTrusted {
        fingerprint: fingerprint.clone(),
    };
    let stale = TrustDomainState::Stale {
        expected_fingerprint: fingerprint.clone(),
        actual_fingerprint: other.fingerprint.clone(),
    };
    assert_eq!(
        inspect(&local, KeychainTrustResult::TrustRoot),
        TrustDomainState::Current {
            fingerprint: fingerprint.clone()
        }
    );
    assert_eq!(
        inspect_system_ca_trust(Some(&local), || Ok(Vec::new())),
        not_trusted
    );
    assert_eq!(inspect(&other, KeychainTrustResult::TrustRoot), stale);
    assert_eq!(
        inspect(&local, KeychainTrustResult::Deny),
        TrustDomainState::Denied { fingerprint }
    );
    assert_eq!(
        inspect(&local, KeychainTrustResult::Unspecified),
        not_trusted
    );
    assert_eq!(
        inspect_system_ca_trust(None, || panic!("no local CA to look up")),
        TrustDomainState::Unknown {
            reason: "local CA is unavailable".to_string()
        }
    );

    // An exact but unspecified certificate does not end the search.
    let state = inspect_system_ca_trust(Some(&local), || {
        Ok(vec![
            certificate(&local, KeychainTrustResult::Unspecified),
            certificate(&other, KeychainTrustResult::TrustRoot),
        ])
    });
    assert_eq!(state, stale);

    for is_ca in [false, true] {
        let mut metadata = other.clone();
        metadata.is_ca = is_ca;
        metadata.can_sign_certificates = false;
        assert!(matches!(
            inspect(&metadata, KeychainTrustResult::TrustRoot),
            TrustDomainState::NotTrusted { .. }
        ));
    }
    Ok(())
}

fn certificate(metadata: &LocalCaMetadata, trust: KeychainTrustResult) -> KeychainCertificate {
    KeychainCertificate {
        metadata: metadata.clone(),
        trust,
    }
}

#[test]
fn installed_pv_ca_fingerprints_reports_only_pv_owned_trust_entries() -> Result<()> {
    let trusted = generate_local_ca()?.metadata;
    let denied = generate_local_ca()?.metadata;
    let unspecified = generate_local_ca()?.metadata;
    let mut unrelated = generate_local_ca()?.metadata;
    unrelated.common_name = "Unrelated Root".to_string();

    let fingerprints = installed_pv_ca_fingerprints(vec![
        certificate(&trusted, KeychainTrustResult::TrustRoot),
        certificate(&denied, KeychainTrustResult::Deny),
        certificate(&unspecified, KeychainTrustResult::Unspecified),
        certificate(&unrelated, KeychainTrustResult::TrustRoot),
    ]);

    let mut expected = vec![denied.fingerprint, trusted.fingerprint];
    if cfg!(target_os = "linux") {
        expected.push(unspecified.fingerprint);
    }
    expected.sort();

    assert_eq!(fingerprints, expected);

    Ok(())
}

#[test]
fn system_ca_trust_classification_reports_unreadable_inspector_errors() -> Result<()> {
    let local_metadata = generate_local_ca()?.metadata;
    let state = inspect_system_ca_trust(Some(&local_metadata), || {
        Err(platform::PlatformError::Keychain(
            "fixture failure".to_string(),
        ))
    });

    assert_eq!(
        state,
        TrustDomainState::Unreadable {
            message: "macOS keychain inspection failed: fixture failure".to_string()
        }
    );

    Ok(())
}

fn with_normalized_fingerprint_snapshots(assertion: impl FnOnce()) {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"[a-f0-9]{64}", "<fingerprint>");
    settings.bind(assertion);
}
