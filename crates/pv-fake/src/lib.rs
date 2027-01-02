//! Native fake runtimes for PV's daemon tests.
//!
//! Tests put `pv-fake` at a runtime's executable path with [`install`]. The fake reads its
//! [`Scenario`] from `<executable>.pv-fake.json`, appends [`Event`]s to
//! `<executable>.pv-fake.events.jsonl`, and exits when the test process that installed it dies.

use std::io::{self, Write};
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::time::Duration;

use bytes::Bytes;
use camino::{Utf8Path, Utf8PathBuf};
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::{Response, StatusCode};
use platform::clock::{self, real};
use rustix::process::{Pid, kill_process};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};

mod events;
mod fake;
pub mod file_events;
mod gateway;
mod install;
mod lifeline;
mod mailpit;
mod mysql;
mod port;
mod postgres;
mod redis;
mod rustfs;
mod tcp_holder;

pub use events::{Event, EventKind};
pub use gateway::{GatewayRequest, gateway_requests, write_gateway_control};
pub use install::{
    InstalledFake, acme_project, binary, example_binary, install, install_monitor, install_with,
    install_with_settings, laravel_project, lifeline_fd, register_worktree, seed_local_ca,
    write_fixture,
};
pub use lifeline::Lifeline;
pub use port::{port, ports, seed_dns_port, seed_resource_port};
pub use rustix::process::Signal;
pub use tcp_holder::{TcpHolder, TcpHolderConfig};

/// Return the fixture result after cleanup, keeping both errors if both failed.
pub fn propagate_after_cleanup<T>(
    result: anyhow::Result<T>,
    cleanup: anyhow::Result<()>,
) -> anyhow::Result<T> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("fixture cleanup also failed: {cleanup:#}")))
        }
    }
}

/// A direct child of a test. Kill and reap it even when the test returns early.
pub struct ChildGuard(pub Child);

impl ChildGuard {
    #[expect(
        clippy::disallowed_methods,
        reason = "the guard owns this test child until it is reaped"
    )]
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        command.spawn().map(Self)
    }

    pub fn signal(&mut self, signal: Signal) -> anyhow::Result<()> {
        // The PID can be reused as soon as this child is reaped.
        anyhow::ensure!(self.0.try_wait()?.is_none(), "child already exited");
        kill_process(Pid::from_child(&self.0), signal)?;
        Ok(())
    }

    pub fn wait_for_exit(&mut self, timeout: Duration) -> anyhow::Result<ExitStatus> {
        let deadline = real::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            anyhow::ensure!(
                real::now() < deadline,
                "child {} did not exit in {timeout:?}",
                self.0.id()
            );
            clock::poll_blocking(Duration::from_millis(10));
        }
    }

    /// Check for exit before reading events so we still see the child's final write.
    pub fn wait_for_event<T>(
        &mut self,
        fake: &InstalledFake,
        mut find: impl FnMut(&EventKind) -> Option<T>,
    ) -> anyhow::Result<T> {
        let deadline = real::now() + Duration::from_secs(5);
        loop {
            let status = self.0.try_wait()?;
            let events = fake.events()?;
            if let Some(found) = events.iter().find_map(|event| find(&event.kind)) {
                return Ok(found);
            }
            anyhow::ensure!(
                status.is_none() && real::now() < deadline,
                "fake {} did not record the expected event; status {status:?}, events {events:?}",
                fake.executable()
            );
            clock::poll_blocking(Duration::from_millis(10));
        }
    }

    fn stop(&mut self) -> io::Result<()> {
        if self.0.try_wait()?.is_none() {
            self.0.kill()?;
            self.0.wait()?;
        }
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            let _write_result = writeln!(
                io::stderr(),
                "child {} cleanup failed: {error}",
                self.0.id()
            );
            let _kill_result = self.0.kill();
            let _wait_result = self.0.wait();
        }
    }
}

/// The argument a fake starts its descendant with, followed by the descendant's parent pipe.
const DESCENDANT_FLAG: &str = "--pv-fake-descendant";

/// Identifies this pv-fake build; see `build.rs`.
const BUILD_ID: &str = env!("PV_FAKE_BUILD_ID");

const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Accepts a service listener's next connection. A failed accept, such as `EMFILE` under load, is
/// retried after a short delay, so the listener keeps serving.
async fn accept(listener: &TcpListener) -> TcpStream {
    loop {
        if let Ok((stream, _address)) = listener.accept().await {
            return stream;
        }
        clock::poll(ACCEPT_RETRY_DELAY).await;
    }
}

fn response<B: From<Bytes>>(
    status: StatusCode,
    content_type: Option<&'static str>,
    body: impl Into<Bytes>,
) -> Response<B> {
    let mut response = Response::new(B::from(body.into()));
    *response.status_mut() = status;
    if let Some(content_type) = content_type {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    }
    response
}

/// A scenario file: the scenario plus the pv-fake build that wrote it.
#[derive(Deserialize, Serialize)]
struct ScenarioFile<S> {
    build_id: String,
    #[serde(flatten)]
    scenario: S,
}

/// How an installed fake behaves.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Scenario {
    pub persona: Persona,
    /// Descriptor number of the inherited lifeline pipe read end, if the installer has one.
    pub lifeline_fd: Option<i32>,
    pub settings: FakeSettings,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum MailpitAfterResponse {
    #[default]
    Serve,
    Unavailable,
    Exit,
}

/// Behavior a test chooses on top of its persona. The default is the recorded behavior.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FakeSettings {
    /// Pauses the fake before starting its persona, including before it binds any ports.
    pub start_hold_until: Option<Utf8PathBuf>,
    /// Which listeners a Gateway persona's `run` opens.
    pub gateway_listeners: GatewayListeners,
    /// Pauses a Gateway persona's `validate` before it checks the config.
    pub validate_hold_until: Option<Utf8PathBuf>,
    /// Makes a Gateway persona's `validate` exit with this code instead of checking the config.
    pub validate_exit_code: Option<u8>,
    /// Makes a Gateway persona exit when asked to start serving.
    pub run_exit_code: Option<u8>,
    /// Starts one child process in the fake's process group, as runtimes start workers. It exits
    /// when the fake does.
    pub descendant: bool,
    /// Makes the descendant hold this much resident memory, so its exit takes long enough to
    /// overlap a stop that starts once the fake itself has exited.
    pub descendant_resident_mib: u32,
    /// Changes how Mailpit behaves after its first dashboard probe.
    pub mailpit_after_response: MailpitAfterResponse,
    /// Makes a `rustfs` persona expect a different secret key than the one it was started with,
    /// so every signed request fails with `SignatureDoesNotMatch`, as a real key mismatch does.
    pub rustfs_reject_credentials: bool,
    /// Responds to the first bucket creation with 503 even though /health succeeded.
    pub rustfs_reject_first_create: bool,
    /// Rejects queries against PostgreSQL's pg_file_settings view.
    pub postgres_reject_file_settings_lookup: bool,
    /// Simulates PostgreSQL stalling during fast shutdown.
    pub postgres_ignore_sigint: bool,
    /// Simulates PostgreSQL stalling during immediate shutdown.
    pub postgres_ignore_sigquit: bool,
    /// Starts one child in a process group of its own, as PostgreSQL's backends are. Like one in the
    /// middle of a query, it outlives a killed fake and ignores every signal but SIGKILL.
    pub postgres_busy_backend: bool,
    /// Socket options and address for the TCP holder persona.
    pub tcp_holder: Option<TcpHolderConfig>,
}

/// The listeners a Gateway persona opens, for tests of runtimes that never become ready.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayListeners {
    /// HTTP, HTTPS and the admin socket, as configured.
    #[default]
    All,
    /// Only the admin socket; loads are accepted, but no HTTP or HTTPS port ever opens.
    AdminOnly,
    /// Nothing: the process stays alive without serving.
    Nothing,
}

/// The runtime a fake emulates.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Persona {
    /// Stays alive until SIGTERM or SIGINT, then exits 0.
    LongRunning,
    /// Binds a socket with [`TcpHolderConfig`] and records readiness after binding.
    TcpHolder,
    /// Caddy's `validate` and `run`: HTTP, HTTPS, the admin socket, and PV's health route.
    Caddy,
    /// FrankenPHP embeds Caddy, so this behaves like [`Persona::Caddy`].
    #[serde(rename = "frankenphp")]
    FrankenPhp,
    /// `redis-server <config>`: the RESP replies PV's readiness check needs.
    RedisServer,
    /// Mailpit's real command line: the SMTP greeting and the dashboard routes.
    Mailpit,
    /// `rustfs --address <address> --console-address <address> <data dir>`: `/health` and the S3
    /// operations PV uses, signed with the keys from the environment.
    Rustfs,
    /// `initdb -D <dir> --username <name> --pwfile <file> ...`: the data directory files PV and
    /// the `postgres` persona read.
    Initdb,
    /// `postgres -D <dir> -c data_directory=<dir> -c listen_addresses=<host> -c port=<port> ...`:
    /// SCRAM-SHA-256 sign-in as the role `initdb` created, the queries PV's SQL client sends,
    /// and PostgreSQL's shutdown signals.
    Postgres,
    /// `mysqld --initialize-insecure ...` and `mysqld ... --init-file <path>`: the system
    /// databases, a TCP port that accepts connections, and SIGINT ignored as MySQL does. It
    /// speaks no MySQL protocol.
    Mysqld,
}

/// Entry point shared by the `pv-fake` binary and the daemon's `pv-fake` example.
pub fn main() -> ExitCode {
    match fake::run() {
        Ok(code) => code,
        Err(error) => {
            let _write_result = writeln!(io::stderr(), "pv-fake: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn scenario_path(executable: &Utf8Path) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("{executable}.pv-fake.json"))
}

fn events_path(executable: &Utf8Path) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("{executable}.pv-fake.events.jsonl"))
}
