//! Opt-in probes for official, unpacked Windows binaries. Each run creates
//! an independent cluster and never accepts a connection string or data path.
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use daemon::{MonitorCleanup, MonitorExit, MonitorStart, MonitorStop, StopSignal};
use platform::clock::{self, Limit};
use resources::{ResourceAdapter, TargetPlatform};
use sqlx::mysql::MySqlConnectOptions;
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use sqlx::{Connection, MySqlConnection, PgConnection};
use state::fs;
use state::testing::initialized_home;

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
async fn mysql_stops_gracefully_and_reopens() -> Result<()> {
    database("mysql", "PV_MYSQL_ROOT").await
}

#[tokio::test]
#[ignore = "requires an unpacked PostgreSQL directory in PV_POSTGRES_ROOT"]
async fn postgres_stops_gracefully_and_reopens() -> Result<()> {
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
    for create in [true, false] {
        daemon::start_monitor(&paths, &monitor, request.clone()).await?;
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
                if check_database(mysql, port, &data, &root, create).await? {
                    return Ok::<_, anyhow::Error>(());
                }
                clock::poll(Duration::from_millis(100)).await;
            }
        };
        clock::timeout(&READY, query)
            .await
            .context("database not ready")??;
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
        let options = PgConnectOptions::new()
            .host("127.0.0.1")
            .port(port)
            .username("postgres")
            .password("password")
            .database("postgres")
            .ssl_mode(PgSslMode::Disable);
        let Ok(mut connection) = PgConnection::connect_with(&options).await else {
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
