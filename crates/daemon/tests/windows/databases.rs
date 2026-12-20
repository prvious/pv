//! Opt-in probes for official, unpacked Windows binaries. Each run creates
//! an independent cluster and never accepts a connection string or data path.
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use daemon::{
    DaemonError, MonitorCleanup, MonitorExit, MonitorStart, MonitorState, MonitorStop, StopSignal,
};
use platform::clock::{self, Limit};
use platform::windows::powershell;
use resources::{ResourceAdapter, TargetPlatform};
use sqlx::mysql::MySqlConnectOptions;
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use sqlx::{Connection, MySqlConnection, PgConnection};
use state::testing::initialized_home;
use state::{PvPaths, fs};

use super::{Cleanup, monitor_example};

const READY: Limit = Limit::new("Windows SQL startup", Duration::from_secs(60));
const STOP: Limit = Limit::new("Windows SQL shutdown", Duration::from_secs(65));

#[test]
fn interrupted_initialization_prevents_pruning_before_monitor_publication() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    for engine in ["mysql", "postgres"] {
        let marker = paths
            .resource_data_dir(engine, "probe")
            .with_extension("initializing");
        let boot = serde_json::to_string(&platform::current_boot_session_id()?)?;
        fs::write_sensitive_file(&marker, &boot)?;
        assert!(daemon::require_runtimes_stopped(&paths).is_err());
        fs::remove_file(&marker)?;
        daemon::require_runtimes_stopped(&paths)?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires an unpacked MySQL directory in PV_MYSQL_ROOT"]
async fn mysql_reopens_after_clean_stops_and_blocks_reuse_after_monitor_loss() -> Result<()> {
    database("mysql", "PV_MYSQL_ROOT").await
}

#[tokio::test]
#[ignore = "requires an unpacked PostgreSQL directory in PV_POSTGRES_ROOT"]
async fn postgres_reopens_after_clean_stops_and_blocks_reuse_after_monitor_loss() -> Result<()> {
    database("postgres", "PV_POSTGRES_ROOT").await
}

#[expect(
    clippy::disallowed_methods,
    reason = "explicit local opt-in to the real database binaries"
)]
async fn database(engine: &str, variable: &str) -> Result<()> {
    let root = Utf8PathBuf::from(std::env::var(variable)?);
    ensure!(root.is_absolute());
    let (_directory, paths) = initialized_home()?;
    let data = paths.root().join("database files");
    let password_file = paths.run().join("init");
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let mysql = engine == "mysql";
    let subject = if mysql {
        "resources/mysql/8.4"
    } else {
        "resources/postgres/18"
    };
    let adapter = ResourceAdapter::for_target(engine, TargetPlatform::current()?)?;
    adapter.validate_installation(&root)?;
    let binary = adapter.executable_path(&root);
    let mut initialize = if mysql {
        fs::write_sensitive_file(
            &password_file,
            "ALTER USER 'root'@'localhost' IDENTIFIED BY 'password';\n",
        )?;
        let mut command = Command::new(&binary);
        command.args([
            "--no-defaults",
            "--initialize-insecure",
            "--basedir",
            root.as_str(),
            "--datadir",
            data.as_str(),
        ]);
        command
    } else {
        fs::write_sensitive_file(&password_file, "password")?;
        let mut command = Command::new(root.join("bin/initdb.exe"));
        command.args([
            "--locale-provider=builtin",
            "--builtin-locale=C.UTF-8",
            "--encoding",
            "UTF8",
            "--locale",
            "C",
            "--username",
            "postgres",
            "--pwfile",
            password_file.as_str(),
            "--auth-host",
            "scram-sha-256",
            "--auth-local",
            "trust",
            "-D",
            data.as_str(),
        ]);
        command
    };
    let result = initialize.output()?;
    ensure!(result.status.success(), "{result:?}");
    let arguments = if mysql {
        vec![
            "--no-defaults".into(),
            "--datadir".into(),
            data.to_string(),
            "--bind-address=127.0.0.1".into(),
            "--port".into(),
            port.to_string(),
            "--mysqlx=0".into(),
            "--skip-log-bin".into(),
            "--console".into(),
            "--init-file".into(),
            password_file.to_string(),
        ]
    } else {
        vec![
            "-D".into(),
            data.to_string(),
            "-c".into(),
            "listen_addresses=127.0.0.1".into(),
            "-c".into(),
            format!("port={port}"),
        ]
    };
    let stop = MonitorStop {
        signal: StopSignal::Terminate,
        grace_ms: 60_000,
    };
    let log = paths.logs().join("database.log");
    let request = MonitorStart {
        subject: subject.to_owned(),
        command: binary,
        arguments,
        private_environment: BTreeMap::new(),
        log_path: log.clone(),
        fallback_stop: stop,
        lifeline_fd: None,
    };
    let monitor = monitor_example()?;
    // Two clean stops prove reopen and persistence. Crash only the final
    // monitor, after the new server is accepting queries on the same data.
    for attempt in 0..3 {
        let running = daemon::start_monitor(&paths, &monitor, request.clone()).await?;
        let mut cleanup = Cleanup {
            paths: &paths,
            subject,
            stop,
            released: false,
        };
        let query = async {
            loop {
                if daemon::monitor_state(&paths, subject).await?.exit.is_some() {
                    anyhow::bail!("database failed: {}", fs::read_to_string(&log)?);
                }
                if check_database(mysql, port, &data, &root, attempt == 0).await? {
                    return Ok::<_, anyhow::Error>(());
                }
                clock::poll(Duration::from_millis(100)).await;
            }
        };
        clock::timeout(&READY, query)
            .await
            .context("database not ready")??;
        if attempt == 2 {
            lose_monitor(&paths, &monitor, &running, mysql, port).await?;
            cleanup.released = true;
            break;
        }
        let state = clock::timeout(&STOP, daemon::stop_monitor(&paths, subject, stop)).await??;
        ensure!(
            state.exit == Some(MonitorExit::Code(0)) && state.cleanup == MonitorCleanup::Complete,
            "not a clean shutdown: {state:?}\n{}",
            fs::read_to_string(&log)?
        );
        daemon::release_monitor(&paths, subject).await?;
        cleanup.released = true;
    }
    Ok(())
}

async fn lose_monitor(
    paths: &PvPaths,
    monitor: &Utf8Path,
    running: &MonitorState,
    mysql: bool,
    port: u16,
) -> Result<()> {
    let server =
        platform::inspect_process_start_identity(running.runtime_pid)?.context("server exited")?;
    // Keep a real backend alive across monitor death. A stopped postmaster
    // alone doesn't show what happened to a client's child process.
    let mut processes = vec![(running.runtime_pid, server)];
    let _client = if mysql {
        None
    } else {
        let mut client = pg_connection(port).await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut client)
            .await?;
        let pid = u32::try_from(pid)?;
        let identity = platform::inspect_process_start_identity(pid)?.context("backend exited")?;
        processes.push((pid, identity));
        Some(client)
    };

    let identity =
        platform::inspect_process_identity(running.monitor_pid)?.context("monitor exited")?;
    ensure!(identity.executable.canonicalize()? == monitor.canonicalize()?);
    ensure!(daemon::monitor_state(paths, &running.subject).await? == *running);
    // Pin a handle first and check its image and exact creation time before
    // terminating only this test's monitor. Never signal the server directly.
    let result = Command::new(powershell()?)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
            $ErrorActionPreference = 'Stop'
            $monitor = Get-Process -Id $env:PV_MONITOR_PID
            $null = $monitor.SafeHandle
            if ($monitor.Path -ne $env:PV_MONITOR_IMAGE -or
                $monitor.StartTime.ToFileTimeUtc() -ne [long]$env:PV_MONITOR_TICKS) {
                throw 'Monitor identity changed'
            }
            $monitor.Kill()
            if (!$monitor.WaitForExit(10000)) { throw 'Monitor did not exit' }
        "#,
        ])
        .env("PV_MONITOR_PID", running.monitor_pid.to_string())
        .env("PV_MONITOR_IMAGE", identity.executable)
        .env(
            "PV_MONITOR_TICKS",
            serde_json::to_string(&identity.start_identity)?,
        )
        .output()?;
    ensure!(result.status.success(), "{result:?}");
    let _available = clock::timeout(&STOP, async {
        for (pid, start) in processes {
            while platform::inspect_process_start_identity(pid)? == Some(start) {
                clock::poll(Duration::from_millis(50)).await;
            }
        }
        // Winsock can still own the endpoint after the process handle
        // signals exit. Require a real bind within the same shutdown budget.
        loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => return Ok::<_, anyhow::Error>(listener),
                Err(error) if error.kind() == ErrorKind::AddrInUse => {
                    clock::poll(Duration::from_millis(50)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    })
    .await
    .with_context(|| format!("database processes or port {port} outlived the shutdown budget"))??;
    let recovery = daemon::recover_monitor(paths, &running.subject).await;
    ensure!(
        matches!(recovery, Err(DaemonError::RuntimeCleanupUnproven { .. })),
        "{recovery:?}"
    );
    ensure!(daemon::require_runtimes_stopped(paths).is_err());
    Ok(())
}

async fn pg_connection(port: u16) -> sqlx::Result<PgConnection> {
    let options = PgConnectOptions::new()
        .host("127.0.0.1")
        .port(port)
        .username("postgres")
        .password("password")
        .database("postgres")
        .ssl_mode(PgSslMode::Disable);
    PgConnection::connect_with(&options).await
}

async fn check_database(
    mysql: bool,
    port: u16,
    data: &Utf8Path,
    root: &Utf8Path,
    create: bool,
) -> Result<bool> {
    if mysql {
        let options = MySqlConnectOptions::new()
            .host("127.0.0.1")
            .port(port)
            .username("root")
            .database("mysql")
            .password("password");
        let Ok(mut connection) = MySqlConnection::connect_with(&options).await else {
            return Ok(false);
        };
        let actual: String = sqlx::query_scalar("SELECT @@datadir")
            .fetch_one(&mut connection)
            .await?;
        ensure!(Utf8Path::new(&actual).canonicalize()? == data.canonicalize()?);
        if create {
            let script = fs::read_to_string(&root.join("share/timezone_posix.sql"))?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(script))
                .execute(&mut connection)
                .await?;
            sqlx::query("CREATE DATABASE pv_probe")
                .execute(&mut connection)
                .await?;
        }
        sqlx::query("SELECT 1 WHERE CONVERT_TZ('2026-01-01 00:00:00','UTC','America/Toronto') = '2025-12-31 19:00:00'")
            .fetch_one(&mut connection)
            .await?;
        sqlx::query("SELECT 1 FROM information_schema.schemata WHERE schema_name = 'pv_probe'")
            .fetch_one(&mut connection)
            .await?;
        connection.close().await?;
    } else {
        let Ok(mut connection) = pg_connection(port).await else {
            return Ok(false);
        };
        let actual: String = sqlx::query_scalar("SHOW data_directory")
            .fetch_one(&mut connection)
            .await?;
        ensure!(Utf8Path::new(&actual).canonicalize()? == data.canonicalize()?);
        if create {
            sqlx::query("CREATE DATABASE pv_probe")
                .execute(&mut connection)
                .await?;
            sqlx::query("CREATE EXTENSION vector")
                .execute(&mut connection)
                .await?;
        }
        let value: String = sqlx::query_scalar("SELECT '[1,2,3]'::vector::text")
            .fetch_one(&mut connection)
            .await?;
        ensure!(value == "[1,2,3]");
        sqlx::query("SELECT 1 FROM pg_database WHERE datname = 'pv_probe'")
            .fetch_one(&mut connection)
            .await?;
        connection.close().await?;
    }
    Ok(true)
}
