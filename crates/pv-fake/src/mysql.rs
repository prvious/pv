//! The `mysqld` persona: MySQL's data directory initialization and process behavior, following
//! recordings of MySQL 8.4.9 started by PV.
//!
//! It speaks no MySQL protocol. Its port accepts connections, which is all PV's test-only
//! `RecordingMysqlAdmin` checks. `opensrv-mysql` answered PV's `sqlx` calls, but its
//! `mysql_common` dependency switches `flate2` to the C zlib backend for every crate in a
//! workspace test build, which changes other crates' archive bytes.

use std::io::{self, Write};

use anyhow::{Context, Result, bail};
use camino::Utf8Path;
use tokio::net::TcpListener;

use crate::{accept, fake::Started};

/// The system databases `--initialize-insecure` creates; PV checks for `mysql`.
const SYSTEM_DATABASES: [&str; 3] = ["mysql", "performance_schema", "sys"];

/// Handles `mysqld --no-defaults --initialize-insecure --datadir <dir> --basedir <dir>`, and
/// the running server, which listens on TCP only.
pub(crate) async fn start(argv: &[String]) -> Result<Started> {
    // mysqld only reads --no-defaults as its first argument and refuses it anywhere else.
    if argv
        .iter()
        .skip(2)
        .any(|argument| argument == "--no-defaults")
    {
        bail!("--no-defaults must be mysqld's first argument");
    }
    let mut initializing = false;
    let (mut data_dir, mut bind_address, mut port) = (None, None, None);
    let mut arguments = argv.iter().skip(1).map(String::as_str);
    while let Some(argument) = arguments.next() {
        let (flag, inline_value) = argument
            .split_once('=')
            .map_or((argument, None), |(flag, value)| (flag, Some(value)));
        match flag {
            "--no-defaults" | "--skip-log-bin" => continue,
            "--initialize-insecure" => {
                initializing = true;
                continue;
            }
            _ => {}
        }
        let Some(value) = inline_value.or_else(|| arguments.next()) else {
            bail!("mysqld {flag} needs a value");
        };
        match flag {
            "--datadir" => data_dir = Some(Utf8Path::new(value)),
            "--bind-address" => bind_address = Some(value),
            "--port" => {
                port = Some(
                    value
                        .parse::<u16>()
                        .with_context(|| format!("port {value}"))?,
                );
            }
            // The persona only accepts TCP connections. Real MySQL checks server settings.
            "--basedir"
            | "--init-file"
            | "--socket"
            | "--mysqlx"
            | "--max-connections"
            | "--innodb-flush-log-at-trx-commit"
            | "--default-time-zone" => {}
            _ => bail!("unexpected mysqld argument {argument}"),
        }
    }
    let Some(data_dir) = data_dir else {
        bail!("expected `mysqld --datadir <dir>`");
    };
    if initializing {
        return initialize(data_dir).map(Started::Exited);
    }
    let (Some(bind_address), Some(port)) = (bind_address, port) else {
        bail!("expected `mysqld --bind-address=<address> --port <port>`");
    };
    if !state::fs::path_is_directory(&data_dir.join("mysql"))? {
        bail!("{data_dir} isn't initialized; run `mysqld --initialize-insecure` first");
    }
    let listener = TcpListener::bind((bind_address, port))
        .await
        .with_context(|| format!("binding MySQL port {port}"))?;
    tokio::spawn(async move {
        loop {
            drop(accept(&listener).await);
        }
    });

    Ok(Started::ServingUntilSigterm)
}

fn initialize(data_dir: &Utf8Path) -> Result<u8> {
    if state::fs::path_is_directory(data_dir)? && !state::fs::read_dir_paths(data_dir)?.is_empty() {
        // mysqld's errors for a data directory that isn't empty, without the timestamp and thread.
        let _write_result = write!(
            io::stderr(),
            "[ERROR] [MY-010457] [Server] --initialize specified but the data directory has files \
             in it. Aborting.\n[ERROR] [MY-013236] [Server] The designated data directory \
             {data_dir}/ is unusable. You can remove all files that the server added to \
             it.\n[ERROR] [MY-010119] [Server] Aborting\n"
        );
        return Ok(1);
    }
    for database in SYSTEM_DATABASES {
        state::fs::ensure_user_dir(&data_dir.join(database))?;
    }

    Ok(0)
}
