use std::cell::{Cell, RefCell};
use std::io;
use std::path::PathBuf;

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use cli::Environment;
use platform::{
    DaemonRegistrationConfig, HELPER_PROTOCOL_VERSION, KeychainCertificate, KeychainTrustResult,
    PRIVILEGED_HELPER_VERSION, PrivilegedHelperStatus, ResolverConfig, ResolverFileState,
    SYSTEM_RESOLVER_TEST_PATH,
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
    helper_status: RefCell<Option<PrivilegedHelperStatus>>,
    helper_authentication_error: Cell<bool>,
    pub(crate) openssl_ca_directory: Utf8PathBuf,
    pub(crate) inspect_openssl_ca: Cell<bool>,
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
            helper_status: RefCell::new(Some(PrivilegedHelperStatus {
                version: PRIVILEGED_HELPER_VERSION.to_string(),
                protocol_version: HELPER_PROTOCOL_VERSION,
                owner_uid: 501,
            })),
            helper_authentication_error: Cell::new(false),
            openssl_ca_directory: home.join("etc/ssl/certs"),
            inspect_openssl_ca: Cell::new(false),
            custom_macos_ca_trust: Cell::new(false),
            terminal_width: Cell::new(None),
        }
    }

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

    pub(crate) fn seed_trusted_ca(&self, paths: &PvPaths) -> anyhow::Result<()> {
        self.trusted_certificates
            .borrow_mut()
            .push(KeychainCertificate {
                metadata: seed_local_ca(paths)?.metadata,
                trust: KeychainTrustResult::TrustRoot,
            });
        Ok(())
    }

    pub(crate) fn set_helper_missing(&self) {
        self.helper_status.replace(None);
    }

    pub(crate) fn set_helper_status(&self, version: &str, protocol_version: u32) {
        self.helper_status.replace(Some(PrivilegedHelperStatus {
            version: version.to_string(),
            protocol_version,
            owner_uid: 501,
        }));
    }

    pub(crate) fn set_helper_authentication_error(&self) {
        self.helper_authentication_error.set(true);
    }
}

impl Environment for DiagnosticEnvironment {
    /// Another web server holds port 80.
    fn inspect_low_ports(&self) -> Result<platform::LowPortInspection, platform::PlatformError> {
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

    fn openssl_ca_directory(&self) -> Option<&Utf8Path> {
        self.inspect_openssl_ca
            .get()
            .then_some(&self.openssl_ca_directory)
    }

    fn has_custom_macos_ca_trust(
        &self,
        _certificate: &Utf8Path,
    ) -> Result<bool, platform::PlatformError> {
        Ok(self.custom_macos_ca_trust.get())
    }

    fn trusted_ca_certificates(&self) -> Result<Vec<KeychainCertificate>, platform::PlatformError> {
        Ok(self.trusted_certificates.borrow().clone())
    }

    fn privileged_helper_status(&self) -> Result<PrivilegedHelperStatus, platform::PlatformError> {
        if self.helper_authentication_error.get() {
            return Err(platform::PlatformError::PrivilegedHelperAuthentication(
                "peer UID 502 does not match installing UID 501".to_string(),
            ));
        }

        self.helper_status
            .borrow()
            .clone()
            .ok_or(platform::PlatformError::PrivilegedHelperUnavailable)
    }
}
