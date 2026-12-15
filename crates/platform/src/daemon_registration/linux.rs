use std::fmt::Display;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use zbus::{Connection, Proxy};

use super::{
    DaemonRegistrationFileState, delete_registration_file, inspect_daemon_registration_file,
};
use crate::PlatformError;
use crate::clock::{self, Limit};
use crate::systemd;

pub const DAEMON_REGISTRATION_LABEL: &str = "pv-daemon.service";
pub const DAEMON_REGISTRATION_FILE_NAME: &str = DAEMON_REGISTRATION_LABEL;
pub(super) const PV_MARKER: &str = "# Managed by PV";

const UNIT: &str = r#"# Managed by PV
[Unit]
Description=PV daemon
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart=%h/.pv/bin/pv daemon:run
Restart=always
RestartSec=1
KillMode=process
StandardOutput=append:%h/.pv/logs/systemd.out.log
StandardError=append:%h/.pv/logs/systemd.err.log

[Install]
WantedBy=default.target
"#;

/// The fixed per-user unit; systemd resolves its home-relative paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonRegistrationConfig;

impl DaemonRegistrationConfig {
    pub fn for_paths(_paths: &state::PvPaths) -> Self {
        Self
    }

    pub fn render(&self) -> Result<String, PlatformError> {
        Ok(UNIT.to_owned())
    }

    pub fn parse(content: &str) -> Option<Self> {
        (content == UNIT).then_some(Self)
    }
}

const OPERATION_TIMEOUT: Limit =
    Limit::new("daemon registration operation", Duration::from_secs(10));
const ACTIVATION_TIMEOUT: Limit =
    Limit::new("daemon registration activation", Duration::from_secs(15));

const SERVICE_INTERFACE: &str = "org.freedesktop.systemd1.Service";

fn registration_error(operation: &str, message: impl Display) -> PlatformError {
    PlatformError::SystemIntegration(format!("daemon registration {operation} failed: {message}"))
}

async fn manager() -> Result<Proxy<'static>, PlatformError> {
    let unavailable = |error| {
        registration_error(
            "connection",
            format!("systemd user manager unavailable: {error}"),
        )
    };
    let connection = Connection::session().await.map_err(unavailable)?;
    systemd::subscribed_manager(&connection)
        .await
        .map_err(unavailable)
}

/// Connects to the user's systemd manager, so setup can stop before it changes anything.
pub(crate) fn check_user_manager() -> Result<(), PlatformError> {
    run_operation("connection", &OPERATION_TIMEOUT, async |_manager| Ok(()))
}

/// Reload systemd's view and report whether the selected fragment belongs to PV.
/// A foreign or unreadable fragment is an error even for a stop or removal.
async fn reload_owned_unit(manager: &Proxy<'_>) -> Result<bool, PlatformError> {
    manager.call::<_, _, ()>("Reload", &()).await?;
    let Some(unit) = systemd::load_unit(manager, DAEMON_REGISTRATION_LABEL).await? else {
        return Ok(false);
    };
    let service = systemd::native_proxy(
        manager.connection(),
        unit.path().to_owned().into(),
        SERVICE_INTERFACE,
    )
    .await?;
    let load_state: String = unit.get_property("LoadState").await?;
    let fragment_path = Utf8PathBuf::from(unit.get_property::<String>("FragmentPath").await?);
    let active_state: String = unit.get_property("ActiveState").await?;
    let sub_state: String = unit.get_property("SubState").await?;
    let main_pid: u32 = service.get_property("MainPID").await?;

    if load_state == "not-found" && fragment_path.as_str().is_empty() {
        if active_state == "inactive" && sub_state == "dead" && main_pid == 0 {
            return Ok(false);
        }
        // A loaded unit can outlive its file. Clear that leftover before proceeding.
        if active_state == "active" {
            complete_job(manager, "StopUnit").await?;
        }
        systemd::reset_failed_unit(manager, DAEMON_REGISTRATION_LABEL).await?;
        return Ok(false);
    }
    match inspect_daemon_registration_file(&fragment_path, None) {
        DaemonRegistrationFileState::Current { .. } | DaemonRegistrationFileState::Stale { .. } => {
            Ok(true)
        }
        DaemonRegistrationFileState::Unreadable { path, message } => {
            Err(PlatformError::DaemonRegistrationUnreadable { path, message })
        }
        _ => Err(PlatformError::DaemonRegistrationConflict {
            path: fragment_path,
        }),
    }
}

pub fn enable(_path: &Utf8Path) -> Result<(), PlatformError> {
    run_operation("enable", &ACTIVATION_TIMEOUT, async |manager| {
        reload_owned_unit(manager).await?;
        systemd::enable_unit(manager, DAEMON_REGISTRATION_LABEL).await?;
        Ok(())
    })
}

pub(super) fn remove(path: &Utf8Path) -> Result<(), PlatformError> {
    run_operation("remove", &OPERATION_TIMEOUT, async |manager| {
        if reload_owned_unit(manager).await? {
            systemd::disable_unit(manager, DAEMON_REGISTRATION_LABEL).await?;
        }
        delete_registration_file(path)?;
        manager.call::<_, _, ()>("Reload", &()).await?;
        Ok(())
    })
}

pub fn restart() -> Result<(), PlatformError> {
    run_job("RestartUnit", &ACTIVATION_TIMEOUT)
}

pub fn stop() -> Result<(), PlatformError> {
    run_job("StopUnit", &OPERATION_TIMEOUT)
}

fn run_job(operation: &'static str, limit: &Limit) -> Result<(), PlatformError> {
    run_operation(operation, limit, async |manager| {
        let registered = reload_owned_unit(manager).await?;
        if operation == "StopUnit" && !registered {
            return Ok(());
        }
        complete_job(manager, operation).await
    })
}

async fn complete_job(manager: &Proxy<'_>, operation: &str) -> Result<(), PlatformError> {
    let result = systemd::unit_job(manager, operation, DAEMON_REGISTRATION_LABEL).await?;
    if result == "done" {
        Ok(())
    } else {
        Err(registration_error(
            operation,
            format!("systemd job finished with result {result}"),
        ))
    }
}

/// Connects to the user manager and runs `work` on one runtime, all within `limit`.
fn run_operation<T>(
    operation: &'static str,
    limit: &Limit,
    work: impl AsyncFnOnce(&Proxy<'static>) -> Result<T, PlatformError>,
) -> Result<T, PlatformError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| PlatformError::SystemIntegration(error.to_string()))?;
    runtime
        .block_on(clock::timeout(limit, async {
            work(&manager().await?).await
        }))
        .map_err(|_elapsed| {
            registration_error(
                operation,
                format!(
                    "operation did not complete within {} seconds",
                    limit.duration().as_secs()
                ),
            )
        })?
}
