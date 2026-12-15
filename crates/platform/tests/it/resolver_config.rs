use anyhow::{Context, Result};
use camino_tempfile::tempdir;
use insta::{Settings, assert_debug_snapshot};
use platform::{
    GeneratedLocalCa, KeychainCertificate, KeychainTrustResult, LocalCaMetadata, ResolverConfig,
    TrustDomainState, generate_local_ca, generate_project_certificate, inspect_local_ca_files,
    inspect_system_ca_trust, sign_project_certificate, trusted_pv_ca_fingerprints,
};
use state::fs;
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
fn local_ca_generation_produces_matching_pv_root_certificate_and_key() -> Result<()> {
    let generated: GeneratedLocalCa = generate_local_ca()?;
    let metadata =
        LocalCaMetadata::from_pem_pair(&generated.certificate_pem, &generated.private_key_pem)?;

    assert_eq!(metadata.common_name, "PV Local Development CA");
    assert_eq!(metadata.organization, Some("PV".to_string()));
    assert!(metadata.is_ca);
    assert!(metadata.can_sign_certificates);
    assert!(!metadata.fingerprint.is_empty());

    Ok(())
}

#[test]
fn project_certificate_matches_the_hostname_and_local_ca_and_is_valid_for_366_days() -> Result<()> {
    let local = generate_local_ca()?;
    let stale = generate_local_ca()?;
    let before_generation = OffsetDateTime::now_utc();
    let mut generated =
        generate_project_certificate("acme.test", &local.certificate_pem, &local.private_key_pem)?;
    let after_generation = OffsetDateTime::now_utc();
    generated.certificate_pem.push_str(&local.certificate_pem);
    assert!(generated.matches("acme.test", &local.certificate_pem));
    assert!(!generated.matches("api.acme.test", &local.certificate_pem));
    assert!(!generated.matches("acme.test", &stale.certificate_pem));
    assert!(!generated.matches("acme.test", &local.certificate_pem.repeat(2)));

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
        let mut certificate = sign_project_certificate(
            "acme.test",
            &local.certificate_pem,
            &local.private_key_pem,
            now + start,
            now + end,
        )?;
        certificate.certificate_pem.push_str(&local.certificate_pem);
        assert_eq!(
            certificate.matches("acme.test", &local.certificate_pem),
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

    let root = tempdir.path();
    for (name, content) in [
        ("current-ca.pem", first.certificate_pem.as_str()),
        ("current-ca-key.pem", &first.private_key_pem),
        ("mismatched-ca.pem", &first.certificate_pem),
        ("mismatched-ca-key.pem", &second.private_key_pem),
        ("malformed-ca.pem", "not a certificate\n"),
        ("malformed-ca-key.pem", &first.private_key_pem),
        ("unreadable-ca.pem/child", "child\n"),
        ("unreadable-key.pem/child", "child\n"),
        ("unreadable-ca-key.pem", &first.private_key_pem),
        ("malformed-private-key.pem", "not a private key\n"),
    ] {
        fs::write_sensitive_file(&root.join(name), content)?;
    }

    let inspect = |certificate: &str, key: &str| {
        let state = inspect_local_ca_files(&root.join(certificate), &root.join(key));
        file_state(root, state)
    };
    let normalized_states = [
        inspect("missing-ca.pem", "missing-ca-key.pem"),
        inspect("current-ca.pem", "current-ca-key.pem"),
        inspect("mismatched-ca.pem", "mismatched-ca-key.pem"),
        inspect("malformed-ca.pem", "malformed-ca-key.pem"),
        inspect("unreadable-ca.pem", "unreadable-ca-key.pem"),
        inspect("current-ca.pem", "unreadable-key.pem"),
        inspect("unreadable-ca.pem", "unreadable-key.pem"),
        inspect("current-ca.pem", "missing-ca-key.pem"),
        inspect("current-ca.pem", "malformed-private-key.pem"),
    ];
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
    let current = inspect(&local, KeychainTrustResult::TrustRoot);
    let missing = inspect_system_ca_trust(Some(&local), || Ok(Vec::new()));
    let other = generate_local_ca()?.metadata;
    let stale = inspect(&other, KeychainTrustResult::TrustRoot);
    let denied = inspect(&local, KeychainTrustResult::Deny);
    let unspecified = inspect(&local, KeychainTrustResult::Unspecified);
    let unknown = inspect_system_ca_trust(None, || panic!("no local CA to look up"));

    with_normalized_fingerprint_snapshots(|| {
        assert_debug_snapshot!((current, missing, stale, denied, unspecified, unknown));
    });

    // An exact but unspecified certificate does not end the search.
    let state = inspect_system_ca_trust(Some(&local), || {
        Ok(vec![
            certificate(&local, KeychainTrustResult::Unspecified),
            certificate(&other, KeychainTrustResult::TrustRoot),
        ])
    });
    assert!(matches!(state, TrustDomainState::Stale { .. }));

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
fn trusted_pv_ca_fingerprints_reports_only_pv_owned_trust_entries() -> Result<()> {
    let trusted = generate_local_ca()?.metadata;
    let denied = generate_local_ca()?.metadata;
    let mut unrelated = generate_local_ca()?.metadata;
    unrelated.common_name = "Unrelated Root".to_string();

    let fingerprints = trusted_pv_ca_fingerprints(vec![
        certificate(&trusted, KeychainTrustResult::TrustRoot),
        certificate(&denied, KeychainTrustResult::Deny),
        certificate(
            &generate_local_ca()?.metadata,
            KeychainTrustResult::Unspecified,
        ),
        certificate(&unrelated, KeychainTrustResult::TrustRoot),
    ]);

    let mut expected = vec![denied.fingerprint, trusted.fingerprint];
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

    with_normalized_fingerprint_snapshots(|| {
        assert_debug_snapshot!(state);
    });

    Ok(())
}

fn with_normalized_fingerprint_snapshots(assertion: impl FnOnce()) {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"[a-f0-9]{64}", "<fingerprint>");
    settings.bind(assertion);
}
