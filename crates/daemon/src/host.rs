//! How the daemon reaches the host: where the Gateway's ports 80 and 443 come from, and whether it
//! keeps `.test` DNS configured.

#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Mutex, PoisonError};

#[cfg(target_os = "macos")]
use camino::Utf8Path;
#[cfg(unix)]
use platform::GatewayListeners;
use platform::{GatewayListenerError, GatewayListenerSource};
#[cfg(target_os = "macos")]
use platform::{
    KeychainCertificate, NativeSystemTrustInspector, OPENSSL_CA_DIRECTORY, PrivilegedHelperClient,
    openssl_ca_subject_hash,
};

use crate::{DaemonError, Result};

/// What the daemon takes from the host. `pv daemon:run` uses [`HostIntegration::production`];
/// tests bind two test ports instead and never repair DNS.
#[derive(Clone, Debug)]
pub struct HostIntegration {
    pub gateway_listeners: GatewayListenerSource,
    pub dns_repair: DnsRepair,
    #[cfg(target_os = "macos")]
    pub openssl_ca: Option<Arc<dyn OpenSslCaHost>>,
}

impl HostIntegration {
    /// Bind on the supplied ports without repairing system DNS or certificate trust.
    pub fn isolated([http_port, https_port]: [u16; 2]) -> Self {
        Self {
            gateway_listeners: GatewayListenerSource::Bind {
                http_port,
                https_port,
            },
            dns_repair: DnsRepair::Off,
            #[cfg(target_os = "macos")]
            openssl_ca: None,
        }
    }

    pub fn production() -> Self {
        Self {
            gateway_listeners: GatewayListenerSource::production(),
            dns_repair: DnsRepair::Helper,
            #[cfg(target_os = "macos")]
            openssl_ca: Some(Arc::new(NativeSystemTrustInspector)),
        }
    }
}

/// The macOS trust sources used by the OpenSSL health check.
#[cfg(target_os = "macos")]
pub trait OpenSslCaHost: std::fmt::Debug + Send + Sync {
    fn trusted_certificates(&self) -> platform::Result<Vec<KeychainCertificate>>;
    fn directory(&self) -> &Utf8Path;
    fn subject_hash(&self, certificate: &Utf8Path) -> platform::Result<String> {
        openssl_ca_subject_hash(certificate)
    }
    fn repair(&self, fingerprint: &str) -> platform::Result<()>;
}

#[cfg(target_os = "macos")]
impl OpenSslCaHost for NativeSystemTrustInspector {
    fn trusted_certificates(&self) -> platform::Result<Vec<KeychainCertificate>> {
        platform::trusted_ca_certificates()
    }

    fn directory(&self) -> &Utf8Path {
        Utf8Path::new(OPENSSL_CA_DIRECTORY)
    }

    fn repair(&self, fingerprint: &str) -> platform::Result<()> {
        PrivilegedHelperClient.repair_openssl_ca(fingerprint)
    }
}

/// Whether the daemon asks PV's privileged helper to keep the system's `.test` resolver
/// configuration pointed at PV's DNS port.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DnsRepair {
    Helper,
    Off,
}

/// The Gateway's two listening sockets, held for the daemon's lifetime. launchd hands its sockets
/// over once per process, so they are taken when the daemon starts. Bound sockets wait until a
/// Gateway first has to start, by when the previous Gateway has released the ports.
#[derive(Debug)]
pub struct GatewayListenerHolder {
    source: GatewayListenerSource,
    #[cfg(unix)]
    listeners: Mutex<Option<GatewayListeners>>,
    /// Why launchd's sockets are unusable, for every later start in this process.
    #[cfg(unix)]
    launchd_failure: Option<String>,
}

impl GatewayListenerHolder {
    pub fn new(source: GatewayListenerSource) -> Self {
        #[cfg(unix)]
        let (listeners, launchd_failure) = match source {
            GatewayListenerSource::Launchd => match source.open() {
                Ok(listeners) => (Some(listeners), None),
                Err(error) => (None, Some(failure_message(&error))),
            },
            GatewayListenerSource::Bind { .. } => (None, None),
        };

        Self {
            source,
            #[cfg(unix)]
            listeners: Mutex::new(listeners),
            #[cfg(unix)]
            launchd_failure,
        }
    }

    pub fn source(&self) -> GatewayListenerSource {
        self.source
    }

    /// Caddy opens its own sockets on Windows. Probe for a conflict only after
    /// the previous Gateway has stopped and leave both ports free for Caddy.
    #[cfg(windows)]
    pub(crate) fn check_ports(&self) -> Result<()> {
        let (http, https) = self.source.ports();
        let ports = [http, https]
            .into_iter()
            .filter(|&port| !platform::loopback_tcp_port_available(port))
            .collect::<Vec<_>>();
        if ports.is_empty() {
            return Ok(());
        }
        Err(DaemonError::GatewayListeners {
            message: failure_message(&GatewayListenerError::Unavailable { ports }),
        })
    }

    /// Copies of the listeners for a Gateway about to start, binding them first if needed.
    #[cfg(unix)]
    pub(crate) fn for_start(&self) -> Result<GatewayListeners> {
        if let Some(message) = &self.launchd_failure {
            return Err(DaemonError::GatewayListeners {
                message: message.clone(),
            });
        }
        let mut held = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let listeners = match held.take() {
            Some(listeners) => listeners,
            None => self
                .source
                .open()
                .map_err(|error| DaemonError::GatewayListeners {
                    message: failure_message(&error),
                })?,
        };
        let copies = listeners.try_clone();
        *held = Some(listeners);

        Ok(copies?)
    }
}

const IN_USE_BY_ANOTHER_PROGRAM: &str = "is in use by another program";
const IN_USE_BY_OTHER_PROGRAMS: &str = "are in use by other programs";

/// Whether the Gateway failed because other programs hold its ports, so `pv doctor` can name them.
/// Any other failure leaves the ports with PV.
pub fn gateway_failure_is_port_conflict(message: &str) -> bool {
    message.contains(IN_USE_BY_ANOTHER_PROGRAM) || message.contains(IN_USE_BY_OTHER_PROGRAMS)
}

/// What a user sees on the Gateway when it has no listeners: why, and the command that repairs it.
fn failure_message(error: &GatewayListenerError) -> String {
    match error {
        GatewayListenerError::Unavailable { ports } => match ports.as_slice() {
            [port] => format!(
                "Port {port} {IN_USE_BY_ANOTHER_PROGRAM}; free it, then run `pv daemon:restart`."
            ),
            ports => format!(
                "Ports {} {IN_USE_BY_OTHER_PROGRAMS}; free them, then run `pv daemon:restart`.",
                ports
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
        },
        GatewayListenerError::NotLaunchdManaged => {
            "PV's daemon was not started by launchd; run `pv daemon:enable`.".to_owned()
        }
        GatewayListenerError::LaunchAgentWithoutSockets => {
            "PV's LaunchAgent predates port sockets; run `pv daemon:restart`.".to_owned()
        }
        GatewayListenerError::NotPermitted => {
            "Ports 80 and 443 are not available to PV; run `pv setup`.".to_owned()
        }
        GatewayListenerError::Io(error) => format!("PV could not open ports 80 and 443: {error}"),
    }
}
