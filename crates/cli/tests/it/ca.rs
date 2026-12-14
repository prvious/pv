use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::support::run_pv;
#[cfg(target_os = "macos")]
use crate::support::{seed_openssl_ca, seed_rotated_openssl_ca};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use cli::Environment;
use insta::assert_debug_snapshot;
#[cfg(target_os = "macos")]
use platform::HELPER_PROTOCOL_VERSION;
use platform::{
    KeychainCertificate, KeychainTrustResult, LocalCaMetadata, PlatformError, PlatformTarget,
    TrustDomainState, generate_local_ca,
};
use state::{PvPaths, StateError};

#[derive(Debug)]
struct TestEnvironment {
    home: PathBuf,
    target: PlatformTarget,
    browser_databases: Vec<Utf8PathBuf>,
    trusted_browsers: RefCell<BTreeSet<Utf8PathBuf>>,
    current_dir: RefCell<PathBuf>,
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
    fn new(home: &Utf8Path, current_dir: &Utf8Path) -> Self {
        Self {
            home: home.as_std_path().to_path_buf(),
            target: PlatformTarget::Macos,
            browser_databases: Vec::new(),
            trusted_browsers: RefCell::new(BTreeSet::new()),
            current_dir: RefCell::new(current_dir.as_std_path().to_path_buf()),
            certificates: RefCell::new(Vec::new()),
            keychain_error: None,
            operations: RefCell::new(Vec::new()),
            terminal_width: None,
            #[cfg(target_os = "macos")]
            openssl_ca_directory: None,
            #[cfg(target_os = "macos")]
            helper_protocol_version: HELPER_PROTOCOL_VERSION,
        }
    }

    fn with_certificate(self, certificate: KeychainCertificate) -> Self {
        self.certificates.borrow_mut().push(certificate);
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
    fn platform_target(&self) -> Result<PlatformTarget, PlatformError> {
        Ok(self.target)
    }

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

    fn inspect_low_ports(&self) -> Result<platform::LowPortInspection, platform::PlatformError> {
        Err(platform::PlatformError::PrivilegedHelperUnavailable)
    }

    fn var_os(&self, _key: &str) -> Option<OsString> {
        None
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.current_dir.borrow().clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from("/bin/pv"))
    }

    fn stdin_is_terminal(&self) -> bool {
        false
    }

    fn stdout_is_terminal(&self) -> bool {
        self.terminal_width.is_some()
    }

    fn terminal_width(&self) -> Option<usize> {
        self.terminal_width
    }

    fn open_url(&self, _url: &str) -> io::Result<()> {
        Ok(())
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
        let certificate_pem = state::fs::read_to_string(certificate_path)
            .map_err(|error| PlatformError::SystemIntegration(error.to_string()))?;
        let metadata = LocalCaMetadata::from_certificate_pem(&certificate_pem)?;
        self.certificates
            .borrow_mut()
            .retain(|certificate| certificate.metadata.fingerprint != metadata.fingerprint);
        self.certificates.borrow_mut().push(KeychainCertificate {
            metadata: metadata.clone(),
            trust: KeychainTrustResult::TrustRoot,
        });
        self.operations
            .borrow_mut()
            .push(format!("trust {}", metadata.fingerprint));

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
fn ca_trust_generates_local_ca_and_trusts_system_keychain() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("work");
    let environment = TestEnvironment::new(&home, &current_dir);
    let paths = pv_paths(&home);

    let output = run_pv(&["ca:trust"], &environment)?;
    let certificate = read_required_file(&paths.ca_certificate())?;
    let private_key = read_required_file(&paths.ca_private_key())?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_no_privileged_guidance(&output.stdout);
    assert!(certificate.contains("BEGIN CERTIFICATE"));
    assert!(private_key.contains("BEGIN PRIVATE KEY"));
    assert_eq!(environment.certificates.borrow().len(), 1);

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            paths.ca_certificate(),
            paths.ca_private_key(),
            environment.operations.borrow().clone(),
        ));
    });

    Ok(())
}

#[test]
fn ca_trust_reuses_existing_current_local_ca() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("work");
    let environment = TestEnvironment::new(&home, &current_dir);
    let paths = pv_paths(&home);
    let generated = generate_local_ca()?;
    write_file(&paths.ca_certificate(), &generated.certificate_pem)?;
    write_file(&paths.ca_private_key(), &generated.private_key_pem)?;

    let output = run_pv(&["ca:trust"], &environment)?;
    let certificate_after = read_required_file(&paths.ca_certificate())?;
    let private_key_after = read_required_file(&paths.ca_private_key())?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(certificate_after, generated.certificate_pem);
    assert_eq!(private_key_after, generated.private_key_pem);

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_trust_repairs_missing_openssl_ca_by_fingerprint() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = pv_paths(&home);
    let ca = generate_local_ca()?;
    write_file(&paths.ca_certificate(), &ca.certificate_pem)?;
    write_file(&paths.ca_private_key(), &ca.private_key_pem)?;
    let fingerprint = ca.metadata.fingerprint.clone();
    let mut environment =
        TestEnvironment::new(&home, tempdir.path()).with_certificate(KeychainCertificate {
            metadata: ca.metadata,
            trust: KeychainTrustResult::TrustRoot,
        });
    environment.openssl_ca_directory = Some(home.join("etc/ssl/certs"));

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
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("work");
    let paths = pv_paths(&home);
    let generated = generate_local_ca()?;
    write_file(&paths.ca_certificate(), &generated.certificate_pem)?;
    write_file(&paths.ca_private_key(), &generated.private_key_pem)?;
    let current_environment = TestEnvironment::new(&home, &current_dir)
        .with_certificate(KeychainCertificate {
            metadata: generated.metadata.clone(),
            trust: KeychainTrustResult::TrustRoot,
        })
        .on_terminal(120);
    let untrusted_environment = TestEnvironment::new(&home, &current_dir).on_terminal(120);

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
fn ca_trust_repairs_malformed_local_ca_files() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("work");
    let environment = TestEnvironment::new(&home, &current_dir);
    let paths = pv_paths(&home);
    write_file(&paths.ca_certificate(), "not a certificate\n")?;
    write_file(&paths.ca_private_key(), "not a private key\n")?;

    let output = run_pv(&["ca:trust"], &environment)?;
    let certificate_after = read_required_file(&paths.ca_certificate())?;
    let private_key_after = read_required_file(&paths.ca_private_key())?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(certificate_after.contains("BEGIN CERTIFICATE"));
    assert!(private_key_after.contains("BEGIN PRIVATE KEY"));

    Ok(())
}

#[test]
fn ca_trust_handles_denied_system_ca() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("work");
    let paths = pv_paths(&home);
    let generated = generate_local_ca()?;
    write_file(&paths.ca_certificate(), &generated.certificate_pem)?;
    write_file(&paths.ca_private_key(), &generated.private_key_pem)?;
    let environment =
        TestEnvironment::new(&home, &current_dir).with_certificate(KeychainCertificate {
            metadata: generated.metadata.clone(),
            trust: KeychainTrustResult::Deny,
        });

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

    #[cfg(not(target_os = "macos"))]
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
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("work");
    let paths = pv_paths(&home);
    let missing_environment = TestEnvironment::new(&home, &current_dir);

    let missing = run_pv(&["ca:status"], &missing_environment)?;
    let certificate_after_missing = read_optional_file(&paths.ca_certificate())?;
    let key_after_missing = read_optional_file(&paths.ca_private_key())?;

    let generated = generate_local_ca()?;
    write_file(&paths.ca_certificate(), &generated.certificate_pem)?;
    write_file(&paths.ca_private_key(), &generated.private_key_pem)?;
    let current_environment =
        TestEnvironment::new(&home, &current_dir).with_certificate(KeychainCertificate {
            metadata: generated.metadata.clone(),
            trust: KeychainTrustResult::TrustRoot,
        });
    let current = run_pv(&["ca:status"], &current_environment)?;
    let current_on_terminal = run_pv(
        &["ca:status", "--no-color"],
        &TestEnvironment::new(&home, &current_dir)
            .with_certificate(KeychainCertificate {
                metadata: generated.metadata.clone(),
                trust: KeychainTrustResult::TrustRoot,
            })
            // Forty columns hold every label but never a path, however short the temporary
            // directory's own path is.
            .on_terminal(40),
    )?;

    let unreadable_environment =
        TestEnvironment::new(&home, &current_dir).with_keychain_error("fixture keychain failure");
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
fn ca_untrust_removes_system_trust_and_keeps_local_ca_files() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("work");
    let paths = pv_paths(&home);
    let generated = generate_local_ca()?;
    write_file(&paths.ca_certificate(), &generated.certificate_pem)?;
    write_file(&paths.ca_private_key(), &generated.private_key_pem)?;
    let trusted = TestEnvironment::new(&home, &current_dir).with_certificate(KeychainCertificate {
        metadata: generated.metadata.clone(),
        trust: KeychainTrustResult::TrustRoot,
    });
    let untrusted = TestEnvironment::new(&home, &current_dir);

    let removed = run_pv(&["ca:untrust"], &trusted)?;
    let absent = run_pv(&["ca:untrust"], &untrusted)?;

    for output in [&removed, &absent] {
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_no_privileged_guidance(&output.stdout);
    }
    assert_eq!(
        read_required_file(&paths.ca_certificate())?,
        generated.certificate_pem
    );
    assert_eq!(
        read_required_file(&paths.ca_private_key())?,
        generated.private_key_pem
    );
    assert!(trusted.certificates.borrow().is_empty());

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((removed, trusted.operations.borrow().clone(), absent));
    });

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ca_untrust_removes_rotated_openssl_cas_already_absent_from_keychain() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = pv_paths(&home);
    let mut environment = TestEnvironment::new(&home, tempdir.path());
    let directory = home.join("etc/ssl/certs");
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
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = pv_paths(&home);
    let mut environment = TestEnvironment::new(&home, tempdir.path());
    let directory = home.join("etc/ssl/certs");
    environment.openssl_ca_directory = Some(directory.clone());
    environment.helper_protocol_version = HELPER_PROTOCOL_VERSION - 1;
    let generated = generate_local_ca()?;
    write_file(&paths.ca_certificate(), &generated.certificate_pem)?;
    write_file(&paths.ca_private_key(), &generated.private_key_pem)?;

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

fn pv_paths(home: &Utf8Path) -> PvPaths {
    PvPaths::for_home(home.to_path_buf())
}

fn read_required_file(path: &Utf8Path) -> anyhow::Result<String> {
    read_optional_file(path)?
        .ok_or_else(|| anyhow::anyhow!("expected fixture file to exist: {path}"))
}

fn read_optional_file(path: &Utf8Path) -> anyhow::Result<Option<String>> {
    match state::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn write_file(path: &Utf8Path, content: &str) -> anyhow::Result<()> {
    state::fs::write_sensitive_file(path, content)?;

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
    let mut settings = insta::Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.add_filter(r"[a-f0-9]{64}", "<fingerprint>");
    // Each system names its trust store; the CA flow is the same on both.
    settings.add_filter("System CA", "System keychain");
    settings.bind(assertion);
}

#[test]
fn linux_ca_trust_follows_the_local_ca_into_browser_databases() -> anyhow::Result<()> {
    let directory = tempdir()?;
    let home = directory.path().join("home");
    let mut environment = TestEnvironment::new(&home, directory.path());
    environment.target = PlatformTarget::Linux;
    environment.browser_databases = vec![
        home.join(".pki/nssdb"),
        home.join(".mozilla/firefox/default"),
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
