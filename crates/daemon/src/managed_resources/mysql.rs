use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use sqlx::MySqlConnection;
use state::PvPaths;
use tokio::process::Command;

use super::{ManagedResourceRuntimeContext, RESOURCE_HOST, sql, write_runtime_config};
use crate::{DaemonError, ProcessSpec, Result};

pub(super) const ZONEINFO: &str = "/usr/share/zoneinfo";
pub(super) const TIME_ZONE_QUERY: &str = "SELECT 1 FROM mysql.time_zone_name LIMIT 1";

fn socket_path(paths: &PvPaths, track: &str) -> Utf8PathBuf {
    paths.run().join(format!("resources/mysql-{track}.sock"))
}

fn init_file_path(paths: &PvPaths, track: &str) -> Utf8PathBuf {
    paths
        .run()
        .join(format!("resources/mysql-{track}.init.sql"))
}

/// Removes what a stopped track leaves beside its record. MySQL removes its own socket and the
/// socket's lock only when it shuts down cleanly.
pub(super) fn remove_runtime_files(paths: &PvPaths, track: &str) -> Result<()> {
    let socket = socket_path(paths, track);
    for path in [
        init_file_path(paths, track),
        format!("{socket}.lock").into(),
        socket,
    ] {
        state::fs::remove_file_if_exists(&path)?;
    }
    Ok(())
}

pub(super) fn build_process_spec(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
) -> Result<ProcessSpec> {
    let mysql_port = context.required_port("mysql")?;
    let socket_path = socket_path(paths, &context.track);
    let init_file_path = init_file_path(paths, &context.track);
    write_runtime_config(
        &init_file_path,
        &format!(
            "ALTER USER '{}'@'localhost' IDENTIFIED BY '{}';\n",
            sql::MYSQL_USER,
            sql::PASSWORD
        ),
    )?;

    context.json_process_spec(
        paths,
        [
            ("mysql_port", mysql_port.into()),
            ("socket", socket_path.as_str().into()),
            ("init_file", init_file_path.as_str().into()),
        ],
        vec![
            "--no-defaults".to_string(),
            "--datadir".to_string(),
            context.data_dir.to_string(),
            format!("--bind-address={RESOURCE_HOST}"),
            "--port".to_string(),
            mysql_port.to_string(),
            "--mysqlx=0".to_string(),
            "--skip-log-bin".to_string(),
            "--max-connections=300".to_string(),
            "--innodb-flush-log-at-trx-commit=2".to_string(),
            "--default-time-zone=+00:00".to_string(),
            "--socket".to_string(),
            socket_path.to_string(),
            "--init-file".to_string(),
            init_file_path.to_string(),
        ],
    )
}

pub(super) trait TimeZoneTables {
    async fn has_time_zones(&mut self) -> Result<bool>;
    async fn import_time_zones(&mut self, converter: &Utf8Path) -> Result<()>;

    async fn ensure_time_zones(&mut self, artifact_path: &Utf8Path) -> Result<()> {
        if self.has_time_zones().await? {
            return Ok(());
        }

        self.import_time_zones(&artifact_path.join("bin/mysql_tzinfo_to_sql"))
            .await?;
        // The converter succeeds even if it found no usable zone files.
        if !self.has_time_zones().await? {
            return Err(DaemonError::unexpected(format!(
                "mysql_tzinfo_to_sql found no time zones in {ZONEINFO}"
            )));
        }
        Ok(())
    }
}

impl TimeZoneTables for MySqlConnection {
    async fn has_time_zones(&mut self) -> Result<bool> {
        Ok(sqlx::query(TIME_ZONE_QUERY)
            .fetch_optional(self)
            .await?
            .is_some())
    }

    async fn import_time_zones(&mut self, converter: &Utf8Path) -> Result<()> {
        let output = Command::new(converter)
            .arg(ZONEINFO)
            .kill_on_drop(true)
            .output()
            .await?;
        if !output.status.success() {
            return Err(DaemonError::unexpected(format!(
                "mysql_tzinfo_to_sql failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        // The converter emits a transaction with session variables and unqualified table names.
        let script = String::from_utf8(output.stdout).map_err(io::Error::other)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(script))
            .execute(self)
            .await?;
        Ok(())
    }
}

pub(super) async fn prepare_runtime(context: &ManagedResourceRuntimeContext) -> Result<()> {
    let executable = context.executable()?;
    let data_dir = &context.data_dir;
    if pv_fs::path_entry_exists(&data_dir.join("mysql")).map_err(|error| error.source)? {
        return Ok(());
    }

    pv_fs::create_dir_all(data_dir).map_err(|error| error.source)?;
    run_initialize_insecure(&executable, data_dir, &context.artifact_path).await
}

async fn run_initialize_insecure(
    executable: &Utf8Path,
    data_dir: &Utf8Path,
    artifact_path: &Utf8Path,
) -> Result<()> {
    let status = Command::new(executable.as_std_path())
        .arg("--no-defaults")
        .arg("--initialize-insecure")
        .arg("--datadir")
        .arg(data_dir.as_str())
        .arg("--basedir")
        .arg(artifact_path.as_str())
        .status()
        .await?;

    if status.success() {
        return Ok(());
    }

    Err(DaemonError::unexpected(format!(
        "mysqld initialization failed with status {status}"
    )))
}
