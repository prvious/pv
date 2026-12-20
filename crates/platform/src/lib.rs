use std::io;

use tokio::runtime::{Builder, Runtime};

mod browser;
mod ca;
pub use pv_clock as clock;
#[cfg(unix)]
mod command;
#[cfg(unix)]
mod command_group;
#[cfg(unix)]
mod daemon_registration;
mod error;
mod gateway_listeners;
#[cfg(unix)]
mod helper;
pub mod hooks;
#[cfg(target_os = "linux")]
mod linux_host;
mod low_port;
mod managed_file;
mod port;
#[cfg(unix)]
mod process;
mod resolver;
#[cfg(target_os = "linux")]
mod systemd;
mod trust;
#[cfg(target_os = "linux")]
mod unprivileged_ports;

#[cfg(target_os = "linux")]
pub use process::inspect_process_comm;

pub use browser::open_url;
pub use ca::{
    CaFileState, CaRepairReason, GeneratedLocalCa, LocalCaMetadata, ProjectCertificate,
    generate_local_ca, generate_project_certificate, inspect_local_ca_files,
    sign_project_certificate,
};
#[cfg(unix)]
pub use daemon_registration::{
    DAEMON_REGISTRATION_FILE_NAME, DAEMON_REGISTRATION_LABEL, DAEMON_REGISTRATION_NAME,
    DaemonRegistrationConfig, DaemonRegistrationFileState, daemon_registration_enabled,
    daemon_registration_path, enable_daemon_registration, inspect_daemon_registration_file,
    remove_daemon_registration, restart_daemon_registration, stop_daemon_registration,
    write_daemon_registration_file,
};
pub use error::{PlatformError, Result};
pub use gateway_listeners::{
    GATEWAY_HTTP_PORT, GATEWAY_HTTPS_PORT, GatewayListenerError, GatewayListenerSource,
};
#[cfg(unix)]
pub use gateway_listeners::{GATEWAY_HTTP_SOCKET, GATEWAY_HTTPS_SOCKET, GatewayListeners};
#[cfg(target_os = "linux")]
pub use helper::run_privileged_helper_lifecycle;

#[cfg(unix)]
pub use command_group::CommandGroup;
#[cfg(windows)]
pub mod windows;
#[cfg(unix)]
pub use helper::{
    HELPER_EXECUTABLE_PATH, HELPER_LAUNCH_DAEMON_PATH, HELPER_METADATA_PATH,
    HELPER_PROTOCOL_VERSION, HELPER_SOCKET_PATH, PRIVILEGED_HELPER_VERSION, PrivilegedHelperClient,
    PrivilegedHelperInstallOutcome, PrivilegedHelperStatus, install_privileged_helper,
    remove_privileged_helper, serve_privileged_helper,
};
#[cfg(target_os = "linux")]
pub use linux_host::{check_linux_resolved_stub, check_linux_setup_host};
#[cfg(windows)]
pub use low_port::inspect_low_ports;
pub use low_port::{LowPortInspection, LowPortState, PortOwner};
pub use port::loopback_tcp_port_available;
#[cfg(unix)]
pub use process::{
    BootSessionId, ProcessEvents, ProcessExitWatch, ProcessIdentity, ProcessStartIdentity,
    current_boot_session_id, current_boot_time_secs, exec_replace, exec_replace_with_env,
    inspect_process_identity, inspect_process_start_identity, process_group_has_live_members,
    process_is_zombie,
};
#[cfg(unix)]
pub use resolver::DNS_LISTEN_ADDRESS;
#[cfg(target_os = "macos")]
pub use resolver::inspect_resolver_file;
pub use resolver::{
    ResolverConfig, ResolverFileState, SYSTEM_RESOLVER_TEST_PATH, apply_system_resolver,
    inspect_system_resolver, remove_system_resolver,
};
#[cfg(target_os = "linux")]
pub use resolver::{start_resolver_link, stop_resolver_link};
#[cfg(target_os = "linux")]
pub use trust::linux::{
    browser_ca_databases, inspect_browser_ca_trust, trust_browser_ca, trusted_ca_certificates,
    untrust_browser_ca,
};
#[cfg(target_os = "macos")]
pub use trust::openssl::{
    OPENSSL_CA_DIRECTORY, openssl_ca_fingerprints, openssl_ca_is_installed,
    openssl_ca_is_installed_with_hash, openssl_ca_subject_hash, remove_openssl_ca_files,
};
pub use trust::{
    KeychainCertificate, KeychainTrustResult, TrustDomainState, inspect_system_ca_trust,
    trust_system_ca, trusted_pv_ca_fingerprints, untrust_system_ca,
};
#[cfg(target_os = "macos")]
pub use trust::{
    NativeSystemTrustInspector, has_custom_macos_ca_trust, inspect_browser_ca_trust,
    trust_browser_ca, trusted_ca_certificates, untrust_browser_ca,
};
#[cfg(target_os = "linux")]
pub use unprivileged_ports::{
    UNPRIVILEGED_PORTS_PATH, UnprivilegedPortsState, inspect_unprivileged_ports,
};
#[cfg(windows)]
pub use windows::helper::{
    HELPER_PROTOCOL_VERSION, PRIVILEGED_HELPER_VERSION, PrivilegedHelperClient,
    PrivilegedHelperInstallOutcome, PrivilegedHelperStatus, install_privileged_helper,
    remove_privileged_helper,
};
#[cfg(windows)]
pub use windows::process::{
    BootSessionId, ProcessIdentity, ProcessStartIdentity, current_boot_session_id,
    inspect_process_identity, inspect_process_start_identity,
};
#[cfg(windows)]
pub use windows::registration::{
    DAEMON_REGISTRATION_NAME, DaemonRegistrationConfig, DaemonRegistrationFileState,
    daemon_registration_enabled, daemon_registration_path, enable_daemon_registration,
    inspect_daemon_registration_file, remove_daemon_registration, restart_daemon_registration,
    stop_daemon_registration, write_daemon_registration_file,
};
#[cfg(windows)]
pub use windows::roots::trusted_ca_certificates;

/// Build a runtime for a synchronous caller that drives its own I/O and timers.
pub fn current_thread_runtime() -> io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}
