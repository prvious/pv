use std::process::ExitCode;

use crate::support::diagnostics::diagnostic_home;
#[cfg(target_os = "macos")]
use crate::support::{check_rotated_ca_cleanup, seed_openssl_ca};
use crate::support::{daemon_fixture, run_pv, tempdir_settings};
use camino::Utf8Path;
use insta::assert_debug_snapshot;
use platform::{CaFileState, KeychainCertificate, KeychainTrustResult};
#[cfg(target_os = "macos")]
use platform::{HELPER_PROTOCOL_VERSION, PlatformError};
use protocol::{DaemonEvent, DaemonResponse};
use pv_fake::{seed_local_ca, write_fixture};
use state::{JobsLock, fs};

#[test]
fn ca_trust_generates_a_valid_chain_for_missing_or_malformed_files() -> anyhow::Result<()> {
    for malformed in [false, true] {
        let (tempdir, paths, environment) = diagnostic_home()?;
        let certificate = paths.ca_certificate();
        let key = paths.ca_intermediate_key();
        if malformed {
            write_fixture(&certificate, "not a certificate\n")?;
            write_fixture(&key, "not a private key\n")?;
        }
        let output = run_pv(&["ca:trust"], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(output.stderr.is_empty());
        assert_no_privileged_guidance(&output.stdout);
        let CaFileState::Current(metadata) = platform::inspect_local_ca_files(&paths) else {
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

#[test]
fn rotation_replaces_trust_and_reconciles_after_releasing_the_jobs_lock() -> anyhow::Result<()> {
    let (_tempdir, paths, mut environment) = diagnostic_home()?;
    let old = environment.seed_trusted_ca(&paths)?;
    let database = paths.home().join(".pki/nssdb");
    environment.browser_databases = vec![database.clone()];
    let job_id = "rotate";
    let mut competing_lock = None;
    let summary = "Project env reconciled for 1 of 2 Projects; failures: app.test TLS write failed";
    let output = daemon_fixture::serve(
        &paths,
        2,
        || run_pv(&["ca:trust", "--rotate"], &environment),
        |number| {
            if number == 1 {
                competing_lock = Some(JobsLock::acquire(&paths)?);
                let error = JobsLock::acquire(&paths).unwrap_err();
                return Ok(daemon_fixture::reconcile(serde_json::to_string(
                    &DaemonResponse::error(error.to_string()),
                )?));
            }
            drop(competing_lock.take());
            let _lock = JobsLock::acquire(&paths)?;
            let accepted =
                serde_json::to_string(&DaemonResponse::accepted("job accepted", job_id))?;
            let completed = serde_json::to_string(&DaemonEvent::JobCompleted { job_id, summary })?;
            Ok(daemon_fixture::reconcile(format!(
                "{accepted}\n{completed}"
            )))
        },
    )?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    assert!(output.stdout.contains(summary), "{output:?}");
    let ca = platform::LocalCa::read(&paths)?;
    assert_ne!(ca.metadata.fingerprint, old);
    assert_eq!(
        environment.operations.take(),
        [
            format!("untrust {old}"),
            format!("trust {}", ca.metadata.fingerprint),
            format!("browser-trust {database}"),
        ]
    );
    assert_eq!(environment.trusted_certificates.borrow().len(), 1);
    assert_eq!(
        environment.trusted_certificates.borrow()[0].metadata,
        ca.metadata
    );
    Ok(())
}

#[test]
fn ca_trust_recovers_from_partial_publication_and_removes_legacy_keys() -> anyhow::Result<()> {
    for published in 0..=3 {
        let (_tempdir, paths, environment) = diagnostic_home()?;
        let old = environment.seed_trusted_ca(&paths)?;
        let replacement = platform::generate_local_ca()?;
        let legacy_key = paths.certificates().join("ca-key.pem");
        write_fixture(&legacy_key, "obsolete root key")?;
        fs::remove_file(&paths.ca_intermediate_certificate())?;
        fs::remove_file(&paths.ca_intermediate_key())?;
        for (path, pem) in [
            (
                paths.ca_intermediate_key(),
                &replacement.intermediate_key_pem,
            ),
            (
                paths.ca_intermediate_certificate(),
                &replacement.intermediate_pem,
            ),
            (paths.ca_certificate(), &replacement.certificate_pem),
        ]
        .into_iter()
        .take(published)
        {
            write_fixture(&path, pem)?;
        }
        let output = run_pv(&["ca:trust"], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
        let ca = platform::LocalCa::read(&paths)?;
        assert_ne!(ca.metadata.fingerprint, old);
        if published == 3 {
            assert_eq!(ca.metadata, replacement.metadata);
        }
        assert!(!fs::path_entry_exists(&legacy_key)?);
        assert_eq!(
            environment.operations.take(),
            [
                format!("untrust {old}"),
                format!("trust {}", ca.metadata.fingerprint)
            ]
        );
        let again = run_pv(&["ca:trust"], &environment)?;
        assert_eq!(again.exit_code, ExitCode::SUCCESS, "{again:?}");
        assert!(environment.operations.borrow().is_empty());
        assert_eq!(platform::LocalCa::read(&paths)?.metadata, ca.metadata);
    }
    Ok(())
}

#[test]
fn trust_repairs_and_removal_clear_extra_pv_roots_without_touching_other_authorities()
-> anyhow::Result<()> {
    for command in ["ca:trust", "ca:untrust"] {
        let (_tempdir, paths, environment) = diagnostic_home()?;
        environment.seed_trusted_ca(&paths)?;
        let current = environment.seed_trusted_ca(&paths)?;
        let mut other = platform::generate_local_ca()?.metadata;
        other.common_name = "Other CA".to_owned();
        environment
            .trusted_certificates
            .borrow_mut()
            .push(KeychainCertificate {
                metadata: other.clone(),
                trust: KeychainTrustResult::TrustRoot,
            });
        let output = run_pv(&[command], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
        let remaining = environment
            .trusted_certificates
            .take()
            .into_iter()
            .map(|certificate| certificate.metadata.fingerprint)
            .collect::<Vec<_>>();
        let mut expected = Vec::new();
        if command == "ca:trust" {
            expected.push(current);
        }
        expected.push(other.fingerprint);
        assert_eq!(remaining, expected);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn retry_after_helper_failure_finishes_rotation_with_the_same_root() -> anyhow::Result<()> {
    let (_tempdir, paths, mut environment) = diagnostic_home()?;
    let previous = environment.seed_trusted_ca(&paths)?;
    environment.helper_protocol_version = HELPER_PROTOCOL_VERSION - 1;
    let failed = run_pv(&["ca:trust", "--rotate"], &environment)?;
    assert_eq!(failed.exit_code, ExitCode::FAILURE);
    let replacement = platform::LocalCa::read(&paths)?.metadata;
    assert_ne!(replacement.fingerprint, previous);
    environment.helper_protocol_version = HELPER_PROTOCOL_VERSION;
    let retry = run_pv(&["ca:trust"], &environment)?;
    assert_eq!(retry.exit_code, ExitCode::SUCCESS, "{retry:?}");
    assert_eq!(platform::LocalCa::read(&paths)?.metadata, replacement);
    let trusted = environment.trusted_certificates.take();
    assert_eq!(trusted.len(), 1);
    assert_eq!(trusted[0].metadata, replacement);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_rotation_preserves_custom_and_denied_trust() -> anyhow::Result<()> {
    for denied in [false, true] {
        let (_tempdir, paths, environment) = diagnostic_home()?;
        let old = environment.seed_trusted_ca(&paths)?;
        if denied {
            environment.trusted_certificates.borrow_mut()[0].trust = KeychainTrustResult::Deny;
        } else {
            environment.custom_macos_ca_trust.set(true);
        }
        let output = run_pv(&["ca:trust", "--rotate"], &environment)?;
        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(environment.operations.borrow().is_empty());
        assert_eq!(platform::LocalCa::read(&paths)?.metadata.fingerprint, old);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_trust_preserves_custom_keychain_settings_after_local_files_are_lost() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = diagnostic_home()?;
    let previous = environment.seed_trusted_ca(&paths)?;
    environment.custom_macos_ca_trust.set(true);
    fs::remove_dir_all_if_exists(paths.certificates())?;

    let output = run_pv(&["ca:trust"], &environment)?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    let replacement = platform::LocalCa::read(&paths)?.metadata;
    assert_eq!(
        environment.operations.take(),
        [format!("trust {}", replacement.fingerprint)]
    );
    assert_eq!(
        environment.trusted_certificates.borrow()[0]
            .metadata
            .fingerprint,
        previous
    );

    let output = run_pv(&["ca:untrust"], &environment)?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    assert!(environment.trusted_certificates.borrow().is_empty());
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
    assert!(!state::fs::path_entry_exists(&paths.ca_intermediate_key())?);
    assert!(!state::fs::path_entry_exists(
        &paths.ca_intermediate_certificate()
    )?);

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
            state::fs::read_to_string(&paths.ca_intermediate_key())?,
            generated.intermediate_key_pem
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
    check_rotated_ca_cleanup(&environment.openssl_ca_directory, &paths, || {
        run_pv(&["ca:untrust"], &environment)
    })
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
