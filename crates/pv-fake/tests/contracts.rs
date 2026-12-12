//! Contract tests that run the `pv-fake` binary directly, without the daemon supervisor.
#![cfg(test)]
#![cfg(unix)]

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use command_fds::{CommandFdExt, FdMapping};
use platform::clock::{self, real};
use pv_fake::{EventKind, FakeSettings, InstalledFake, Persona, Scenario};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;

#[expect(
    clippy::disallowed_types,
    reason = "contract tests run the pv-fake binary directly, without the daemon supervisor"
)]
type FakeCommand = std::process::Command;

/// Kills and reaps the fake when a test returns before it exits.
struct FakeProcess(Child);

impl Drop for FakeProcess {
    fn drop(&mut self) {
        let _kill_result = self.0.kill();
        let _wait_result = self.0.wait();
    }
}

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[test]
fn long_running_fake_records_its_lifecycle_and_exits_cleanly_on_sigterm() -> Result<()> {
    let tempdir = tempdir()?;
    let fake = install_long_running(tempdir.path(), "mysqld", None)?;
    let mut child = spawn(&fake, true)?;
    let lifeline_armed = wait_for_start(&fake, &mut child)?;
    signal(&child, Signal::TERM)?;
    let status = wait_for_exit(&mut child)?;

    assert!(!lifeline_armed);
    assert_eq!(status.code(), Some(0));
    assert!(matches!(
        fake.events()?.first().map(|event| &event.kind),
        Some(EventKind::Started {
            persona: Persona::LongRunning,
            argv,
            lifeline_armed: false,
            ..
        }) if argv == &[fake.executable().to_string()]
    ));
    assert_eq!(event_names(&fake)?, ["started", "signal SIGTERM", "exit 0"]);

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn installed_fake_reports_its_install_path_as_its_process_identity() -> Result<()> {
    let tempdir = tempdir()?;
    let fake = install_long_running(tempdir.path(), "caddy", None)?;
    let mut child = spawn(&fake, true)?;
    wait_for_start(&fake, &mut child)?;
    let identity = platform::inspect_process_identity(child.0.id())?;
    signal(&child, Signal::TERM)?;
    wait_for_exit(&mut child)?;

    let identity = identity.ok_or_else(|| anyhow!("fake process identity was unavailable"))?;
    assert_eq!(identity.executable.as_path(), fake.executable());
    assert_eq!(identity.argument_zero, fake.executable().as_str());

    Ok(())
}

#[test]
fn closing_the_lifeline_kills_a_fake_that_leads_its_process_group() -> Result<()> {
    let tempdir = tempdir()?;
    let (read, write) = lifeline_pipe()?;
    let fake = install_long_running(tempdir.path(), "frankenphp", Some(read.as_raw_fd()))?;
    let mut child = spawn(&fake, true)?;
    let lifeline_armed = wait_for_start(&fake, &mut child)?;
    drop(write);
    let status = wait_for_exit(&mut child)?;

    assert!(lifeline_armed);
    assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
    assert_eq!(event_names(&fake)?, ["started", "lifeline_fired"]);

    Ok(())
}

#[test]
fn closing_the_lifeline_kills_only_a_fake_that_shares_the_test_process_group() -> Result<()> {
    let tempdir = tempdir()?;
    let (read, write) = lifeline_pipe()?;
    let fake = install_long_running(tempdir.path(), "mailpit", Some(read.as_raw_fd()))?;
    // Without its own group, the fake shares this test's group. If it signaled that group, the
    // test process would die with it.
    let mut child = spawn(&fake, false)?;
    let lifeline_armed = wait_for_start(&fake, &mut child)?;
    drop(write);
    let status = wait_for_exit(&mut child)?;

    assert!(lifeline_armed);
    assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
    assert_eq!(event_names(&fake)?, ["started", "lifeline_fired"]);

    Ok(())
}

#[test]
fn descriptor_that_is_not_a_pipe_leaves_the_lifeline_unarmed() -> Result<()> {
    let tempdir = tempdir()?;
    // The fake's stdin is /dev/null, not a pipe.
    let fake = install_long_running(tempdir.path(), "redis-server", Some(0))?;
    let mut child = spawn(&fake, true)?;
    let lifeline_armed = wait_for_start(&fake, &mut child)?;
    signal(&child, Signal::TERM)?;
    let status = wait_for_exit(&mut child)?;

    assert!(!lifeline_armed);
    assert_eq!(status.code(), Some(0));

    Ok(())
}

#[test]
fn fake_from_another_build_refuses_to_start() -> Result<()> {
    let tempdir = tempdir()?;
    let fake = install_long_running(tempdir.path(), "caddy", None)?;
    let scenario_path = Utf8PathBuf::from(format!("{}.pv-fake.json", fake.executable()));
    // What a newer pv-fake library leaves for a stale binary, e.g. after `--test` skipped examples.
    state::fs::write_sensitive_file(
        &scenario_path,
        r#"{"build_id":"newer-build","persona":"long_running","lifeline_fd":null}"#,
    )?;
    let output = FakeCommand::new(fake.executable())
        .stdin(Stdio::null())
        .output()?;

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr)?,
        format!(
            "pv-fake: {} is an older pv-fake build than the one that installed it; rebuild the \
             daemon's examples (`cargo nextest run -p daemon` without `--test`, or `cargo build -p \
             daemon --examples`)\n",
            fake.executable()
        )
    );

    Ok(())
}

#[test]
fn gateway_controls_reject_unknown_keys_and_malformed_files() -> Result<()> {
    let tempdir = tempdir()?;
    let [port] = pv_fake::ports()?;
    let gateway = GatewayFake::start(tempdir.path(), port)?;

    let unknown =
        pv_fake::write_gateway_control(&gateway.config_path, json!({"load_status": [422]}));
    state::fs::write_sensitive_file(
        &gateway
            .config_path
            .with_file_name("fake-admin-control.json"),
        "{\"load_statuses\": [422",
    )?;
    let (status, body) = gateway.admin("POST", "/load", "")?;

    let unknown = unknown.err().map(|error| format!("{error:#}"));
    assert!(
        unknown
            .as_deref()
            .is_some_and(|error| error.contains("unknown field `load_status`")),
        "{unknown:?}"
    );
    assert_eq!(status, 500);
    assert!(
        body.starts_with("pv-fake: POST /load: parsing ")
            && body.contains("fake-admin-control.json: EOF while parsing"),
        "{body}"
    );

    Ok(())
}

#[test]
fn gateway_fake_serves_an_inherited_listener_and_keeps_it_through_loads() -> Result<()> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let [port] = pv_fake::ports()?;
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let admin_socket = root.join("admin.sock");
    let config = |health: &str| {
        format!(
            "{{\n    admin \"unix/{admin_socket}|0600\"\n}}\n\nhttp://pv-gateway.localhost {{\n    \
             bind fd/3\n    respond /__pv/health \"{health}\" 200\n}}\n"
        )
    };
    let (fake, mut process) = spawn_gateway_command(
        root,
        "run",
        &config("started"),
        FakeSettings::default(),
        vec![FdMapping {
            parent_fd: listener.into(),
            child_fd: 3,
        }],
    )?;
    if let Err(error) = wait_until(|| Ok(UnixStream::connect(&admin_socket).is_ok())) {
        let stderr = state::fs::read_to_string(&root.join("caddy.stderr")).unwrap_or_default();
        bail!(
            "the Gateway fake didn't start ({error}); exit status {:?}; events {:?}; stderr:\n{stderr}",
            process.0.try_wait()?,
            fake.events()?
        );
    }

    let started = http_get(port, "/__pv/health")?;
    let first_load = exchange(
        UnixStream::connect(&admin_socket)?,
        "POST",
        "/load",
        &config("first load"),
    )?;
    let after_first_load = http_get(port, "/__pv/health")?;
    let second_load = exchange(
        UnixStream::connect(&admin_socket)?,
        "POST",
        "/load",
        &config("second load"),
    )?;
    let after_second_load = http_get(port, "/__pv/health")?;

    assert_eq!(started, (200, "started".to_owned()));
    assert_eq!(first_load.0, 200);
    assert_eq!(after_first_load, (200, "first load".to_owned()));
    assert_eq!(second_load.0, 200);
    assert_eq!(after_second_load, (200, "second load".to_owned()));
    // Descriptors the test process hands every child, as on a CI runner, may come along too.
    assert!(matches!(
        fake.events()?.first().map(|event| &event.kind),
        Some(EventKind::Started { inherited_sockets, .. }) if inherited_sockets.contains(&3)
    ));

    Ok(())
}

#[test]
fn gateway_fake_refuses_a_descriptor_that_is_not_a_listener() -> Result<()> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let config = format!(
        "{{\n    admin \"unix/{}|0600\"\n}}\n\nhttp://pv-gateway.localhost {{\n    bind fd/3\n}}\n",
        root.join("admin.sock")
    );
    let not_a_listener = state::fs::open_append_file(&root.join("not-a-listener"))?;
    let (_fake, mut process) = spawn_gateway_command(
        root,
        "run",
        &config,
        FakeSettings::default(),
        vec![FdMapping {
            parent_fd: not_a_listener.into(),
            child_fd: 3,
        }],
    )?;
    let status = wait_for_exit(&mut process)?;
    let stderr = state::fs::read_to_string(&root.join("caddy.stderr"))?;

    assert_eq!(status.code(), Some(1));
    assert!(
        stderr.starts_with(
            "pv-fake: loading initial config: loading new config: http app module: start: \
             listening on fd/3: "
        ),
        "{stderr}"
    );

    Ok(())
}

#[test]
fn descendant_joins_the_process_group_and_exits_with_its_parent() -> Result<()> {
    let tempdir = tempdir()?;
    let fake = pv_fake::install_with(
        Utf8Path::new(env!("CARGO_BIN_EXE_pv-fake")),
        &tempdir.path().join("bin/frankenphp"),
        &Scenario {
            persona: Persona::LongRunning,
            lifeline_fd: None,
            settings: FakeSettings {
                descendant: true,
                ..FakeSettings::default()
            },
        },
    )?;
    let mut parent = spawn(&fake, true)?;

    let descendant = wait_for_event(&fake, |kind| match kind {
        EventKind::DescendantSpawned { descendant_pid } => Some(*descendant_pid),
        _ => None,
    })?;
    let descendant_pid =
        Pid::from_raw(descendant).ok_or_else(|| anyhow!("invalid descendant pid {descendant}"))?;
    let descendant_group = rustix::process::getpgid(Some(descendant_pid))?;
    signal(&parent, Signal::TERM)?;
    wait_for_exit(&mut parent)?;
    let descendant_exited =
        wait_until(|| Ok(rustix::process::test_kill_process(descendant_pid).is_err()));

    assert_eq!(
        u32::try_from(descendant_group.as_raw_nonzero().get())?,
        parent.0.id()
    );
    descendant_exited?;
    assert!(
        fake.events()?
            .iter()
            .any(|event| { event.pid == descendant && event.kind == EventKind::ParentExited })
    );

    Ok(())
}

#[test]
fn fake_whose_lifeline_closed_before_it_started_exits_at_once() -> Result<()> {
    let tempdir = tempdir()?;
    let (read, write) = lifeline_pipe()?;
    let fake = install_long_running(tempdir.path(), "redis-server", Some(read.as_raw_fd()))?;
    // The installing test is already gone by the time the fake starts.
    drop(write);
    let mut child = spawn(&fake, true)?;
    let status = wait_for_exit(&mut child)?;

    // The watcher can fire before or after `started` is recorded.
    assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
    assert!(
        event_names(&fake)?
            .iter()
            .any(|name| name == "lifeline_fired")
    );

    Ok(())
}

#[test]
fn redis_fake_accepts_the_readiness_handshake_and_exits_on_sigterm() -> Result<()> {
    let tempdir = tempdir()?;
    let [port] = pv_fake::ports()?;
    let data_dir = tempdir.path().join("data");
    state::fs::ensure_user_dir(&data_dir)?;
    let (fake, mut process) = spawn_redis(tempdir.path(), port, &data_dir)?;
    let mut stream = connect_with_retry(port)?;

    // The `redis` crate pipelines its connection handshake and waits for both replies; PV's
    // readiness check sends PING only after that.
    let handshake = redis_exchange(
        &mut stream,
        &[
            &["CLIENT", "SETINFO", "LIB-NAME", "redis-rs"],
            &["CLIENT", "SETINFO", "LIB-VER", "1.2.2"],
        ],
        "+OK\r\n+OK\r\n",
    )?;
    let pong = redis_exchange(&mut stream, &[&["PING"]], "+PONG\r\n")?;
    signal(&process, Signal::TERM)?;
    let status = wait_for_exit(&mut process)?;

    assert_eq!(handshake, "+OK\r\n+OK\r\n");
    assert_eq!(pong, "+PONG\r\n");
    assert_eq!(status.code(), Some(0));
    assert_eq!(event_names(&fake)?, ["started", "signal SIGTERM", "exit 0"]);

    Ok(())
}

#[test]
fn redis_fake_rejects_a_missing_data_dir() -> Result<()> {
    let tempdir = tempdir()?;
    let [port] = pv_fake::ports()?;
    let data_dir = tempdir.path().join("missing");
    let (_fake, mut process) = spawn_redis(tempdir.path(), port, &data_dir)?;

    let status = wait_for_exit(&mut process)?;

    assert!(!status.success());

    Ok(())
}

#[test]
fn mailpit_fake_binds_smtp_and_serves_the_dashboard() -> Result<()> {
    let tempdir = tempdir()?;
    let [smtp_port, dashboard_port] = pv_fake::ports()?;
    state::fs::ensure_user_dir(&tempdir.path().join("data"))?;
    let (fake, mut process) = spawn_service(
        tempdir.path(),
        "mailpit",
        Persona::Mailpit,
        FakeSettings::default(),
        &mailpit_arguments(
            smtp_port,
            dashboard_port,
            &tempdir.path().join("data/mailpit.db"),
        ),
        &[],
    )?;

    connect_with_retry(smtp_port)?;
    connect_with_retry(dashboard_port)?;
    let (dashboard_status, _) = http_get(dashboard_port, "/")?;
    signal(&process, Signal::INT)?;
    let status = wait_for_exit(&mut process)?;

    assert_eq!(dashboard_status, 200);
    assert_eq!(status.code(), Some(0));
    assert_eq!(event_names(&fake)?, ["started", "signal SIGINT", "exit 0"]);

    Ok(())
}

#[test]
fn mailpit_fake_rejects_a_missing_database_directory_and_a_busy_port() -> Result<()> {
    let tempdir = tempdir()?;
    let busy = TcpListener::bind(("127.0.0.1", 0))?;
    let busy_port = busy.local_addr()?.port();
    let [smtp_port, dashboard_port] = pv_fake::ports()?;
    let missing_database = tempdir.path().join("missing/mailpit.db");
    let database = tempdir.path().join("mailpit.db");
    let runs = [
        mailpit_arguments(smtp_port, dashboard_port, &missing_database),
        mailpit_arguments(busy_port, dashboard_port, &database),
    ];

    for (index, arguments) in runs.iter().enumerate() {
        let root = tempdir.path().join(index.to_string());
        let (_fake, mut process) = spawn_service(
            &root,
            "mailpit",
            Persona::Mailpit,
            FakeSettings::default(),
            arguments,
            &[],
        )?;
        assert!(!wait_for_exit(&mut process)?.success(), "{arguments:?}");
    }

    Ok(())
}

#[test]
fn rustfs_fake_reports_health_only_on_the_api_port() -> Result<()> {
    let tempdir = tempdir()?;
    let [api_port, console_port] = pv_fake::ports()?;
    let (fake, mut process) = spawn_service(
        tempdir.path(),
        "rustfs",
        Persona::Rustfs,
        FakeSettings::default(),
        &[
            "--address".to_owned(),
            format!("127.0.0.1:{api_port}"),
            "--console-address".to_owned(),
            format!("127.0.0.1:{console_port}"),
            tempdir.path().join("data").to_string(),
        ],
        &[
            ("RUSTFS_ACCESS_KEY", "pv-rustfs"),
            ("RUSTFS_SECRET_KEY", "test-secret-key"),
        ],
    )?;

    connect_with_retry(api_port)?;
    connect_with_retry(console_port)?;
    let (api_status, _) = http_get(api_port, "/health")?;
    let (console_status, _) = http_get(console_port, "/health")?;
    signal(&process, Signal::TERM)?;
    let status = wait_for_exit(&mut process)?;

    // Only the API port reports health, so a runtime started with the addresses swapped never
    // becomes ready.
    assert_eq!(api_status, 200);
    assert!(!(200..300).contains(&console_status));
    assert_eq!(status.code(), Some(0));
    assert_eq!(event_names(&fake)?, ["started", "signal SIGTERM", "exit 0"]);

    Ok(())
}

/// The files PV relies on are checked against real PostgreSQL by the daemon's runtime contracts,
/// which run `initdb` through PV's adapter.
#[test]
fn initdb_fake_initializes_a_data_directory_once() -> Result<()> {
    let tempdir = tempdir()?;
    let data_dir = tempdir.path().join("data");
    let empty_dir = tempdir.path().join("empty");
    state::fs::ensure_user_dir(&empty_dir)?;

    let codes = [&data_dir, &empty_dir, &data_dir]
        .into_iter()
        .map(|data_dir| run_initdb(tempdir.path(), data_dir))
        .collect::<Result<Vec<_>>>()?;

    assert_eq!(codes, [Some(0), Some(0), Some(1)]);
    assert!(state::fs::path_is_file(&data_dir.join("PG_VERSION"))?);
    assert_eq!(
        state::fs::read_to_string(&data_dir.join("initdb.password"))?,
        "password"
    );

    Ok(())
}

/// PV must use fast shutdown when a client is still connected.
#[test]
fn postgres_fake_keeps_open_clients_connected_through_sigterm_and_closes_them_on_sigint()
-> Result<()> {
    let tempdir = tempdir()?;
    let data_dir = tempdir.path().join("data");
    run_initdb(tempdir.path(), &data_dir)?;

    let (terminated_fake, mut terminated, mut client) =
        start_postgres_with_client(&tempdir.path().join("sigterm"), &data_dir)?;
    signal(&terminated, Signal::TERM)?;
    client.set_read_timeout(Some(Duration::from_millis(300)))?;
    let still_connected = client
        .read_to_end(&mut Vec::new())
        .is_err_and(|error| matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut));
    let waited_for_client = terminated.0.try_wait()?.is_none();
    drop(client);
    let terminated_status = wait_for_exit(&mut terminated)?;

    let (interrupted_fake, mut interrupted, mut client) =
        start_postgres_with_client(&tempdir.path().join("sigint"), &data_dir)?;
    signal(&interrupted, Signal::INT)?;
    client.set_read_timeout(Some(WAIT_TIMEOUT))?;
    let ended = client.read_to_end(&mut Vec::new()).is_ok();
    let interrupted_status = wait_for_exit(&mut interrupted)?;

    assert!(still_connected && waited_for_client);
    assert_eq!(terminated_status.code(), Some(0));
    assert_eq!(
        event_names(&terminated_fake)?,
        ["started", "tcp_ready", "signal SIGTERM", "exit 0"]
    );
    assert!(ended);
    assert_eq!(interrupted_status.code(), Some(0));
    assert_eq!(
        event_names(&interrupted_fake)?,
        ["started", "tcp_ready", "signal SIGINT", "exit 0"]
    );

    Ok(())
}

/// The system databases PV relies on are checked against real MySQL by the daemon's runtime
/// contracts, which initialize through PV's adapter.
#[test]
fn mysqld_fake_initializes_a_data_directory_once() -> Result<()> {
    let tempdir = tempdir()?;
    let data_dir = tempdir.path().join("data");
    let empty_dir = tempdir.path().join("empty");
    state::fs::ensure_user_dir(&empty_dir)?;

    let codes = [&data_dir, &empty_dir, &data_dir]
        .into_iter()
        .map(|data_dir| run_mysqld_initialize(tempdir.path(), data_dir))
        .collect::<Result<Vec<_>>>()?;
    // mysqld refuses --no-defaults anywhere but first.
    let misordered = tempdir.path().join("misordered");
    let (_fake, mut process) = spawn_service(
        &misordered,
        "mysqld",
        Persona::Mysqld,
        FakeSettings::default(),
        &[
            "--initialize-insecure",
            "--no-defaults",
            "--datadir",
            misordered.join("data").as_str(),
        ]
        .map(str::to_owned),
        &[],
    )?;
    let misordered_code = wait_for_exit(&mut process)?.code();

    assert_eq!(codes, [Some(0), Some(0), Some(1)]);
    assert_eq!(misordered_code, Some(1));
    assert!(!state::fs::path_exists(&misordered.join("data")));
    assert!(state::fs::path_is_directory(&data_dir.join("mysql"))?);

    Ok(())
}

/// MySQL 8.4's signals: SIGTERM shuts it down and SIGINT is ignored. The persona speaks no MySQL
/// protocol; its port only accepts connections.
#[test]
fn mysqld_fake_accepts_connections_and_exits_on_sigterm_but_not_sigint() -> Result<()> {
    let tempdir = tempdir()?;
    let data_dir = tempdir.path().join("data");
    run_mysqld_initialize(tempdir.path(), &data_dir)?;
    let [port] = pv_fake::ports()?;
    let port_argument = port.to_string();
    let (fake, mut process) = spawn_service(
        &tempdir.path().join("server"),
        "mysqld",
        Persona::Mysqld,
        FakeSettings::default(),
        &[
            "--no-defaults",
            "--datadir",
            data_dir.as_str(),
            "--bind-address=127.0.0.1",
            "--port",
            port_argument.as_str(),
            "--mysqlx=0",
            "--skip-log-bin",
            "--socket",
            tempdir.path().join("mysql.sock").as_str(),
            "--init-file",
            tempdir.path().join("init.sql").as_str(),
        ]
        .map(str::to_owned),
        &[],
    )?;

    connect_with_retry(port)?;
    signal(&process, Signal::INT)?;
    // Wait for the fake to handle SIGINT, so the two signals never arrive together.
    wait_for_event(&fake, |kind| {
        matches!(kind, EventKind::Signal { signal: received } if received == "SIGINT").then_some(())
    })?;
    let ignored_sigint = process.0.try_wait()?.is_none();
    signal(&process, Signal::TERM)?;
    let status = wait_for_exit(&mut process)?;

    assert!(ignored_sigint);
    assert_eq!(status.code(), Some(0));
    assert_eq!(
        event_names(&fake)?,
        ["started", "signal SIGINT", "signal SIGTERM", "exit 0"]
    );

    Ok(())
}

/// Runs `mysqld --initialize-insecure` with PV's arguments and returns its exit code.
fn run_mysqld_initialize(root: &Utf8Path, data_dir: &Utf8Path) -> Result<Option<i32>> {
    let (_fake, mut process) = spawn_service(
        root,
        "mysqld",
        Persona::Mysqld,
        FakeSettings::default(),
        &[
            "--no-defaults",
            "--initialize-insecure",
            "--datadir",
            data_dir.as_str(),
            "--basedir",
            root.as_str(),
        ]
        .map(str::to_owned),
        &[],
    )?;

    Ok(wait_for_exit(&mut process)?.code())
}

/// Runs `initdb` with PV's arguments and returns its exit code.
fn run_initdb(root: &Utf8Path, data_dir: &Utf8Path) -> Result<Option<i32>> {
    let password_file = root.join("password");
    state::fs::write_sensitive_file(&password_file, "password")?;
    let (_fake, mut process) = spawn_service(
        root,
        "initdb",
        Persona::Initdb,
        FakeSettings::default(),
        &[
            "-D",
            data_dir.as_str(),
            "--encoding",
            "UTF8",
            "--locale",
            "C.UTF-8",
            "--username",
            "postgres",
            "--pwfile",
            password_file.as_str(),
            "--auth-host",
            "scram-sha-256",
            "--auth-local",
            "trust",
        ]
        .map(str::to_owned),
        &[],
    )?;

    Ok(wait_for_exit(&mut process)?.code())
}

fn postgres_arguments(data_dir: &Utf8Path, port: u16) -> Vec<String> {
    vec![
        "-D".to_owned(),
        data_dir.to_string(),
        "-c".to_owned(),
        format!("data_directory={data_dir}"),
        "-c".to_owned(),
        format!("hba_file={data_dir}/pg_hba.conf"),
        "-c".to_owned(),
        format!("ident_file={data_dir}/pg_ident.conf"),
        "-c".to_owned(),
        "listen_addresses=127.0.0.1".to_owned(),
        "-c".to_owned(),
        format!("port={port}"),
        "-c".to_owned(),
        "unix_socket_directories=".to_owned(),
        "-c".to_owned(),
        "dynamic_library_path=$libdir".to_owned(),
        "-c".to_owned(),
        "logging_collector=off".to_owned(),
        "-c".to_owned(),
        "log_destination=stderr".to_owned(),
    ]
}

/// Wait for the first byte of a reply so the fake has accepted the client before we signal it.
fn start_postgres_with_client(
    root: &Utf8Path,
    data_dir: &Utf8Path,
) -> Result<(InstalledFake, FakeProcess, TcpStream)> {
    let [port] = pv_fake::ports()?;
    let user_config = root.join("user.conf");
    state::fs::write_sensitive_file(&user_config, "")?;
    state::fs::write_sensitive_file(
        &data_dir.join("postgresql.conf"),
        &format!("include = '{user_config}'\n"),
    )?;
    let (fake, process) = spawn_service(
        root,
        "postgres",
        Persona::Postgres,
        FakeSettings::default(),
        &postgres_arguments(data_dir, port),
        &[],
    )?;
    let mut client = connect_with_retry(port)?;
    let parameters = b"user\0postgres\0database\0postgres\0\0";
    let mut startup = u32::try_from(8 + parameters.len())?.to_be_bytes().to_vec();
    // Protocol version 3.0.
    startup.extend_from_slice(&196_608_u32.to_be_bytes());
    startup.extend_from_slice(parameters);
    client.write_all(&startup)?;
    client.set_read_timeout(Some(WAIT_TIMEOUT))?;
    client.read_exact(&mut [0])?;

    Ok((fake, process, client))
}

/// Starts `redis-server <config>` with the config PV renders.
fn spawn_redis(
    root: &Utf8Path,
    port: u16,
    data_dir: &Utf8Path,
) -> Result<(InstalledFake, FakeProcess)> {
    let config = root.join("redis.conf");
    state::fs::write_sensitive_file(
        &config,
        &format!(
            "bind 127.0.0.1\nport {port}\ndir {}\nsave \"\"\nappendonly yes\nappendfsync \
             everysec\nset-proc-title no\n",
            serde_json::to_string(data_dir.as_str())?
        ),
    )?;

    spawn_service(
        root,
        "redis-server",
        Persona::RedisServer,
        FakeSettings::default(),
        &[config.to_string()],
        &[],
    )
}

/// PV's Mailpit command line.
fn mailpit_arguments(smtp_port: u16, dashboard_port: u16, database: &Utf8Path) -> Vec<String> {
    [
        "--smtp",
        &format!("127.0.0.1:{smtp_port}"),
        "--listen",
        &format!("127.0.0.1:{dashboard_port}"),
        "--database",
        database.as_str(),
        "--disable-version-check",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Installs a service persona at `<root>/bin/<executable>` and starts it in its own process
/// group with `environment` added, and stderr in `<root>/stderr`.
fn spawn_service(
    root: &Utf8Path,
    executable: &str,
    persona: Persona,
    settings: FakeSettings,
    arguments: &[String],
    environment: &[(&str, &str)],
) -> Result<(InstalledFake, FakeProcess)> {
    let fake = pv_fake::install_with(
        Utf8Path::new(env!("CARGO_BIN_EXE_pv-fake")),
        &root.join("bin").join(executable),
        &Scenario {
            persona,
            lifeline_fd: None,
            settings,
        },
    )?;
    let process = FakeProcess(
        FakeCommand::new(fake.executable())
            .args(arguments)
            .envs(environment.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(state::fs::open_append_file(&root.join("stderr"))?)
            .process_group(0)
            .spawn()?,
    );

    Ok((fake, process))
}

fn connect_with_retry(port: u16) -> Result<TcpStream> {
    let deadline = real::now() + WAIT_TIMEOUT;
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => return Ok(stream),
            Err(error) if real::now() >= deadline => return Err(error.into()),
            Err(_error) => clock::poll_blocking(POLL_INTERVAL),
        }
    }
}

/// Sends `commands` as RESP arrays in one write and reads until `expected`'s length arrives.
fn redis_exchange(stream: &mut TcpStream, commands: &[&[&str]], expected: &str) -> Result<String> {
    let mut request = String::new();
    for command in commands {
        request.push_str(&format!("*{}\r\n", command.len()));
        for part in *command {
            request.push_str(&format!("${}\r\n{part}\r\n", part.len()));
        }
    }
    stream.write_all(request.as_bytes())?;
    stream.set_read_timeout(Some(WAIT_TIMEOUT))?;
    let mut reply = vec![0; expected.len()];
    stream.read_exact(&mut reply)?;

    Ok(String::from_utf8(reply)?)
}

/// A `caddy run` fake serving a minimal Gateway config, killed when dropped.
struct GatewayFake {
    config_path: Utf8PathBuf,
    admin_socket: Utf8PathBuf,
    _process: FakeProcess,
}

impl GatewayFake {
    fn start(root: &Utf8Path, http_port: u16) -> Result<Self> {
        Self::start_with(root, http_port, FakeSettings::default())
    }

    fn start_with(root: &Utf8Path, http_port: u16, settings: FakeSettings) -> Result<Self> {
        let admin_socket = root.join("admin.sock");
        state::fs::remove_file_if_exists(&admin_socket)?;
        let config_path = root.join("config/Caddyfile");
        let (fake, mut process) = spawn_gateway(
            root,
            &gateway_config(&admin_socket, http_port, "started"),
            settings,
        )?;
        // Connecting without a request leaves no record.
        if let Err(error) = wait_until(|| Ok(UnixStream::connect(&admin_socket).is_ok())) {
            let stderr = state::fs::read_to_string(&root.join("caddy.stderr")).unwrap_or_default();
            let events = fake.events()?;
            bail!(
                "the Gateway fake didn't start ({error}); exit status {:?}; events {events:?}; stderr:\n{stderr}",
                process.0.try_wait()?
            );
        }

        Ok(Self {
            config_path,
            admin_socket,
            _process: process,
        })
    }

    fn admin(&self, method: &str, path: &str, body: &str) -> Result<(u16, String)> {
        exchange(UnixStream::connect(&self.admin_socket)?, method, path, body)
    }
}

fn gateway_config(admin_socket: &Utf8Path, http_port: u16, health: &str) -> String {
    format!(
        "{{\n    admin \"unix/{admin_socket}|0600\"\n    http_port {http_port}\n}}\n\n\
         http://pv-gateway.localhost {{\n    respond /__pv/health \"{health}\" 200\n}}\n"
    )
}

/// Starts `caddy run` with `config` at `<root>/config/Caddyfile`.
fn spawn_gateway(
    root: &Utf8Path,
    config: &str,
    settings: FakeSettings,
) -> Result<(InstalledFake, FakeProcess)> {
    spawn_gateway_command(root, "run", config, settings, Vec::new())
}

/// Starts `caddy <subcommand>` with `config` at `<root>/config/Caddyfile`, passing `listeners` at
/// their descriptor numbers, as the daemon's monitor passes the Gateway's.
fn spawn_gateway_command(
    root: &Utf8Path,
    subcommand: &str,
    config: &str,
    settings: FakeSettings,
    listeners: Vec<FdMapping>,
) -> Result<(InstalledFake, FakeProcess)> {
    let fake = install_gateway(root, settings)?;
    let config_path = root.join("config/Caddyfile");
    state::fs::write_sensitive_file(&config_path, config)?;
    let process = FakeProcess(
        FakeCommand::new(fake.executable())
            .fd_mappings(listeners)?
            .args([
                subcommand,
                "--config",
                config_path.as_str(),
                "--adapter",
                "caddyfile",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(state::fs::open_append_file(&root.join("caddy.stderr"))?)
            .process_group(0)
            .spawn()?,
    );

    Ok((fake, process))
}

fn install_gateway(root: &Utf8Path, settings: FakeSettings) -> Result<InstalledFake> {
    pv_fake::install_with(
        Utf8Path::new(env!("CARGO_BIN_EXE_pv-fake")),
        &root.join("bin/caddy"),
        &Scenario {
            persona: Persona::Caddy,
            lifeline_fd: None,
            settings,
        },
    )
}

fn http_get(port: u16, path: &str) -> Result<(u16, String)> {
    exchange(TcpStream::connect(("127.0.0.1", port))?, "GET", path, "")
}

/// One HTTP/1.1 exchange that closes the connection afterwards.
fn exchange<S: Read + Write>(
    mut stream: S,
    method: &str,
    path: &str,
    body: &str,
) -> Result<(u16, String)> {
    write_request(&mut stream, method, path, body)?;

    read_response(stream)
}

fn read_response(mut stream: impl Read) -> Result<(u16, String)> {
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let Some((head, body)) = response.split_once("\r\n\r\n") else {
        bail!("malformed response {response:?}");
    };
    let status = head
        .split(' ')
        .nth(1)
        .ok_or_else(|| anyhow!("malformed status line in {head:?}"))?
        .parse()?;

    Ok((status, body.to_owned()))
}

fn write_request(stream: &mut impl Write, method: &str, path: &str, body: &str) -> Result<()> {
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;

    Ok(())
}

fn wait_until(mut condition: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = real::now() + WAIT_TIMEOUT;
    loop {
        if condition().unwrap_or(false) {
            return Ok(());
        }
        if real::now() >= deadline {
            bail!("condition not met within {WAIT_TIMEOUT:?}");
        }
        clock::poll_blocking(POLL_INTERVAL);
    }
}

fn install_long_running(
    root: &Utf8Path,
    name: &str,
    lifeline_fd: Option<i32>,
) -> Result<InstalledFake> {
    pv_fake::install_with(
        Utf8Path::new(env!("CARGO_BIN_EXE_pv-fake")),
        &root.join("bin").join(name),
        &Scenario {
            persona: Persona::LongRunning,
            lifeline_fd,
            settings: FakeSettings::default(),
        },
    )
}

fn spawn(fake: &InstalledFake, own_process_group: bool) -> Result<FakeProcess> {
    let mut command = FakeCommand::new(fake.executable());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(state::fs::open_append_file(&stderr_path(fake))?);
    if own_process_group {
        command.process_group(0);
    }

    Ok(FakeProcess(command.spawn()?))
}

fn stderr_path(fake: &InstalledFake) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("{}.stderr", fake.executable()))
}

/// A pipe whose read end children inherit and whose write end they never do.
fn lifeline_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let (read, write) = rustix::pipe::pipe()?;
    fcntl_setfd(&write, FdFlags::CLOEXEC)?;

    Ok((read, write))
}

/// Waits for the fake's `started` event and returns whether its lifeline is armed.
fn wait_for_start(fake: &InstalledFake, child: &mut FakeProcess) -> Result<bool> {
    // In local runs without Developer Tools permission, Gatekeeper can delay freshly copied
    // fakes past the five-second startup deadline.
    let deadline = real::now() + WAIT_TIMEOUT;
    loop {
        let started = fake
            .events()?
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::Started { lifeline_armed, .. } => Some(lifeline_armed),
                _ => None,
            });
        if let Some(lifeline_armed) = started {
            return Ok(lifeline_armed);
        }
        if real::now() >= deadline {
            let stderr = state::fs::read_to_string(&stderr_path(fake)).unwrap_or_default();
            let events = state::fs::read_to_string(&Utf8PathBuf::from(format!(
                "{}.pv-fake.events.jsonl",
                fake.executable()
            )))
            .unwrap_or_default();
            bail!(
                "fake {} did not record a started event; exit status {:?}; events:\n{events}\nstderr:\n{stderr}",
                fake.executable(),
                child.0.try_wait()?
            );
        }
        clock::poll_blocking(POLL_INTERVAL);
    }
}

fn wait_for_exit(child: &mut FakeProcess) -> Result<ExitStatus> {
    let deadline = real::now() + WAIT_TIMEOUT;
    loop {
        if let Some(status) = child.0.try_wait()? {
            return Ok(status);
        }
        if real::now() >= deadline {
            bail!("fake process {} did not exit", child.0.id());
        }
        clock::poll_blocking(POLL_INTERVAL);
    }
}

fn signal(child: &FakeProcess, signal: Signal) -> Result<()> {
    let raw_pid = i32::try_from(child.0.id())?;
    let pid = Pid::from_raw(raw_pid).ok_or_else(|| anyhow!("invalid process id {raw_pid}"))?;
    kill_process(pid, signal)?;

    Ok(())
}

fn event_names(fake: &InstalledFake) -> Result<Vec<String>> {
    Ok(fake
        .events()?
        .into_iter()
        .map(|event| match event.kind {
            EventKind::Started { .. } => "started".to_owned(),
            EventKind::TcpAccepted => "tcp_accepted".to_owned(),
            EventKind::TcpReady { .. } => "tcp_ready".to_owned(),
            EventKind::Signal { signal } => format!("signal {signal}"),
            EventKind::LifelineFired => "lifeline_fired".to_owned(),
            EventKind::Held { .. } => "held".to_owned(),
            EventKind::PortBusy { port } => format!("port_busy {port}"),
            EventKind::DescendantSpawned { .. } => "descendant_spawned".to_owned(),
            EventKind::DescendantResident => "descendant_resident".to_owned(),
            EventKind::ParentExited => "parent_exited".to_owned(),
            EventKind::Exit { code } => format!("exit {code}"),
        })
        .collect())
}

/// Waits until `find` matches one of the fake's events and returns what it found.
fn wait_for_event<T>(
    fake: &InstalledFake,
    mut find: impl FnMut(&EventKind) -> Option<T>,
) -> Result<T> {
    let deadline = real::now() + WAIT_TIMEOUT;
    loop {
        let events = fake.events()?;
        if let Some(found) = events.iter().find_map(|event| find(&event.kind)) {
            return Ok(found);
        }
        if real::now() >= deadline {
            bail!(
                "fake {} did not record the expected event; events {events:?}",
                fake.executable()
            );
        }
        clock::poll_blocking(POLL_INTERVAL);
    }
}
