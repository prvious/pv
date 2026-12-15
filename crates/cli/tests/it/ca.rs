use std::process::ExitCode;

use crate::support::diagnostics::diagnostic_home;
use crate::support::{run_pv, tempdir_settings};
#[cfg(target_os = "macos")]
use crate::support::{seed_openssl_ca, seed_rotated_openssl_ca};
use camino::Utf8Path;
use insta::assert_debug_snapshot;
use platform::{CaFileState, KeychainCertificate, KeychainTrustResult};
#[cfg(target_os = "macos")]
use platform::{HELPER_PROTOCOL_VERSION, PlatformError};
use pv_fake::{seed_local_ca, write_fixture};

#[test]
fn ca_trust_generates_a_valid_pair_for_missing_or_malformed_files() -> anyhow::Result<()> {
    for malformed in [false, true] {
        let (tempdir, paths, environment) = diagnostic_home()?;
        let certificate = paths.ca_certificate();
        let key = paths.ca_private_key();
        if malformed {
            write_fixture(&certificate, "not a certificate\n")?;
            write_fixture(&key, "not a private key\n")?;
        }
        let output = run_pv(&["ca:trust"], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(output.stderr.is_empty());
        assert_no_privileged_guidance(&output.stdout);
        let CaFileState::Current(metadata) = platform::inspect_local_ca_files(&certificate, &key)
        else {
            panic!("expected a valid certificate and matching key");
        };
        assert_eq!(
            environment.trusted_certificates.borrow().as_slice(),
            [KeychainCertificate {
                metadata,
                trust: KeychainTrustResult::TrustRoot
            }]
        );
        if !malformed {
            with_normalized_tempdir(tempdir.path(), || {
                assert_debug_snapshot!(
                    "ca_trust_generates_local_ca_and_trusts_system_keychain",
                    (output, certificate, key, environment.operations.take())
                );
            });
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_trust_repairs_missing_openssl_ca_by_fingerprint() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = diagnostic_home()?;
    let fingerprint = environment.seed_trusted_ca(&paths)?;
    environment.inspect_openssl_ca.set(true);

    let output = run_pv(&["ca:trust"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        *environment.operations.borrow(),
        [format!("repair {fingerprint}")]
    );
    Ok(())
}

#[test]
fn ca_trust_and_untrust_on_a_terminal_report_trust_state() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;
    let fingerprint = environment.seed_trusted_ca(&paths)?;
    environment.terminal_width.set(Some(120));
    let current = run_pv(&["ca:trust", "--no-color"], &environment)?;
    assert!(environment.operations.borrow().is_empty());
    let untrust = run_pv(&["ca:untrust", "--no-color"], &environment)?;
    let untrusted = run_pv(&["ca:trust", "--no-color"], &environment)?;
    assert_eq!(
        environment.operations.take(),
        [
            format!("untrust {fingerprint}"),
            format!("trust {fingerprint}")
        ]
    );

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((current, untrusted, untrust));
    });

    Ok(())
}

#[test]
fn ca_trust_handles_denied_system_ca() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = diagnostic_home()?;
    let fingerprint = environment.seed_trusted_ca(&paths)?;
    environment.trusted_certificates.borrow_mut()[0].trust = KeychainTrustResult::Deny;

    let output = run_pv(&["ca:trust"], &environment)?;

    #[cfg(target_os = "macos")]
    {
        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(environment.operations.borrow().is_empty());
        let certificates = environment.trusted_certificates.borrow();
        assert_eq!(certificates[0].metadata.fingerprint, fingerprint);
        assert_eq!(certificates[0].trust, KeychainTrustResult::Deny);
    }

    #[cfg(target_os = "linux")]
    {
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_no_privileged_guidance(&output.stdout);
        assert_eq!(
            environment.operations.borrow().as_slice(),
            [
                format!("untrust {fingerprint}"),
                format!("trust {fingerprint}")
            ]
        );
    }

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_status_reports_local_and_system_trust_without_creating_files() -> anyhow::Result<()> {
    let (tempdir, paths, mut environment) = diagnostic_home()?;
    let missing = environment.run_read_only(&["ca:status"])?;
    assert!(!state::fs::path_entry_exists(&paths.ca_certificate())?);
    assert!(!state::fs::path_entry_exists(&paths.ca_private_key())?);

    environment.seed_trusted_ca(&paths)?;
    let current = environment.run_read_only(&["ca:status"])?;
    // Forty columns hold every label but never a temporary path.
    environment.terminal_width.set(Some(40));
    let current_on_terminal = environment.run_read_only(&["ca:status", "--no-color"])?;
    environment.terminal_width.set(None);
    environment.keychain_error = Some("fixture keychain failure".to_owned());
    let unreadable = environment.run_read_only(&["ca:status"])?;

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((missing, current, current_on_terminal, unreadable));
    });

    Ok(())
}

#[test]
fn trust_and_untrust_preserve_existing_local_ca_files() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;
    let generated = seed_local_ca(&paths)?;
    let assert_unchanged = || -> anyhow::Result<()> {
        assert_eq!(
            state::fs::read_to_string(&paths.ca_certificate())?,
            generated.certificate_pem
        );
        assert_eq!(
            state::fs::read_to_string(&paths.ca_private_key())?,
            generated.private_key_pem
        );
        Ok(())
    };
    let trusted = run_pv(&["ca:trust"], &environment)?;
    assert_eq!(trusted.exit_code, ExitCode::SUCCESS);
    assert_unchanged()?;
    assert_eq!(
        environment.operations.take(),
        [format!("trust {}", generated.metadata.fingerprint)]
    );

    let removed = run_pv(&["ca:untrust"], &environment)?;
    let absent = run_pv(&["ca:untrust"], &environment)?;
    for output in [&removed, &absent] {
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_no_privileged_guidance(&output.stdout);
    }
    assert_unchanged()?;
    assert!(environment.trusted_certificates.borrow().is_empty());
    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!(
            "ca_untrust_removes_system_trust_and_keeps_local_ca_files",
            (removed, environment.operations.take(), absent)
        );
    });
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_untrust_removes_rotated_openssl_cas_already_absent_from_keychain() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = diagnostic_home()?;
    environment.inspect_openssl_ca.set(true);
    let [current, stale, foreign, symlink] =
        seed_rotated_openssl_ca(&environment.openssl_ca_directory, &paths)?;
    let foreign_pem = state::fs::read_to_string(&foreign)?;

    let output = run_pv(&["ca:untrust"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!state::fs::path_entry_exists(&current)?);
    assert!(!state::fs::path_entry_exists(&stale)?);
    assert_eq!(state::fs::read_to_string(&foreign)?, foreign_pem);
    assert_eq!(state::fs::read_link(&symlink)?, paths.ca_certificate());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_untrust_skips_old_helper_when_ca_trust_is_absent() -> anyhow::Result<()> {
    let (_tempdir, paths, mut environment) = diagnostic_home()?;
    environment.inspect_openssl_ca.set(true);
    environment.helper_protocol_version = HELPER_PROTOCOL_VERSION - 1;
    let generated = seed_local_ca(&paths)?;

    let entry = seed_openssl_ca(&environment.openssl_ca_directory, &paths.ca_certificate())?;
    let present = run_pv(&["ca:untrust"], &environment)?;
    assert_eq!(present.exit_code, ExitCode::FAILURE);
    let mismatch = PlatformError::PrivilegedHelperProtocolMismatch {
        expected: HELPER_PROTOCOL_VERSION,
        actual: environment.helper_protocol_version,
    };
    assert_eq!(present.stderr.trim(), format!("error: {mismatch}"));
    assert_eq!(
        state::fs::read_to_string(&entry)?,
        generated.certificate_pem
    );

    state::fs::remove_file(&entry)?;
    let absent = run_pv(&["ca:untrust"], &environment)?;
    assert_eq!(absent.exit_code, ExitCode::SUCCESS, "{absent:?}");
    assert!(environment.operations.borrow().is_empty());
    Ok(())
}

fn assert_no_privileged_guidance(output: &str) {
    for pattern in ["sudo", "security ", "security\n", "openssl"] {
        assert!(
            !output.contains(pattern),
            "output contains privileged guidance `{pattern}`: {output}"
        );
    }
}

fn with_normalized_tempdir(tempdir: &Utf8Path, assertion: impl FnOnce()) {
    let mut settings = tempdir_settings(tempdir);
    settings.add_filter(r"[a-f0-9]{64}", "<fingerprint>");
    // Each system names its trust store; the CA flow is the same on both.
    settings.add_filter("System CA", "System keychain");
    settings.bind(assertion);
}

#[test]
fn linux_ca_trust_follows_the_local_ca_into_browser_databases() -> anyhow::Result<()> {
    let (directory, paths, mut environment) = diagnostic_home()?;
    environment.browser_databases = vec![
        paths.home().join(".pki/nssdb"),
        paths.home().join(".mozilla/firefox/default"),
    ];

    let before_setup = environment.run_read_only(&["ca:status"])?;
    let trusted = run_pv(&["ca:trust"], &environment)?;
    environment.trusted_browsers.borrow_mut().clear();
    let browsers_missing = environment.run_read_only(&["ca:status"])?;
    let repaired = run_pv(&["ca:trust"], &environment)?;
    let removed = run_pv(&["ca:untrust"], &environment)?;

    assert!(environment.trusted_browsers.borrow().is_empty());
    assert!(environment.trusted_certificates.borrow().is_empty());
    with_normalized_tempdir(directory.path(), || {
        assert_debug_snapshot!((
            before_setup,
            trusted,
            browsers_missing,
            repaired,
            removed,
            environment.operations.take(),
        ));
    });
    Ok(())
}
