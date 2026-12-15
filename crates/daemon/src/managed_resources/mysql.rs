use std::io;

use camino::Utf8Path;
use sqlx::MySqlConnection;
use state::PvPaths;

use super::{ManagedResourceRuntimeContext, RESOURCE_HOST, sql};
use crate::{DaemonError, ProcessSpec};

pub(super) const ZONEINFO: &str = "/usr/share/zoneinfo";
pub(super) const TIME_ZONE_QUERY: &str = "SELECT 1 FROM mysql.time_zone_name LIMIT 1";

pub(super) fn build_process_spec(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
) -> Result<ProcessSpec, DaemonError> {
    let mysql_port = context.required_port("mysql")?;
    let run_dir = paths.run().join("resources");
    let socket_path = run_dir.join(format!("mysql-{}.sock", context.track));
    let init_file_path = run_dir.join(format!("mysql-{}.init.sql", context.track));
    let config_path = paths.resource_runtime_config(&context.resource_name, &context.track);
    let config = serde_json::json!({
        "resource": context.resource_name,
        "track": context.track,
        "data_dir": context.data_dir.as_str(),
        "mysql_port": mysql_port,
        "socket": socket_path.as_str(),
        "init_file": init_file_path.as_str(),
    });

    state::fs::write_sensitive_file(
        &init_file_path,
        &format!(
            "ALTER USER '{}'@'localhost' IDENTIFIED BY '{}';\n",
            sql::MYSQL_USER,
            sql::PASSWORD
        ),
    )?;
    state::fs::write_sensitive_file(&config_path, &serde_json::to_string_pretty(&config)?)?;

    context.process_spec(
        paths,
        config_path,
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
    async fn has_time_zones(&mut self) -> Result<bool, DaemonError>;
    async fn import_time_zones(&mut self, converter: &Utf8Path) -> Result<(), DaemonError>;

    async fn ensure_time_zones(&mut self, artifact_path: &Utf8Path) -> Result<(), DaemonError> {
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
    async fn has_time_zones(&mut self) -> Result<bool, DaemonError> {
        Ok(sqlx::query(TIME_ZONE_QUERY)
            .fetch_optional(self)
            .await?
            .is_some())
    }

    #[expect(
        clippy::disallowed_types,
        reason = "MySQL adapter runs the artifact's one-shot time zone converter"
    )]
    async fn import_time_zones(&mut self, converter: &Utf8Path) -> Result<(), DaemonError> {
        let output = tokio::process::Command::new(converter)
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

pub(super) fn prepare_runtime(context: &ManagedResourceRuntimeContext) -> Result<(), DaemonError> {
    let executable = context.executable()?;
    let data_dir = &context.data_dir;
    if pv_fs::path_entry_exists(&data_dir.join("mysql")).map_err(|error| error.source)? {
        return Ok(());
    }

    pv_fs::create_dir_all(data_dir).map_err(|error| error.source)?;
    run_initialize_insecure(&executable, data_dir, &context.artifact_path)
}

#[expect(
    clippy::disallowed_types,
    reason = "MySQL adapter owns running the managed mysqld initialization command"
)]
fn run_initialize_insecure(
    executable: &Utf8Path,
    data_dir: &Utf8Path,
    artifact_path: &Utf8Path,
) -> Result<(), DaemonError> {
    let status = std::process::Command::new(executable.as_std_path())
        .arg("--no-defaults")
        .arg("--initialize-insecure")
        .arg("--datadir")
        .arg(data_dir.as_str())
        .arg("--basedir")
        .arg(artifact_path.as_str())
        .status()?;

    if status.success() {
        return Ok(());
    }

    Err(DaemonError::unexpected(format!(
        "mysqld initialization failed with status {status}"
    )))
}
