use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::support::{run_pv, tempdir_settings, trust_certificate};
#[cfg(target_os = "macos")]
use crate::support::{seed_openssl_ca, seed_rotated_openssl_ca};
use camino::{Utf8Path, Utf8PathBuf};
use cli::Environment;
use insta::assert_debug_snapshot;
#[cfg(target_os = "macos")]
use platform::HELPER_PROTOCOL_VERSION;
use platform::{
    CaFileState, KeychainCertificate, KeychainTrustResult, LocalCaMetadata, PlatformError,
    TrustDomainState,
};
use pv_fake::{seed_local_ca, write_fixture};
use state::testing::test_home;

#[derive(Debug, Default)]
struct TestEnvironment {
    home: PathBuf,
    browser_databases: Vec<Utf8PathBuf>,
    trusted_browsers: RefCell<BTreeSet<Utf8PathBuf>>,
    certificates: RefCell<Vec<KeychainCertificate>>,
    keychain_error: Option<String>,
    operations: RefCell<Vec<String>>,
    terminal_width: Option<usize>,
    #[cfg(target_os = "macos")]
    openssl_ca_directory: Option<Utf8PathBuf>,
    #[cfg(target_os = "macos")]
    helper_protocol_version: u32,
}

impl TestEnvironment {
    fn new(home: &Utf8Path) -> Self {
        Self {
            home: home.as_std_path().to_path_buf(),
            #[cfg(target_os = "macos")]
            helper_protocol_version: HELPER_PROTOCOL_VERSION,
            ..Self::default()
        }
    }

    fn with_certificate(self, metadata: LocalCaMetadata, trust: KeychainTrustResult) -> Self {
        self.certificates
            .borrow_mut()
            .push(KeychainCertificate { metadata, trust });
        self
    }

    #[cfg(target_os = "macos")]
    fn with_keychain_error(mut self, message: &str) -> Self {
        self.keychain_error = Some(message.to_string());
        self
    }

    /// Stdout is a terminal of `width` columns, so rows render decorated.
    fn on_terminal(mut self, width: usize) -> Self {
        self.terminal_width = Some(width);
        self
    }
}

impl Environment for TestEnvironment {
    fn browser_ca_databases(&self, _home: &Utf8Path) -> Result<Vec<Utf8PathBuf>, PlatformError> {
        Ok(self.browser_databases.clone())
    }

    fn inspect_browser_ca_trust(
        &self,
        database: &Utf8Path,
        metadata: Option<&LocalCaMetadata>,
    ) -> TrustDomainState {
        let Some(metadata) = metadata else {
            return TrustDomainState::Unknown {
                reason: "local CA is unavailable".to_owned(),
            };
        };
        if self.trusted_browsers.borrow().contains(database) {
            TrustDomainState::Current {
                fingerprint: metadata.fingerprint.clone(),
            }
        } else {
            TrustDomainState::NotTrusted {
                fingerprint: metadata.fingerprint.clone(),
            }
        }
    }

    fn trust_browser_ca(
        &self,
        database: &Utf8Path,
        _certificate: &Utf8Path,
    ) -> Result<(), PlatformError> {
        self.operations
            .borrow_mut()
            .push(format!("browser-trust {database}"));
        self.trusted_browsers
            .borrow_mut()
            .insert(database.to_owned());
        Ok(())
    }

    fn untrust_browser_ca(&self, database: &Utf8Path) -> Result<(), PlatformError> {
        self.operations
            .borrow_mut()
            .push(format!("browser-untrust {database}"));
        self.trusted_browsers.borrow_mut().remove(database);
        Ok(())
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.home.clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from("/bin/pv"))
    }

    fn stdout_is_terminal(&self) -> bool {
        self.terminal_width.is_some()
    }

    fn terminal_width(&self) -> Option<usize> {
        self.terminal_width
    }

    #[cfg(target_os = "macos")]
    fn openssl_ca_directory(&self) -> Option<&Utf8Path> {
        self.openssl_ca_directory.as_deref()
    }

    fn trusted_ca_certificates(&self) -> Result<Vec<KeychainCertificate>, PlatformError> {
        if let Some(message) = &self.keychain_error {
            return Err(PlatformError::Keychain(message.clone()));
        }

        Ok(self.certificates.borrow().clone())
    }

    fn trust_system_ca(&self, certificate_path: &Utf8Path) -> Result<(), PlatformError> {
        let operation = trust_certificate(&mut self.certificates.borrow_mut(), certificate_path)?;
        self.operations.borrow_mut().push(operation);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn repair_openssl_ca(&self, fingerprint: &str) -> Result<(), PlatformError> {
        self.operations
            .borrow_mut()
            .push(format!("repair {fingerprint}"));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn remove_openssl_ca(&self) -> Result<(), PlatformError> {
        if self.helper_protocol_version != HELPER_PROTOCOL_VERSION {
            return Err(PlatformError::PrivilegedHelperProtocolMismatch {
                expected: HELPER_PROTOCOL_VERSION,
                actual: self.helper_protocol_version,
            });
        }
        if let Some(directory) = self.openssl_ca_directory() {
            platform::remove_openssl_ca_files(directory)?;
        }
        Ok(())
    }

    fn untrust_system_ca(&self, fingerprint: &str) -> Result<(), PlatformError> {
        #[cfg(target_os = "macos")]
        self.remove_openssl_ca()?;
        self.certificates
            .borrow_mut()
            .retain(|certificate| certificate.metadata.fingerprint != fingerprint);
        self.operations
            .borrow_mut()
            .push(format!("untrust {fingerprint}"));

        Ok(())
    }
}

#[test]
fn ca_trust_generates_a_valid_pair_for_missing_or_malformed_files() -> anyhow::Result<()> {
    for malformed in [false, true] {
        let (tempdir, paths) = test_home()?;
        let environment = TestEnvironment::new(paths.home());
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
        let CaFileState::Current { metadata, .. } =
            platform::inspect_local_ca_files(&certificate, &key)
        else {
            panic!("expected a valid certificate and matching key");
        };
        assert_eq!(
            environment.certificates.borrow().as_slice(),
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
    let (_tempdir, paths) = test_home()?;
    let ca = seed_local_ca(&paths)?;
    let fingerprint = ca.metadata.fingerprint.clone();
    let mut environment = TestEnvironment::new(paths.home())
        .with_certificate(ca.metadata, KeychainTrustResult::TrustRoot);
    environment.openssl_ca_directory = Some(paths.home().join("etc/ssl/certs"));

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
    let (tempdir, paths) = test_home()?;
    let generated = seed_local_ca(&paths)?;
    let current_environment = TestEnvironment::new(paths.home())
        .with_certificate(generated.metadata.clone(), KeychainTrustResult::TrustRoot)
        .on_terminal(120);
    let untrusted_environment = TestEnvironment::new(paths.home()).on_terminal(120);

    let current = run_pv(&["ca:trust", "--no-color"], &current_environment)?;
    let untrusted = run_pv(&["ca:trust", "--no-color"], &untrusted_environment)?;
    let untrust = run_pv(&["ca:untrust", "--no-color"], &current_environment)?;

    assert_eq!(current.exit_code, ExitCode::SUCCESS);
    assert_eq!(untrusted.exit_code, ExitCode::SUCCESS);
    assert_eq!(untrust.exit_code, ExitCode::SUCCESS);
    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((current, untrusted, untrust));
    });

    Ok(())
}

#[test]
fn ca_trust_handles_denied_system_ca() -> anyhow::Result<()> {
    let (_tempdir, paths) = test_home()?;
    let generated = seed_local_ca(&paths)?;
    let environment = TestEnvironment::new(paths.home())
        .with_certificate(generated.metadata.clone(), KeychainTrustResult::Deny);

    let output = run_pv(&["ca:trust"], &environment)?;

    #[cfg(target_os = "macos")]
    {
        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(environment.operations.borrow().is_empty());
        assert_eq!(
            environment.certificates.borrow()[0].trust,
            KeychainTrustResult::Deny
        );
    }

    #[cfg(target_os = "linux")]
    {
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_no_privileged_guidance(&output.stdout);
        assert_eq!(
            environment.operations.borrow().as_slice(),
            [
                format!("untrust {}", generated.metadata.fingerprint),
                format!("trust {}", generated.metadata.fingerprint)
            ]
        );
    }

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_status_reports_local_and_system_trust_without_creating_files() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let missing_environment = TestEnvironment::new(paths.home());

    let missing = run_pv(&["ca:status"], &missing_environment)?;
    let certificate_after_missing = state::fs::read_optional_to_string(&paths.ca_certificate())?;
    let key_after_missing = state::fs::read_optional_to_string(&paths.ca_private_key())?;

    let generated = seed_local_ca(&paths)?;
    let environment = TestEnvironment::new(paths.home())
        .with_certificate(generated.metadata, KeychainTrustResult::TrustRoot);
    let current = run_pv(&["ca:status"], &environment)?;
    // Forty columns hold every label but never a temporary path.
    let current_on_terminal = run_pv(&["ca:status", "--no-color"], &environment.on_terminal(40))?;

    let unreadable_environment =
        TestEnvironment::new(paths.home()).with_keychain_error("fixture keychain failure");
    let unreadable = run_pv(&["ca:status"], &unreadable_environment)?;

    assert_eq!(missing.exit_code, ExitCode::SUCCESS);
    assert_eq!(current.exit_code, ExitCode::SUCCESS);
    assert_eq!(unreadable.exit_code, ExitCode::SUCCESS);
    assert!(certificate_after_missing.is_none());
    assert!(key_after_missing.is_none());

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((missing, current, current_on_terminal, unreadable));
    });

    Ok(())
}

#[test]
fn trust_and_untrust_preserve_existing_local_ca_files() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let generated = seed_local_ca(&paths)?;
    let environment = TestEnvironment::new(paths.home());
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
    assert!(environment.certificates.borrow().is_empty());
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
    let (_tempdir, paths) = test_home()?;
    let mut environment = TestEnvironment::new(paths.home());
    let directory = paths.home().join("etc/ssl/certs");
    let [current, stale, foreign, symlink] = seed_rotated_openssl_ca(&directory, &paths)?;
    let foreign_pem = state::fs::read_to_string(&foreign)?;
    environment.openssl_ca_directory = Some(directory);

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
    let (_tempdir, paths) = test_home()?;
    let mut environment = TestEnvironment::new(paths.home());
    let directory = paths.home().join("etc/ssl/certs");
    environment.openssl_ca_directory = Some(directory.clone());
    environment.helper_protocol_version = HELPER_PROTOCOL_VERSION - 1;
    let generated = seed_local_ca(&paths)?;

    let entry = seed_openssl_ca(&directory, &paths.ca_certificate())?;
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
    let (directory, paths) = test_home()?;
    let mut environment = TestEnvironment::new(paths.home());
    environment.browser_databases = vec![
        paths.home().join(".pki/nssdb"),
        paths.home().join(".mozilla/firefox/default"),
    ];

    let before_setup = run_pv(&["ca:status"], &environment)?;
    let trusted = run_pv(&["ca:trust"], &environment)?;
    environment.trusted_browsers.borrow_mut().clear();
    let browsers_missing = run_pv(&["ca:status"], &environment)?;
    let repaired = run_pv(&["ca:trust"], &environment)?;
    let removed = run_pv(&["ca:untrust"], &environment)?;

    assert!(environment.trusted_browsers.borrow().is_empty());
    assert!(environment.certificates.borrow().is_empty());
    with_normalized_tempdir(directory.path(), || {
        assert_debug_snapshot!((
            before_setup,
            trusted,
            browsers_missing,
            repaired,
            removed,
            environment.operations.borrow().clone(),
        ));
    });
    Ok(())
}
