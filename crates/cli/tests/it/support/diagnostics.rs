use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;

use super::{RunOutput, run_pv, trust_certificate};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use cli::Environment;
#[cfg(target_os = "macos")]
use platform::DaemonRegistrationConfig;
use platform::{
    HELPER_PROTOCOL_VERSION, KeychainCertificate, KeychainTrustResult, LocalCaMetadata,
    PRIVILEGED_HELPER_VERSION, PlatformError, PrivilegedHelperStatus, ResolverConfig,
    ResolverFileState, SYSTEM_RESOLVER_TEST_PATH, TrustDomainState,
};
use pv_fake::seed_local_ca;
use state::{PvPaths, testing::test_home};

pub(crate) fn diagnostic_home() -> io::Result<(Utf8TempDir, PvPaths, DiagnosticEnvironment)> {
    let (directory, paths) = test_home()?;
    let environment = DiagnosticEnvironment::new(paths.home());
    Ok((directory, paths, environment))
}

#[derive(Debug)]
pub(crate) struct DiagnosticEnvironment {
    home: PathBuf,
    pub(crate) resolver: RefCell<ResolverFileState>,
    pub(crate) trusted_certificates: RefCell<Vec<KeychainCertificate>>,
    pub(crate) browser_databases: Vec<Utf8PathBuf>,
    pub(crate) trusted_browsers: RefCell<BTreeSet<Utf8PathBuf>>,
    pub(crate) keychain_error: Option<String>,
    pub(crate) operations: RefCell<Vec<String>>,
    pub(crate) helper_protocol_version: u32,
    pub(crate) helper_version: Cell<Option<&'static str>>,
    pub(crate) helper_authentication_error: Cell<bool>,
    #[cfg(target_os = "macos")]
    pub(crate) openssl_ca_directory: Utf8PathBuf,
    #[cfg(target_os = "macos")]
    pub(crate) inspect_openssl_ca: Cell<bool>,
    #[cfg(target_os = "macos")]
    pub(crate) custom_macos_ca_trust: Cell<bool>,
    pub(crate) terminal_width: Cell<Option<usize>>,
}

impl DiagnosticEnvironment {
    fn new(home: &Utf8Path) -> Self {
        Self {
            home: home.as_std_path().to_path_buf(),
            resolver: RefCell::new(ResolverFileState::Missing {
                path: SYSTEM_RESOLVER_TEST_PATH.into(),
            }),
            trusted_certificates: RefCell::new(Vec::new()),
            browser_databases: Vec::new(),
            trusted_browsers: RefCell::default(),
            keychain_error: None,
            operations: RefCell::default(),
            helper_protocol_version: HELPER_PROTOCOL_VERSION,
            helper_version: Cell::new(Some(PRIVILEGED_HELPER_VERSION)),
            helper_authentication_error: Cell::new(false),
            #[cfg(target_os = "macos")]
            openssl_ca_directory: home.join("etc/ssl/certs"),
            #[cfg(target_os = "macos")]
            inspect_openssl_ca: Cell::new(false),
            #[cfg(target_os = "macos")]
            custom_macos_ca_trust: Cell::new(false),
            terminal_width: Cell::new(None),
        }
    }

    pub(crate) fn run_read_only(&self, args: &[&str]) -> anyhow::Result<RunOutput> {
        let before = self.operations.borrow().len();
        let output = run_pv(args, self)?;
        assert_eq!(
            self.operations.borrow().len(),
            before,
            "{args:?} changed CA trust"
        );
        Ok(output)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn seed_launch_agent(&self, paths: &PvPaths) -> anyhow::Result<()> {
        let launch_agent = DaemonRegistrationConfig::new(
            "/bin/pv",
            paths.daemon_registration_stdout_log(),
            paths.daemon_registration_stderr_log(),
        );
        let path = Utf8PathBuf::try_from(self.daemon_registration_path())?;
        platform::write_daemon_registration_file(&path, &launch_agent)?;
        Ok(())
    }

    pub(crate) fn seed_trusted_ca(&self, paths: &PvPaths) -> anyhow::Result<String> {
        let metadata = seed_local_ca(paths)?.metadata;
        let fingerprint = metadata.fingerprint.clone();
        self.trusted_certificates
            .borrow_mut()
            .push(KeychainCertificate {
                metadata,
                trust: KeychainTrustResult::TrustRoot,
            });
        Ok(fingerprint)
    }
}

impl Environment for DiagnosticEnvironment {
    /// Another web server holds port 80.
    fn inspect_low_ports(&self) -> Result<platform::LowPortInspection, PlatformError> {
        Ok(platform::LowPortInspection {
            ports: vec![
                platform::LowPortState {
                    port: 80,
                    available: false,
                    owners: vec![platform::PortOwner {
                        pid: 4242,
                        command: "nginx".to_owned(),
                    }],
                },
                platform::LowPortState {
                    port: 443,
                    available: true,
                    owners: Vec::new(),
                },
            ],
        })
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
        self.terminal_width.get().is_some()
    }

    fn terminal_width(&self) -> Option<usize> {
        self.terminal_width.get()
    }

    fn inspect_system_resolver(&self, _expected: Option<&ResolverConfig>) -> ResolverFileState {
        self.resolver.borrow().clone()
    }

    #[cfg(target_os = "macos")]
    fn openssl_ca_directory(&self) -> Option<&Utf8Path> {
        self.inspect_openssl_ca
            .get()
            .then_some(&self.openssl_ca_directory)
    }

    #[cfg(target_os = "macos")]
    fn has_custom_macos_ca_trust(&self, _certificate: &Utf8Path) -> Result<bool, PlatformError> {
        Ok(self.custom_macos_ca_trust.get())
    }

    fn browser_ca_databases(&self, _home: &Utf8Path) -> Result<Vec<Utf8PathBuf>, PlatformError> {
        Ok(self.browser_databases.clone())
    }

    fn inspect_browser_ca_trust(
        &self,
        database: &Utf8Path,
        metadata: &LocalCaMetadata,
    ) -> TrustDomainState {
        let fingerprint = metadata.fingerprint.clone();
        if self.trusted_browsers.borrow().contains(database) {
            TrustDomainState::Current { fingerprint }
        } else {
            TrustDomainState::NotTrusted { fingerprint }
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

    fn trusted_ca_certificates(&self) -> Result<Vec<KeychainCertificate>, PlatformError> {
        if let Some(message) = &self.keychain_error {
            return Err(PlatformError::Keychain(message.clone()));
        }

        Ok(self.trusted_certificates.borrow().clone())
    }

    fn trust_system_ca(&self, certificate_path: &Utf8Path) -> Result<(), PlatformError> {
        let operation = trust_certificate(
            &mut self.trusted_certificates.borrow_mut(),
            certificate_path,
        )?;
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
            self.operations
                .borrow_mut()
                .push("remove openssl".to_owned());
            platform::remove_openssl_ca_files(directory)?;
        }
        Ok(())
    }

    fn untrust_system_ca(&self, fingerprint: &str) -> Result<(), PlatformError> {
        #[cfg(target_os = "macos")]
        self.remove_openssl_ca()?;
        self.trusted_certificates
            .borrow_mut()
            .retain(|certificate| certificate.metadata.fingerprint != fingerprint);
        self.operations
            .borrow_mut()
            .push(format!("untrust {fingerprint}"));

        Ok(())
    }

    fn privileged_helper_status(&self) -> Result<PrivilegedHelperStatus, PlatformError> {
        if self.helper_authentication_error.get() {
            return Err(PlatformError::PrivilegedHelperAuthentication(
                "peer UID 502 does not match installing UID 501".to_string(),
            ));
        }

        let version = self
            .helper_version
            .get()
            .ok_or(PlatformError::PrivilegedHelperUnavailable)?;
        Ok(PrivilegedHelperStatus {
            version: version.to_string(),
            protocol_version: self.helper_protocol_version,
            owner_uid: 501,
        })
    }
}
