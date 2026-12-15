#![cfg(target_os = "linux")]

use std::cell::{Cell, RefCell};
use std::io;
use std::path::PathBuf;

use camino::{Utf8Path, Utf8PathBuf};
use cli::Environment;
use platform::{PlatformError, ResolverConfig, ResolverFileState, SYSTEM_RESOLVER_TEST_PATH};
use serde_json::Value;
use state::{PvPaths, fs};

pub(crate) struct LinuxEnvironment {
    pub(crate) home: Utf8PathBuf,
    pub(crate) resolver: ResolverFileState,
    pub(crate) operations: RefCell<Vec<&'static str>>,
    pub(crate) fail_next_enable: Cell<bool>,
}

impl LinuxEnvironment {
    pub(crate) fn new(home: &Utf8Path) -> Self {
        Self {
            home: home.to_owned(),
            resolver: ResolverFileState::Missing {
                path: SYSTEM_RESOLVER_TEST_PATH.into(),
            },
            operations: RefCell::new(Vec::new()),
            fail_next_enable: Cell::new(false),
        }
    }
}

impl Environment for LinuxEnvironment {
    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.as_std_path().to_owned())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.home.as_std_path().to_owned())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PvPaths::for_home(&self.home)
            .active_pv_binary()
            .into_std_path_buf())
    }

    fn enable_daemon_registration(&self, _path: &Utf8Path) -> Result<(), PlatformError> {
        self.operations.borrow_mut().push("enable");
        if self.fail_next_enable.replace(false) {
            return Err(PlatformError::SystemIntegration(
                "fixture rejected enable".to_owned(),
            ));
        }
        Ok(())
    }

    fn restart_daemon_registration(&self) -> Result<(), PlatformError> {
        self.operations.borrow_mut().push("restart");
        Err(PlatformError::SystemIntegration(
            "fixture stopped before health".to_owned(),
        ))
    }

    fn stop_daemon_registration(&self) -> Result<(), PlatformError> {
        self.operations.borrow_mut().push("stop");
        Ok(())
    }

    fn remove_daemon_registration(&self, path: &Utf8Path) -> Result<(), PlatformError> {
        self.operations.borrow_mut().push("remove");
        fs::remove_file(path).map_err(|error| PlatformError::DaemonRegistrationFile(error.into()))
    }

    fn daemon_process_for_stop(
        &self,
        _paths: &PvPaths,
    ) -> Result<Option<daemon::DaemonProcess>, daemon::DaemonError> {
        Ok(None)
    }

    fn check_linux_setup_host(&self) -> Result<(), PlatformError> {
        Err(PlatformError::SystemIntegration(
            "fixture host has no active systemd-resolved".to_owned(),
        ))
    }

    fn os_release_path(&self) -> PathBuf {
        self.home.join("etc/os-release").into_std_path_buf()
    }

    fn inspect_system_resolver(&self, _expected: Option<&ResolverConfig>) -> ResolverFileState {
        self.resolver.clone()
    }

    fn apply_system_resolver(&self, port: u16) -> Result<(), PlatformError> {
        panic!("read-only inspection tried to set the DNS port to {port}")
    }

    fn remove_system_resolver(&self) -> Result<(), PlatformError> {
        panic!("read-only inspection tried to remove the DNS configuration")
    }

    fn privileged_helper_status(&self) -> Result<platform::PrivilegedHelperStatus, PlatformError> {
        Err(PlatformError::PrivilegedHelperUnavailable)
    }

    fn trusted_ca_certificates(&self) -> Result<Vec<platform::KeychainCertificate>, PlatformError> {
        Ok(Vec::new())
    }
}

pub(crate) fn doctor_check<'a>(report: &'a Value, name: &str) -> anyhow::Result<&'a Value> {
    report["sections"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|section| section["checks"].as_array().into_iter().flatten())
        .find(|check| check["name"] == name)
        .ok_or_else(|| anyhow::anyhow!("missing {name} diagnostic"))
}
