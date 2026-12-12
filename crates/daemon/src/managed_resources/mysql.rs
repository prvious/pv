use std::collections::BTreeMap;
use std::io;

use camino::Utf8Path;
use state::{Database, EnvContextValues, PvPaths, ResourceAllocationRecord};

#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use tokio::net::TcpStream;
#[cfg(test)]
use tokio::sync::Mutex;

use super::{
    ManagedResourceAllocationFuture, ManagedResourcePortSpec, ManagedResourcePreparationFuture,
    ManagedResourceReadiness, ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext,
    RESOURCE_HOST, sql,
};
#[cfg(test)]
use super::{ManagedResourceInstallOptions, ManagedResourceRuntimeCatalog};
use crate::{DaemonError, ProcessSpec};

pub(crate) const RESOURCE_NAME: &str = "mysql";
const MYSQL_PORT_NAME: &str = "mysql";
const PORTS: &[ManagedResourcePortSpec] = &[ManagedResourcePortSpec {
    name: MYSQL_PORT_NAME,
    preferred_port: 3306,
}];

#[derive(Clone, Debug)]
pub(crate) struct MysqlRuntimeAdapter {
    admin: MysqlAdmin,
    ports: &'static [ManagedResourcePortSpec],
}

#[derive(Clone, Debug)]
enum MysqlAdmin {
    Production,
    #[cfg(test)]
    Recording(RecordingMysqlAdmin),
}

#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(crate) struct RecordingMysqlAdmin {
    inner: Arc<Mutex<sql::RecordingSqlAdmin>>,
}

impl MysqlRuntimeAdapter {
    pub(crate) fn new() -> Self {
        Self {
            admin: MysqlAdmin::Production,
            ports: PORTS,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_recording_admin(admin: RecordingMysqlAdmin) -> Result<Self, DaemonError> {
        let preferred_port = available_test_port()?;
        let ports = Box::leak(Box::new([ManagedResourcePortSpec {
            name: MYSQL_PORT_NAME,
            preferred_port,
        }]));

        Ok(Self {
            admin: MysqlAdmin::Recording(admin),
            ports,
        })
    }
}

impl ManagedResourceRuntimeAdapter for MysqlRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        RESOURCE_NAME
    }

    fn artifact_adapter(&self) -> Result<resources::RuntimeArtifactAdapter, DaemonError> {
        resources::mysql_adapter().map_err(Into::into)
    }

    fn port_specs(&self) -> &'static [ManagedResourcePortSpec] {
        self.ports
    }

    fn prepare_runtime<'a>(
        &'a self,
        _paths: &'a PvPaths,
        context: &'a ManagedResourceRuntimeContext,
    ) -> ManagedResourcePreparationFuture<'a> {
        Box::pin(async move {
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
        })
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec, DaemonError> {
        let adapter = self.artifact_adapter()?;
        let mysql_port = required_mysql_port(context)?;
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

        Ok(ProcessSpec {
            name: format!("{}-{}", context.resource_name, context.track),
            command: adapter.executable_path(&context.artifact_path),
            arguments: vec![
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
            private_environment: BTreeMap::new(),
            config_path,
            config_fingerprint: None,
            log_path: paths.resource_log(&context.resource_name, &context.track),
            metadata_path: paths.resource_runtime_metadata(&context.resource_name, &context.track),
            resource_name: context.resource_name.clone(),
            track: context.track.clone(),
        })
    }

    fn readiness(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ManagedResourceReadiness, DaemonError> {
        let admin = self.admin.clone();
        let port = required_mysql_port(context)?;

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
            sql::SqlEngine::Mysql,
            required_mysql_port(context)?,
            None,
        ))
    }

    fn reconcile_allocations<'a>(
        &'a self,
        _paths: &'a PvPaths,
        database: &'a mut Database,
        context: &'a ManagedResourceRuntimeContext,
        _resource_env: &'a EnvContextValues,
        allocations: &'a [ResourceAllocationRecord],
    ) -> ManagedResourceAllocationFuture<'a> {
        Box::pin(async move {
            let port = required_mysql_port(context)?;

            let requests = allocations
                .iter()
                .map(|allocation| sql::SqlAllocationRequest {
                    project_id: &allocation.project_id,
                    resource_name: RESOURCE_NAME,
                    track: &allocation.track,
                    allocation_name: &allocation.allocation_name,
                    engine: sql::SqlEngine::Mysql,
                    port,
                });
            match &self.admin {
                MysqlAdmin::Production => {
                    ensure_time_zones(port, &context.artifact_path).await?;
                    for request in requests {
                        sql::ensure_database_allocation(database, request).await?;
                    }
                }
                #[cfg(test)]
                MysqlAdmin::Recording(admin) => {
                    for request in requests {
                        admin.ensure_database_allocation(database, request).await?;
                    }
                }
            }

            Ok(())
        })
    }

    fn delete_allocation<'a>(
        &'a self,
        context: &'a ManagedResourceRuntimeContext,
        _resource_env: &'a EnvContextValues,
        generated_name: &'a str,
    ) -> ManagedResourceAllocationFuture<'a> {
        Box::pin(async move {
            let port = required_mysql_port(context)?;

            self.admin
                .drop_database_if_exists(port, generated_name)
                .await
        })
    }
}

impl MysqlAdmin {
    async fn ping_admin(&self, port: u16) -> Result<(), DaemonError> {
        match self {
            Self::Production => sql::ping_admin(sql::SqlEngine::Mysql, port).await,
            #[cfg(test)]
            Self::Recording(admin) => admin.ping_admin(port).await,
        }
    }

    async fn drop_database_if_exists(&self, port: u16, database: &str) -> Result<(), DaemonError> {
        match self {
            Self::Production => {
                sql::drop_database_if_exists(sql::SqlEngine::Mysql, port, database).await
            }
            #[cfg(test)]
            Self::Recording(admin) => admin.drop_database_if_exists(database).await,
        }
    }
}

#[cfg(test)]
impl RecordingMysqlAdmin {
    pub(crate) async fn operations(
        &self,
    ) -> Result<Vec<sql::RecordedSqlAdminOperation>, DaemonError> {
        let admin = self.inner.lock().await;

        Ok(admin.operations().to_vec())
    }

    async fn ping_admin(&self, port: u16) -> Result<(), DaemonError> {
        let _stream = TcpStream::connect((RESOURCE_HOST, port)).await?;

        Ok(())
    }

    async fn ensure_database_allocation(
        &self,
        database: &mut Database,
        request: sql::SqlAllocationRequest<'_>,
    ) -> Result<(), DaemonError> {
        let mut admin = self.inner.lock().await;

        sql::ensure_database_allocation_for_test(database, &mut admin, request).await
    }

    async fn drop_database_if_exists(&self, database: &str) -> Result<(), DaemonError> {
        let mut admin = self.inner.lock().await;

        admin.drop_database_if_exists(sql::SqlEngine::Mysql, database)
    }
}

#[cfg(test)]
pub(crate) fn mysql_runtime_catalog_with_recording_admin(
    manifest_url: &str,
    admin: RecordingMysqlAdmin,
) -> Result<ManagedResourceRuntimeCatalog, DaemonError> {
    Ok(ManagedResourceRuntimeCatalog::with_adapter(
        ManagedResourceInstallOptions {
            manifest_url: manifest_url.to_string(),
            target_platform: resources::TargetPlatform::current()?,
        },
        MysqlRuntimeAdapter::with_recording_admin(admin)?,
    ))
}

#[cfg(test)]
fn available_test_port() -> Result<u16, DaemonError> {
    Ok(pv_fake::port().map_err(io::Error::other)?)
}

fn required_mysql_port(context: &ManagedResourceRuntimeContext) -> Result<u16, DaemonError> {
    context.ports.get(MYSQL_PORT_NAME).copied().ok_or_else(|| {
        DaemonError::ManagedResourcePortMissing {
            resource: context.resource_name.clone(),
            track: context.track.clone(),
            port: MYSQL_PORT_NAME.to_string(),
        }
    })
}

// Reconcile existing data directories too. Readiness also runs on read-only health scans.
#[expect(
    clippy::disallowed_types,
    reason = "MySQL adapter runs the artifact's one-shot time zone converter"
)]
async fn ensure_time_zones(port: u16, artifact_path: &Utf8Path) -> Result<(), DaemonError> {
    const ZONE: &str = "SELECT 1 FROM mysql.time_zone_name LIMIT 1";
    let mut connection = sql::mysql_ddl_connection(port).await?;
    if sqlx::query(ZONE)
        .fetch_optional(&mut connection)
        .await?
        .is_some()
    {
        return Ok(());
    }

    let output = tokio::process::Command::new(artifact_path.join("bin/mysql_tzinfo_to_sql"))
        .arg("/usr/share/zoneinfo")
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
        .execute(&mut connection)
        .await?;
    // The converter succeeds even if it found no usable zone files.
    if sqlx::query(ZONE)
        .fetch_optional(&mut connection)
        .await?
        .is_none()
    {
        return Err(DaemonError::UnexpectedProtocolResponse {
            reason: "mysql_tzinfo_to_sql found no time zones in /usr/share/zoneinfo".to_owned(),
        });
    }
    Ok(())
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
