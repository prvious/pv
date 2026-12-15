use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use camino::Utf8Path;
use sqlx::MySqlConnection;
use state::{Database, EnvContextValues, PvPaths, ResourceAllocationRecord};

use super::sql::SqlEngine;
use super::{
    ManagedResourceReadiness, ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext,
    RESOURCE_HOST, sql,
};
use crate::{DaemonError, ProcessSpec, structured_log};

pub(crate) const RESOURCE_NAME: &str = "mysql";
pub(super) const ZONEINFO: &str = "/usr/share/zoneinfo";
pub(super) const TIME_ZONE_QUERY: &str = "SELECT 1 FROM mysql.time_zone_name LIMIT 1";
const MYSQL_PORT_NAME: &str = "mysql";

pub(crate) struct MysqlRuntimeAdapter {
    admin: Arc<dyn MysqlAdmin>,
    ports: [(&'static str, u16); 1],
}

impl MysqlRuntimeAdapter {
    pub(crate) fn new() -> Self {
        Self::with_admin(Arc::new(SqlxAdmin), 3306)
    }

    pub(super) fn with_admin(admin: Arc<dyn MysqlAdmin>, port: u16) -> Self {
        Self {
            admin,
            ports: [(MYSQL_PORT_NAME, port)],
        }
    }
}

#[async_trait]
impl ManagedResourceRuntimeAdapter for MysqlRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        RESOURCE_NAME
    }

    fn artifact_adapter(&self) -> Result<resources::RuntimeArtifactAdapter, DaemonError> {
        resources::mysql_adapter().map_err(Into::into)
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        &self.ports
    }

    async fn prepare_runtime(
        &self,
        _paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<(), DaemonError> {
        let executable = self
            .artifact_adapter()?
            .executable_path(&context.artifact_path);
        let data_dir = context.data_dir.clone();
        let artifact_path = context.artifact_path.clone();

        tokio::task::spawn_blocking(move || {
            initialize_data_dir_if_missing(&executable, &data_dir, &artifact_path)
        })
        .await??;

        Ok(())
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec, DaemonError> {
        let adapter = self.artifact_adapter()?;
        let mysql_port = context.required_port(MYSQL_PORT_NAME)?;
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

        Ok(context.process_spec(
            paths,
            &adapter,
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
        ))
    }

    fn readiness(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ManagedResourceReadiness, DaemonError> {
        let admin = self.admin.clone();
        let port = context.required_port(MYSQL_PORT_NAME)?;

        Ok(ManagedResourceReadiness::async_check(
            "mysql-admin",
            move || {
                let admin = admin.clone();

                Box::pin(async move { admin.ping_admin(port).await })
            },
        ))
    }

    fn resource_env(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<EnvContextValues, DaemonError> {
        Ok(sql::sql_env(
            SqlEngine::Mysql,
            context.required_port(MYSQL_PORT_NAME)?,
            None,
        ))
    }

    async fn reconcile_allocations(
        &self,
        paths: &PvPaths,
        database: &mut Database,
        context: &ManagedResourceRuntimeContext,
        allocations: &[ResourceAllocationRecord],
    ) -> Result<(), DaemonError> {
        let port = context.required_port(MYSQL_PORT_NAME)?;

        // Reconciliation covers existing data directories and keeps health scans read-only.
        // Named zones are optional: a host without zone data, such as a minimal Linux
        // install, must still get its databases.
        if let Err(error) = self
            .admin
            .ensure_time_zones(port, &context.artifact_path)
            .await
        {
            structured_log::mysql_time_zones_not_loaded(paths, &context.track, &error.to_string());
        }

        sql::reconcile_database_allocations(
            database,
            allocations,
            SqlEngine::Mysql,
            port,
            |name| async move { self.admin.create_database_if_missing(port, &name).await },
        )
        .await
    }

    async fn delete_allocation(
        &self,
        context: &ManagedResourceRuntimeContext,
        generated_name: &str,
    ) -> Result<(), DaemonError> {
        let port = context.required_port(MYSQL_PORT_NAME)?;

        self.admin
            .drop_database_if_exists(port, generated_name)
            .await
    }
}

#[async_trait]
pub(super) trait MysqlAdmin: Send + Sync {
    async fn ping_admin(&self, port: u16) -> Result<(), DaemonError>;
    async fn ensure_time_zones(
        &self,
        port: u16,
        artifact_path: &Utf8Path,
    ) -> Result<(), DaemonError>;
    async fn create_database_if_missing(
        &self,
        port: u16,
        database: &str,
    ) -> Result<(), DaemonError>;
    async fn drop_database_if_exists(&self, port: u16, database: &str) -> Result<(), DaemonError>;
}

struct SqlxAdmin;

#[async_trait]
impl MysqlAdmin for SqlxAdmin {
    async fn ping_admin(&self, port: u16) -> Result<(), DaemonError> {
        sql::ping_admin(SqlEngine::Mysql, port).await
    }

    async fn ensure_time_zones(
        &self,
        port: u16,
        artifact_path: &Utf8Path,
    ) -> Result<(), DaemonError> {
        sql::mysql_ddl_connection(port)
            .await?
            .ensure_time_zones(artifact_path)
            .await
    }

    async fn create_database_if_missing(
        &self,
        port: u16,
        database: &str,
    ) -> Result<(), DaemonError> {
        sql::create_database_if_missing(SqlEngine::Mysql, port, database).await
    }

    async fn drop_database_if_exists(&self, port: u16, database: &str) -> Result<(), DaemonError> {
        sql::drop_database_if_exists(SqlEngine::Mysql, port, database).await
    }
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
            return Err(DaemonError::UnexpectedProtocolResponse {
                reason: format!("mysql_tzinfo_to_sql found no time zones in {ZONEINFO}"),
            });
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
            return Err(DaemonError::UnexpectedProtocolResponse {
                reason: format!(
                    "mysql_tzinfo_to_sql failed with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        // The converter emits a transaction with session variables and unqualified table names.
        let script = String::from_utf8(output.stdout).map_err(io::Error::other)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(script))
            .execute(self)
            .await?;
        Ok(())
    }
}

fn initialize_data_dir_if_missing(
    executable: &Utf8Path,
    data_dir: &Utf8Path,
    artifact_path: &Utf8Path,
) -> Result<(), DaemonError> {
    if path_exists(&data_dir.join("mysql"))? {
        return Ok(());
    }

    create_dir_all(data_dir)?;
    run_initialize_insecure(executable, data_dir, artifact_path)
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

    Err(DaemonError::UnexpectedProtocolResponse {
        reason: format!("mysqld initialization failed with status {status}"),
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "MySQL adapter owns direct data directory creation before mysqld initialization"
)]
fn create_dir_all(path: &Utf8Path) -> Result<(), DaemonError> {
    std::fs::create_dir_all(path).map_err(Into::into)
}

#[expect(
    clippy::disallowed_methods,
    reason = "MySQL adapter checks whether the MySQL system database directory exists"
)]
fn path_exists(path: &Utf8Path) -> Result<bool, DaemonError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(source.into()),
    }
}
