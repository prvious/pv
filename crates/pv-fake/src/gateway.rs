//! The `caddy` and `frankenphp` personas: the parts of Caddy's CLI, admin API, and HTTP(S)
//! serving that PV uses. Behavior follows recordings of Caddy 2.11.4; FrankenPHP embeds Caddy, so
//! both personas behave the same.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::io::{self, Write};
use std::iter;
use std::mem::ManuallyDrop;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::FromRawFd;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use camino::{Utf8Path, Utf8PathBuf};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, HeaderMap};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use platform::clock;
use rcgen::{CertificateParams, DistinguishedName, Issuer, KeyPair};
use rustix::io::{FdFlags, fcntl_setfd};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::events::{EventKind, EventLog};
use crate::fake::{Started, hold};
use crate::{FakeSettings, GatewayListeners, response, write_fixture};

mod control;

pub use control::{GatewayRequest, gateway_requests, write_gateway_control};
use control::{Records, record_validation};

const GATE_POLL_INTERVAL: Duration = Duration::from_millis(10);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(10);
/// Caddy's adapter warning for every config PV renders, which indents with spaces.
const UNFORMATTED_WARNING: &str = r#"[{"file":"Caddyfile","line":2,"message":"Caddyfile input is not formatted; run 'caddy fmt --overwrite' to fix inconsistencies"}]"#;

/// Handles PV's `caddy`/`frankenphp` command lines: `<subcommand> --config <path> --adapter
/// caddyfile`.
pub(crate) async fn start(
    argv: &[String],
    settings: &FakeSettings,
    events: &EventLog,
    inherited: InheritedListeners,
) -> Result<Started> {
    let subcommand = argv.get(1).map(String::as_str);
    let Some(config_path) = option_value(argv, "--config") else {
        bail!(
            "expected `{}` arguments: --config <path> --adapter caddyfile",
            subcommand.unwrap_or("run")
        );
    };
    let config_path = Utf8PathBuf::from(config_path);

    match subcommand {
        Some("validate") => {
            hold(settings.validate_hold_until.as_deref(), events).await?;
            match settings.validate_exit_code {
                Some(code) => Ok(Started::Exited(code)),
                None => Ok(Started::Exited(validate(&config_path)?)),
            }
        }
        Some("run") => {
            if let Some(code) = settings.run_exit_code {
                return Ok(Started::Exited(code));
            }
            serve(&config_path, settings, events, inherited).await
        }
        _ => {
            let _write_result = writeln!(io::stderr(), "pv-fake: unsupported command {argv:?}");
            Ok(Started::Exited(2))
        }
    }
}

fn option_value<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    argv.iter()
        .position(|argument| argument == name)
        .and_then(|index| argv.get(index + 1))
        .map(String::as_str)
}

/// The listening sockets a `caddy run` config binds with `bind fd/N`, adopted once at startup.
#[derive(Debug, Default)]
pub(crate) struct InheritedListeners(HashMap<i32, std::net::TcpListener>);

impl InheritedListeners {
    /// Adopts each descriptor that `caddy run`'s config binds with `bind fd/N`, as the daemon's
    /// monitor passes the Gateway's listeners. Runs before anything else in the process opens a
    /// descriptor. A config that can't be read is left for `run` to report.
    pub(crate) fn adopt(argv: &[String]) -> Result<Self> {
        let config = match (
            argv.get(1).map(String::as_str),
            option_value(argv, "--config"),
        ) {
            (Some("run"), Some(config_path)) => {
                state::fs::read_to_string(Utf8Path::new(config_path))
                    .ok()
                    .and_then(|source| GatewayConfig::parse(&source).ok())
            }
            _ => None,
        };
        let mut listeners = HashMap::new();
        for fd in config.iter().flat_map(GatewayConfig::inherited_fds) {
            listeners.insert(fd, adopt_listener(fd)?);
        }

        Ok(Self(listeners))
    }

    /// A new handle on the inherited listener, which stays open in this process when the handle
    /// closes, as Caddy keeps an `fd` listener across loads.
    fn listen(&self, fd: i32) -> Result<TcpListener, String> {
        let listener = self
            .0
            .get(&fd)
            .ok_or_else(|| io::Error::from_raw_os_error(rustix::io::Errno::BADF.raw_os_error()))
            .and_then(std::net::TcpListener::try_clone)
            .and_then(TcpListener::from_std);

        listener.map_err(|error| {
            format!(
                "loading config: loading new config: http app module: start: listening on \
                 fd/{fd}: {error}"
            )
        })
    }
}

/// Takes ownership of an inherited listener after checking that it is a TCP socket bound to a
/// loopback port, and keeps descendants from inheriting it. Errors read like Caddy's.
fn adopt_listener(fd: i32) -> Result<std::net::TcpListener> {
    // SAFETY: only the daemon's Gateway monitor starts `caddy run` with a `bind fd/N` config, and it
    // maps the Gateway's listeners to these numbers before exec, so each is an open descriptor that
    // nothing else in this process uses. `ManuallyDrop` keeps a descriptor that fails the checks
    // below open, as it was inherited.
    let listener = ManuallyDrop::new(unsafe { std::net::TcpListener::from_raw_fd(fd) });
    let checked = socket2::SockRef::from(&*listener)
        .r#type()
        .and_then(|kind| {
            if kind == socket2::Type::STREAM {
                listener.local_addr()
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a TCP socket",
                ))
            }
        })
        .and_then(|address| match address {
            SocketAddr::V4(address)
                if *address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0 =>
            {
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bound to {address}, not a 127.0.0.1 port"),
            )),
        });
    if let Err(error) = checked {
        bail!(
            "loading initial config: loading new config: http app module: start: listening on \
             fd/{fd}: {error}"
        );
    }
    let listener = ManuallyDrop::into_inner(listener);
    fcntl_setfd(&listener, FdFlags::CLOEXEC)?;
    listener.set_nonblocking(true)?;

    Ok(listener)
}

/// Accepts an existing config unless two of its sites share an address, as Caddy's adapter does,
/// and records it in `fake-validator-spawns.log`; tests that need any other rejection install a
/// validator scenario instead.
fn validate(config_path: &Utf8Path) -> Result<u8> {
    if state::fs::path_is_file(config_path)? {
        record_validation(config_path)?;
        let source = state::fs::read_to_string(config_path)?;
        if let Some(address) = GatewayConfig::parse(&source)?.ambiguous_site(&source)? {
            let _write_result = writeln!(
                io::stderr(),
                "Error: adapting config using caddyfile: ambiguous site definition: {address}"
            );
            return Ok(1);
        }
        return Ok(0);
    }
    // Caddy's message for a missing config file.
    let _write_result = writeln!(
        io::stderr(),
        "Error: reading config from file: open {config_path}: no such file or directory"
    );

    Ok(1)
}

async fn serve(
    config_path: &Utf8Path,
    settings: &FakeSettings,
    events: &EventLog,
    inherited: InheritedListeners,
) -> Result<Started> {
    if settings.gateway_listeners == GatewayListeners::Nothing {
        return Ok(Started::Serving);
    }
    let source = state::fs::read_to_string(config_path)?;
    let config = GatewayConfig::parse(&source)?;
    let plan = config.listener_plan()?;
    let admin = config
        .admin
        .ok_or_else(|| anyhow!("{config_path} has no `admin \"unix/<path>|0600\"` setting"))?;
    let runtime = Arc::new(Runtime {
        stop: Notify::new(),
        records: Records::beside(config_path)?,
        events: events.clone(),
        readiness_gate: Utf8PathBuf::from(format!("{config_path}.readiness-gate")),
        readiness_probed: Utf8PathBuf::from(format!("{config_path}.readiness-probed")),
        readiness_failure: Utf8PathBuf::from(format!("{config_path}.readiness-fail")),
        serves_tcp: settings.gateway_listeners == GatewayListeners::All,
        health_body: Mutex::new(None),
        served_dir: Mutex::new(None),
        inherited,
        listeners: Default::default(),
    });

    runtime
        .apply(plan, config.health_body, config.served_dir, &source)
        .await
        .map_err(|error| anyhow!("loading initial config: {error}"))?;
    // As with Caddy, `admin off` runs without an admin endpoint.
    if let Admin::Socket(admin_socket) = admin {
        let admin = UnixListener::bind(admin_socket.as_std_path())
            .with_context(|| format!("binding admin socket {admin_socket}"))?;
        state::fs::secure_sensitive_file(&admin_socket)?;
        tokio::spawn(runtime.clone().accept_admin(admin));
    }

    runtime.stop.notified().await;
    Ok(Started::Exited(0))
}

#[derive(Debug)]
enum Admin {
    Socket(Utf8PathBuf),
    Off,
}

/// The Caddyfile settings PV renders, read line by line.
#[derive(Debug, Default)]
struct GatewayConfig {
    admin: Option<Admin>,
    http_port: Option<u16>,
    https_port: Option<u16>,
    /// The descriptors in `bind fd/N` lines of the `http://` and `https://` sites.
    http_fd: Option<i32>,
    https_fd: Option<i32>,
    ca_certificate: Option<Utf8PathBuf>,
    ca_private_key: Option<Utf8PathBuf>,
    health_body: Option<String>,
    /// Where a worker looks for the markers of the folders it may serve.
    served_dir: Option<Utf8PathBuf>,
    /// The port of the first `http://host:port` site in the root config, like a worker's health
    /// site.
    site_port: Option<u16>,
    import_glob: Option<Utf8PathBuf>,
}

impl GatewayConfig {
    fn parse(source: &str) -> Result<Self> {
        let mut config = Self::default();
        let mut https_site = false;
        for line in source.lines().map(str::trim) {
            if line.starts_with("http://") {
                https_site = false;
            } else if line.starts_with("https://") {
                https_site = true;
            }
            if let Some(fd) = line.strip_prefix("bind fd/") {
                let fd = fd
                    .parse::<u16>()
                    .map(i32::from)
                    .with_context(|| format!("bind fd/{fd}"))?;
                let fd = Some(fd);
                if https_site {
                    config.https_fd = fd;
                } else {
                    config.http_fd = fd;
                }
            } else if let Some(path) =
                quoted_after(line, "admin \"unix/").and_then(|value| value.strip_suffix("|0600"))
            {
                config.admin = Some(Admin::Socket(Utf8PathBuf::from(path)));
            } else if line == "admin off" {
                config.admin = Some(Admin::Off);
            } else if let Some(port) = line.strip_prefix("http_port ") {
                config.http_port = Some(port.parse().with_context(|| format!("http_port {port}"))?);
            } else if let Some(port) = line.strip_prefix("https_port ") {
                config.https_port =
                    Some(port.parse().with_context(|| format!("https_port {port}"))?);
            } else if let Some(path) = quoted_after(line, "cert \"") {
                config.ca_certificate = Some(Utf8PathBuf::from(path));
            } else if let Some(path) = quoted_after(line, "key \"") {
                config.ca_private_key = Some(Utf8PathBuf::from(path));
            } else if let Some(body) = quoted_after(line, "respond /__pv/health \"") {
                config.health_body = Some(body.to_owned());
            } else if let Some(directory) = quoted_after(line, "root \"") {
                config.served_dir = Some(Utf8PathBuf::from(directory));
            } else if let Some(glob) = quoted_after(line, "import \"") {
                config.import_glob = Some(Utf8PathBuf::from(glob));
            } else if line.starts_with("http://")
                && config.site_port.is_none()
                && let Some(port) = first_http_site_port(line)
            {
                config.site_port = Some(port);
            }
        }

        Ok(config)
    }

    fn inherited_fds(&self) -> impl Iterator<Item = i32> {
        self.http_fd.into_iter().chain(self.https_fd)
    }

    /// The listeners this config asks for. Imported fragments are read now, as Caddy's adapter
    /// reads them on every load, so a worker whose root config is unchanged still moves to a
    /// fragment's new port.
    fn listener_plan(&self) -> Result<ListenerPlan> {
        let http = match (self.http_fd, self.http_port.or(self.site_port)) {
            (Some(fd), _) => Some(Address::Fd(fd)),
            (None, Some(port)) => Some(Address::Port(port)),
            (None, None) => self.first_imported_site_port()?.map(Address::Port),
        };
        let https_address = self
            .https_fd
            .map(Address::Fd)
            .or(self.https_port.map(Address::Port));
        let https = match (https_address, &self.ca_certificate, &self.ca_private_key) {
            (Some(address), Some(certificate), Some(private_key)) => Some(Site::Https {
                address,
                certificate: certificate.clone(),
                private_key: private_key.clone(),
            }),
            _ => None,
        };

        Ok([http.map(Site::Http), https])
    }

    /// The port of the first `http://host:port` site among the imported fragments, like a
    /// FrankenPHP worker whose root config only imports project sites.
    fn first_imported_site_port(&self) -> Result<Option<u16>> {
        Ok(self
            .imported_fragments()?
            .iter()
            .find_map(|fragment| first_http_site_port(fragment)))
    }

    /// The first site address that the root config `source` and its imported fragments define
    /// twice, which Caddy's adapter rejects as an ambiguous site definition.
    fn ambiguous_site(&self, source: &str) -> Result<Option<String>> {
        let fragments = self.imported_fragments()?;
        let mut addresses = HashSet::new();
        for content in iter::once(source).chain(fragments.iter().map(String::as_str)) {
            // Site blocks start unindented; the global options block is a bare `{`.
            let headers = content
                .lines()
                .filter(|line| !line.starts_with(char::is_whitespace) && line != &"{")
                .filter_map(|line| line.strip_suffix(" {"));
            for address in headers.flat_map(|header| header.split(", ")) {
                if !addresses.insert(address) {
                    return Ok(Some(address.to_owned()));
                }
            }
        }

        Ok(None)
    }

    /// The contents of the fragments the `import` glob matches, in file name order, as Caddy reads
    /// them on every adapt.
    fn imported_fragments(&self) -> Result<Vec<String>> {
        let Some(glob) = &self.import_glob else {
            return Ok(Vec::new());
        };
        let (Some(directory), Some((prefix, suffix))) = (
            glob.parent(),
            glob.file_name().and_then(|name| name.split_once('*')),
        ) else {
            return Ok(Vec::new());
        };
        if !state::fs::path_is_directory(directory)? {
            return Ok(Vec::new());
        }
        let mut fragments = state::fs::read_dir_paths(directory)?;
        fragments.sort();
        fragments
            .into_iter()
            .filter(|fragment| {
                fragment
                    .file_name()
                    .is_some_and(|name| name.starts_with(prefix) && name.ends_with(suffix))
            })
            .map(|fragment| Ok(state::fs::read_to_string(&fragment)?))
            .collect()
    }
}

/// Returns the text between `prefix` and the next double quote.
fn quoted_after<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(prefix)?;
    rest.split_once('"').map(|(value, _rest)| value)
}

fn first_http_site_port(fragment: &str) -> Option<u16> {
    fragment.split("http://").skip(1).find_map(|site| {
        let address = site
            .split(|character: char| character.is_whitespace() || character == ',')
            .next()?;
        address.rsplit_once(':')?.1.parse().ok()
    })
}

/// HTTP and HTTPS are switched in that order, once both can be served.
type ListenerPlan = [Option<Site>; 2];

/// Where a site listens: a loopback port, or a listener inherited at a descriptor number.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Address {
    Port(u16),
    Fd(i32),
}

#[derive(Debug, Eq, PartialEq)]
enum Site {
    Http(Address),
    Https {
        address: Address,
        certificate: Utf8PathBuf,
        private_key: Utf8PathBuf,
    },
}

struct Serving {
    site: Site,
    task: JoinHandle<()>,
}

/// Which listener a connection arrived on. As with Caddy, the admin API is only on the admin
/// socket, and sites are only on the HTTP and HTTPS ports.
#[derive(Clone, Copy, Debug)]
enum Endpoint {
    Admin,
    Service,
}

struct Runtime {
    stop: Notify,
    records: Records,
    events: EventLog,
    readiness_gate: Utf8PathBuf,
    readiness_probed: Utf8PathBuf,
    readiness_failure: Utf8PathBuf,
    /// `false` for [`GatewayListeners::AdminOnly`]: configs apply, but no TCP port opens.
    serves_tcp: bool,
    /// Served only when the config has a `respond /__pv/health` line, as with real Caddy.
    health_body: Mutex<Option<String>>,
    served_dir: Mutex<Option<Utf8PathBuf>>,
    inherited: InheritedListeners,
    /// Held while switching listeners, so loads apply one at a time.
    listeners: tokio::sync::Mutex<[Option<Serving>; 2]>,
}

impl Runtime {
    /// Serves the new config as Caddy does on a load: binds the new ports first, keeps listeners whose
    /// settings didn't change, and leaves everything as it was if a new port can't be bound.
    /// Inherited listeners are never closed, only the handles serving them. Returns Caddy's error
    /// message on failure.
    async fn apply(
        self: &Arc<Self>,
        plan: ListenerPlan,
        health_body: Option<String>,
        served_dir: Option<Utf8PathBuf>,
        source: &str,
    ) -> Result<(), String> {
        let mut listeners = self.listeners.lock().await;
        let mut changes = Vec::new();
        if self.serves_tcp {
            for (current, site) in listeners.iter_mut().zip(plan) {
                if current.as_ref().map(|serving| &serving.site) == site.as_ref() {
                    continue;
                }
                let next = if let Some(site) = site {
                    let (address, tls) = match &site {
                        Site::Http(address) => (*address, None),
                        Site::Https {
                            address,
                            certificate,
                            private_key,
                        } => {
                            let acceptor = tls_acceptor(certificate, private_key)
                                .map_err(|error| format!("loading config: {error:#}"))?;
                            (*address, Some(acceptor))
                        }
                    };
                    Some((site, self.listen(address)?, tls))
                } else {
                    None
                };
                changes.push((current, next));
            }
        }
        // Every bind succeeded. Wait for a removed socket to close before /load responds.
        *self
            .health_body
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = health_body;
        *self
            .served_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = served_dir;
        for (current, next) in changes {
            if let Some(serving) = current.take() {
                serving.task.abort();
                let _cancelled = serving.task.await;
            }
            *current = next.map(|(site, listener, tls)| Serving {
                site,
                task: tokio::spawn(self.clone().accept_site(listener, tls)),
            });
        }
        self.records
            .current(source)
            .map_err(|error| format!("pv-fake: recording the applied config: {error:#}"))
    }

    fn listen(&self, address: Address) -> Result<TcpListener, String> {
        match address {
            Address::Port(port) => bind(port),
            Address::Fd(fd) => self.inherited.listen(fd),
        }
    }

    async fn accept_site(self: Arc<Self>, listener: TcpListener, tls: Option<TlsAcceptor>) {
        loop {
            let Ok((stream, _address)) = listener.accept().await else {
                clock::poll(ACCEPT_RETRY_DELAY).await;
                continue;
            };
            let runtime = self.clone();
            if let Some(acceptor) = tls.clone() {
                tokio::spawn(async move {
                    if runtime
                        .records
                        .read_control()
                        .is_ok_and(|control| control.certificate_pending)
                    {
                        let _sent = certificate_pending_alert(stream).await;
                        return;
                    }
                    if let Ok(stream) = acceptor.accept(stream).await {
                        runtime
                            .serve_connection(TokioIo::new(stream), Endpoint::Service)
                            .await;
                    }
                });
            } else {
                if self
                    .records
                    .read_control()
                    .is_ok_and(|control| control.stop_service)
                {
                    return;
                }
                tokio::spawn(runtime.serve_connection(TokioIo::new(stream), Endpoint::Service));
            }
        }
    }

    async fn accept_admin(self: Arc<Self>, listener: UnixListener) {
        loop {
            let Ok((stream, _address)) = listener.accept().await else {
                clock::poll(ACCEPT_RETRY_DELAY).await;
                continue;
            };
            tokio::spawn(
                self.clone()
                    .serve_connection(TokioIo::new(stream), Endpoint::Admin),
            );
        }
    }

    /// Boxed to break the type cycle: a load starts listeners whose connections handle loads.
    fn serve_connection<I>(
        self: Arc<Self>,
        io: I,
        endpoint: Endpoint,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>
    where
        I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    {
        let service = service_fn(move |request| self.clone().handle(request, endpoint));
        Box::pin(async move {
            let _connection_result = http1::Builder::new().serve_connection(io, service).await;
        })
    }

    async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        endpoint: Endpoint,
    ) -> Result<Response<Full<Bytes>>, Infallible> {
        let (parts, body) = request.into_parts();
        let method = parts.method;
        let path = parts.uri.path();
        let result = self
            .route(endpoint, &method, path, body, &parts.headers)
            .await;

        Ok(result.unwrap_or_else(|error| {
            let message = format!("pv-fake: {method} {path}: {error:#}\n");
            let _write_result = io::stderr().write_all(message.as_bytes());
            response(
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("text/plain; charset=utf-8"),
                message,
            )
        }))
    }

    /// Reads the whole body before answering, even on routes that ignore it: closing a connection
    /// with unread request bytes resets it, and the client can lose the response, which Caddy's Go
    /// server takes care to avoid.
    async fn route(
        self: Arc<Self>,
        endpoint: Endpoint,
        method: &Method,
        path: &str,
        body: Incoming,
        headers: &HeaderMap,
    ) -> Result<Response<Full<Bytes>>> {
        let body = body.collect().await?.to_bytes();
        match (endpoint, method, path) {
            (Endpoint::Admin, &Method::GET, "/config/") => {
                self.records.request(method, path, 200, "")?;
                self.hold_readiness().await;
                Ok(response(StatusCode::OK, Some("application/json"), "{}\n"))
            }
            (Endpoint::Admin, &Method::POST, "/load") => {
                let forced = headers
                    .get(CACHE_CONTROL)
                    .is_some_and(|value| value == "must-revalidate");
                self.load(body, forced).await
            }
            (Endpoint::Admin, &Method::POST, "/stop") => {
                let stub = self.records.read_control()?.stop_status;
                let status = StatusCode::from_u16(stub.unwrap_or(200))?;
                self.records.request(method, path, status.as_u16(), "")?;
                if stub.is_none() {
                    self.stop.notify_one();
                }
                Ok(response(status, None, ""))
            }
            (Endpoint::Service, &Method::GET, "/__pv/health") => self.health(),
            (Endpoint::Service, _, _) if self.has_php_file(path, headers)? => {
                let control = self.records.read_control()?;
                let status = StatusCode::from_u16(control.php_status.unwrap_or(200))?;
                let body = String::from_utf8_lossy(&body);
                self.records.request(method, path, status.as_u16(), &body)?;
                if control.php_hangs {
                    std::future::pending::<()>().await;
                }
                Ok(response(status, None, ""))
            }
            _ => self
                .records
                .request(method, path, 404, "")
                .map(|()| response(StatusCode::NOT_FOUND, Some("text/plain; charset=utf-8"), "")),
        }
    }

    /// Whether a worker would run a PHP file for this request: it is for a `.test` host, and
    /// `X-Pv-Root` names a marked folder with the file, by its full path without `.` or `..`.
    fn has_php_file(&self, path: &str, headers: &HeaderMap) -> Result<bool> {
        let served_dir = self
            .served_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
        let (Some(served_dir), Some(host), Some(root)) =
            (served_dir, header("Host"), header("X-Pv-Root"))
        else {
            return Ok(false);
        };
        let marker = served_dir
            .join(root.trim_start_matches('/'))
            .join(".pv-served");
        Ok(host.ends_with(".test")
            && root.starts_with('/')
            && !root.split('/').any(|part| matches!(part, "." | ".."))
            && path.ends_with(".php")
            && state::fs::path_is_file(&marker)?
            && state::fs::path_is_file(&Utf8Path::new(root).join(&path[1..]))?)
    }

    fn health(&self) -> Result<Response<Full<Bytes>>> {
        let body = self
            .health_body
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (status, body) = match body {
            Some(body) => (StatusCode::OK, body),
            None => (StatusCode::NOT_FOUND, String::new()),
        };
        self.records
            .request(&Method::GET, "/__pv/health", status.as_u16(), "")?;

        Ok(response(status, Some("text/plain; charset=utf-8"), body))
    }

    /// Records the load, then finishes it in its own task: hyper drops a request's handler when
    /// the client disconnects, and Caddy still applies a load after its client stops waiting.
    async fn load(self: Arc<Self>, body: Bytes, forced: bool) -> Result<Response<Full<Bytes>>> {
        let source = String::from_utf8_lossy(&body).into_owned();
        // Caddy adapts the config, reading its imports, as soon as it arrives.
        let adapted = adapt(&source);
        let (status, apply) = self.records.take_load(adapted.is_ok(), forced)?;
        self.records
            .request(&Method::POST, "/load", status.as_u16(), &source)?;

        let body = match adapted {
            Err(error) => error_body(&format!("adapting config using caddyfile adapter: {error}")),
            Ok(_) if !status.is_success() => error_body(&format!(
                "pv-fake: fake-admin-control.json rejected this load with status {}",
                status.as_u16()
            )),
            Ok((config, plan)) => {
                let mut body = UNFORMATTED_WARNING.to_owned();
                // Caddy has already sent its adapter warnings with a 200 when applying fails.
                let load = async move {
                    self.apply(plan, config.health_body, config.served_dir, &source)
                        .await
                };
                if apply && let Err(error) = tokio::spawn(load).await? {
                    body.push_str(&error_body(&error));
                }
                body
            }
        };
        Ok(response(status, Some("application/json"), body))
    }

    /// Test controls next to the runtime config: `.readiness-fail` makes the runtime exit during
    /// readiness, and `.readiness-gate` holds readiness until the test removes it.
    async fn hold_readiness(&self) {
        if state::fs::path_entry_exists(&self.readiness_failure).unwrap_or(false) {
            let _record_result = self.events.record(EventKind::Exit { code: 1 });
            std::process::exit(1);
        }
        if state::fs::path_entry_exists(&self.readiness_gate).unwrap_or(false) {
            let _probe_result = write_fixture(&self.readiness_probed, "probed\n");
            while state::fs::path_entry_exists(&self.readiness_gate).unwrap_or(false) {
                clock::poll(GATE_POLL_INTERVAL).await;
            }
        }
    }
}

fn adapt(source: &str) -> Result<(GatewayConfig, ListenerPlan), String> {
    let config = GatewayConfig::parse(source).map_err(|error| format!("{error:#}"))?;
    if let Some(address) = config
        .ambiguous_site(source)
        .map_err(|error| format!("{error:#}"))?
    {
        return Err(format!("ambiguous site definition: {address}"));
    }
    let plan = config
        .listener_plan()
        .map_err(|error| format!("{error:#}"))?;

    Ok((config, plan))
}

/// Binds a TCP port without awaiting, so a failed bind leaves nothing half switched. Errors read
/// like Caddy's.
fn bind(port: u16) -> Result<TcpListener, String> {
    let listening = || -> io::Result<TcpListener> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        TcpListener::from_std(listener)
    };

    listening().map_err(|error| {
        let reason = match error.kind() {
            io::ErrorKind::AddrInUse => "address already in use".to_owned(),
            _ => error.to_string(),
        };
        format!(
            "loading config: loading new config: http app module: start: listening on \
             127.0.0.1:{port}: listen tcp 127.0.0.1:{port}: bind: {reason}"
        )
    })
}

/// Caddy's admin API error body.
fn error_body(message: &str) -> String {
    let mut body = json!({ "error": message }).to_string();
    body.push('\n');

    body
}

/// Issue each SNI leaf with PV's intermediate and send the same chain as Caddy.
fn tls_acceptor(certificate: &Utf8Path, private_key: &Utf8Path) -> Result<TlsAcceptor> {
    let certificate_pem = state::fs::read_to_string(certificate)?;
    let private_key_pem = state::fs::read_to_string(private_key)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth();
    let resolver = LeafIssuer {
        intermediate: CertificateDer::from_pem_slice(certificate_pem.as_bytes())?,
        certificate_authority: Issuer::from_ca_cert_pem(
            &certificate_pem,
            KeyPair::from_pem(&private_key_pem)?,
        )?,
        provider,
        leaves: Mutex::new(HashMap::new()),
    };

    Ok(TlsAcceptor::from(Arc::new(
        config.with_cert_resolver(Arc::new(resolver)),
    )))
}

/// Read the ClientHello record before closing so the client sees the alert instead of a reset.
async fn certificate_pending_alert(mut stream: TcpStream) -> io::Result<()> {
    let mut header = [0; 5];
    stream.read_exact(&mut header).await?;
    let length = u16::from_be_bytes([header[3], header[4]]);
    tokio::io::copy(
        &mut (&mut stream).take(length.into()),
        &mut tokio::io::sink(),
    )
    .await?;
    // TLS alert record, TLS 1.2 legacy version, two bytes: fatal, internal_error.
    stream.write_all(&[21, 3, 3, 0, 2, 2, 80]).await
}

struct LeafIssuer {
    intermediate: CertificateDer<'static>,
    certificate_authority: Issuer<'static, KeyPair>,
    provider: Arc<CryptoProvider>,
    leaves: Mutex<HashMap<String, Arc<CertifiedKey>>>,
}

impl fmt::Debug for LeafIssuer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("LeafIssuer").finish_non_exhaustive()
    }
}

impl LeafIssuer {
    fn issue(&self, hostname: &str) -> Result<CertifiedKey> {
        let mut params = CertificateParams::new(vec![hostname.to_owned()])?;
        // Caddy's leaves carry only the SAN; the subject is empty.
        params.distinguished_name = DistinguishedName::new();
        let key = KeyPair::generate()?;
        let leaf = params.signed_by(&key, &self.certificate_authority)?;
        let signing_key = self
            .provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                key.serialize_der(),
            )))?;

        Ok(CertifiedKey::new(
            vec![leaf.der().clone(), self.intermediate.clone()],
            signing_key,
        ))
    }
}

impl ResolvesServerCert for LeafIssuer {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let hostname = client_hello.server_name()?.to_owned();
        let mut leaves = self.leaves.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(leaf) = leaves.get(&hostname) {
            return Some(leaf.clone());
        }
        let leaf = Arc::new(self.issue(&hostname).ok()?);
        leaves.insert(hostname, leaf.clone());

        Some(leaf)
    }
}
