use std::io;
use std::time::Duration;

use async_trait::async_trait;
use camino::Utf8Path;
use platform::clock::{self, Limit};
use sqlx::mysql::{MySqlConnectOptions, MySqlPool};
use sqlx::postgres::{PgConnectOptions, PgPool, PgSslMode};
use sqlx::{Connection, MySqlConnection};
use state::{Database, EnvContextValues, PvPaths, ResourceAllocationRecord, StateError};

use super::{
    ManagedResourceReadiness, ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext,
    RESOURCE_HOST,
    mysql::{self, TimeZoneTables},
    postgres,
};
use crate::{DaemonError, ProcessSpec, structured_log};

const MYSQL_CONNECT_TIMEOUT: Limit = Limit::new("MySQL admin connection", Duration::from_secs(30));

pub(super) const MYSQL_USER: &str = "root";
pub(super) const POSTGRES_USER: &str = "postgres";
pub(super) const PASSWORD: &str = "password";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SqlEngine {
    Mysql,
    Postgres,
}

pub(super) fn sql_env(engine: SqlEngine, port: u16, database: Option<&str>) -> EnvContextValues {
    let scheme = engine.name();
    let username = match engine {
        SqlEngine::Mysql => MYSQL_USER,
        SqlEngine::Postgres => POSTGRES_USER,
    };
    let mut url = format!("{scheme}://{username}:{PASSWORD}@{RESOURCE_HOST}:{port}");
    let mut env = EnvContextValues::from([
        ("host".to_owned(), RESOURCE_HOST.to_owned()),
        ("password".to_owned(), PASSWORD.to_owned()),
        ("port".to_owned(), port.to_string()),
        ("username".to_owned(), username.to_owned()),
    ]);
    if let Some(database) = database {
        url.push('/');
        url.push_str(database);
        env.insert("database".to_owned(), database.to_owned());
    }
    env.insert("url".to_owned(), url);
    env
}

async fn mysql_ddl_connection(port: u16) -> Result<MySqlConnection, DaemonError> {
    let mut connection = clock::timeout(
        &MYSQL_CONNECT_TIMEOUT,
        MySqlConnection::connect_with(&mysql_options(port).database("mysql")),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MySQL admin connection timed out"))??;
    // An open transaction can block even CREATE DATABASE IF NOT EXISTS. MySQL's default
    // metadata lock wait is a year, which would hold up every daemon job.
    sqlx::query("SET SESSION lock_wait_timeout = 10")
        .execute(&mut connection)
        .await?;
    Ok(connection)
}

#[derive(Clone, Copy)]
pub(super) enum DatabaseAction {
    Create,
    Drop,
}

impl DatabaseAction {
    pub(super) fn statement(self, engine: SqlEngine, name: &str) -> Result<String, DaemonError> {
        if !state::identity::is_ascii_word(name) {
            return Err(DaemonError::InvalidSqlIdentifier {
                identifier: name.to_owned(),
            });
        }
        Ok(match (engine, self) {
            (SqlEngine::Mysql, Self::Create) => format!("CREATE DATABASE IF NOT EXISTS `{name}`"),
            (SqlEngine::Mysql, Self::Drop) => format!("DROP DATABASE IF EXISTS `{name}`"),
            (SqlEngine::Postgres, Self::Create) => format!(r#"CREATE DATABASE "{name}""#),
            // End open sessions, such as a running app's, which would otherwise block the drop.
            (SqlEngine::Postgres, Self::Drop) => {
                format!(r#"DROP DATABASE IF EXISTS "{name}" WITH (FORCE)"#)
            }
        })
    }
}

/// Administrative operations on the running server. Runtime setup and allocation
/// bookkeeping stay in the adapter, including when a test records these operations.
pub(super) trait SqlAdmin: Clone + Send + Sync + 'static {
    fn engine(&self) -> SqlEngine;
    fn ping_admin(self, port: u16) -> impl Future<Output = Result<(), DaemonError>> + Send;
    fn ensure_time_zones(
        &self,
        port: u16,
        artifact_path: &Utf8Path,
    ) -> impl Future<Output = Result<(), DaemonError>> + Send;
    fn execute(
        &self,
        port: u16,
        action: DatabaseAction,
        database: &str,
    ) -> impl Future<Output = Result<(), DaemonError>> + Send;
}

impl SqlAdmin for SqlEngine {
    fn engine(&self) -> SqlEngine {
        *self
    }

    async fn ping_admin(self, port: u16) -> Result<(), DaemonError> {
        match self {
            SqlEngine::Mysql => {
                let pool = MySqlPool::connect_with(mysql_options(port)).await?;
                sqlx::query("SELECT 1").execute(&pool).await?;
            }
            SqlEngine::Postgres => {
                let pool = PgPool::connect_with(postgres_options(port)).await?;
                sqlx::query("SELECT 1").execute(&pool).await?;
            }
        }

        Ok(())
    }

    async fn ensure_time_zones(
        &self,
        port: u16,
        artifact_path: &Utf8Path,
    ) -> Result<(), DaemonError> {
        match self {
            Self::Postgres => Ok(()),
            Self::Mysql => {
                mysql_ddl_connection(port)
                    .await?
                    .ensure_time_zones(artifact_path)
                    .await
            }
        }
    }

    async fn execute(
        &self,
        port: u16,
        action: DatabaseAction,
        name: &str,
    ) -> Result<(), DaemonError> {
        let statement = sqlx::AssertSqlSafe(action.statement(*self, name)?);
        match self {
            SqlEngine::Mysql => {
                sqlx::query(statement)
                    .execute(&mut mysql_ddl_connection(port).await?)
                    .await?;
            }
            SqlEngine::Postgres => {
                let pool = PgPool::connect_with(postgres_options(port)).await?;
                if matches!(action, DatabaseAction::Create)
                    && sqlx::query("SELECT 1 FROM pg_database WHERE datname = $1")
                        .bind(name)
                        .fetch_optional(&pool)
                        .await?
                        .is_some()
                {
                    return Ok(());
                }
                sqlx::query(statement).execute(&pool).await?;
            }
        }
        Ok(())
    }
}

pub(super) struct SqlRuntimeAdapter<Admin> {
    admin: Admin,
    ports: [(&'static str, u16); 1],
}

impl SqlEngine {
    fn name(self) -> &'static str {
        match self {
            Self::Mysql => "mysql",
            Self::Postgres => "postgres",
        }
    }

    pub(super) fn adapter(self) -> SqlRuntimeAdapter<Self> {
        let port = match self {
            Self::Mysql => 3306,
            Self::Postgres => 5432,
        };
        SqlRuntimeAdapter::new(self, port)
    }
}

impl<Admin: SqlAdmin> SqlRuntimeAdapter<Admin> {
    pub(super) fn new(admin: Admin, port: u16) -> Self {
        let name = admin.engine().name();
        Self {
            admin,
            ports: [(name, port)],
        }
    }
}

#[async_trait]
impl<Admin: SqlAdmin> ManagedResourceRuntimeAdapter for SqlRuntimeAdapter<Admin> {
    fn resource_name(&self) -> &'static str {
        self.admin.engine().name()
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        &self.ports
    }

    async fn prepare_runtime(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<(), DaemonError> {
        let engine = self.admin.engine();
        let paths = paths.clone();
        let context = context.clone();
        tokio::task::spawn_blocking(move || match engine {
            SqlEngine::Mysql => mysql::prepare_runtime(&context),
            SqlEngine::Postgres => postgres::prepare_runtime(&paths, &context),
        })
        .await?
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec, DaemonError> {
        match self.admin.engine() {
            SqlEngine::Mysql => mysql::build_process_spec(paths, context),
            SqlEngine::Postgres => postgres::build_process_spec(paths, context),
        }
    }

    fn readiness(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ManagedResourceReadiness, DaemonError> {
        let admin = self.admin.clone();
        let port = context.required_port(self.resource_name())?;
        let name = match admin.engine() {
            SqlEngine::Mysql => "mysql-admin",
            SqlEngine::Postgres => "sql:postgres:admin",
        };
        Ok(ManagedResourceReadiness::async_check(name, move || {
            Box::pin(admin.clone().ping_admin(port))
        }))
    }

    fn resource_env(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<EnvContextValues, DaemonError> {
        Ok(sql_env(
            self.admin.engine(),
            context.required_port(self.resource_name())?,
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
        let port = context.required_port(self.resource_name())?;
        // Check MySQL's named zones here, including on existing data directories, so
        // health stays read-only and hosts without zone data still get their databases.
        if let Err(error) = self
            .admin
            .ensure_time_zones(port, &context.artifact_path)
            .await
        {
            structured_log::mysql_time_zones_not_loaded(paths, &context.track, &error.to_string());
        }

        for requested in allocations {
            // Provision only the current allocation on this track. Another project apply
            // may have changed it while the database server was starting.
            let allocation = database
                .resource_allocations(&requested.project_id, &requested.resource_name)?
                .into_iter()
                .find(|record| {
                    record.track == requested.track
                        && record.allocation_name == requested.allocation_name
                })
                .ok_or_else(|| StateError::ResourceAllocationNotFound {
                    project_id: requested.project_id.clone(),
                    resource: requested.resource_name.clone(),
                    allocation: requested.allocation_name.clone(),
                })?;
            self.admin
                .execute(port, DatabaseAction::Create, &allocation.generated_name)
                .await?;
            let env = sql_env(self.admin.engine(), port, Some(&allocation.generated_name));
            database.reconcile_allocation_env(&allocation, &env)?;
        }
        Ok(())
    }

    async fn delete_allocation(
        &self,
        context: &ManagedResourceRuntimeContext,
        generated_name: &str,
    ) -> Result<(), DaemonError> {
        let port = context.required_port(self.resource_name())?;
        self.admin
            .execute(port, DatabaseAction::Drop, generated_name)
            .await
    }
}

fn mysql_options(port: u16) -> MySqlConnectOptions {
    MySqlConnectOptions::new()
        .host(RESOURCE_HOST)
        .port(port)
        .username(MYSQL_USER)
        .password(PASSWORD)
}

pub(super) fn postgres_options(port: u16) -> PgConnectOptions {
    PgConnectOptions::new()
        .host(RESOURCE_HOST)
        .port(port)
        .username(POSTGRES_USER)
        .password(PASSWORD)
        .database("postgres")
        .ssl_mode(PgSslMode::Disable)
        .application_name("pv")
}

#[cfg(test)]
mod tests {
    use super::{DatabaseAction, SqlAdmin, SqlEngine, postgres_options};
    use crate::{DaemonError, test_host::run_test_with_env};
    use anyhow::Result;
    use sqlx::postgres::PgSslMode;

    #[test]
    fn postgres_admin_options_ignore_ambient_ssl_env() -> Result<()> {
        run_test_with_env(
            "managed_resources::sql::tests::postgres_options_inner",
            [
                ("PGSSLMODE", "require"),
                ("PGSSLROOTCERT", "/tmp/hostile-root.pem"),
                ("PGSSLCERT", "/tmp/hostile-client.pem"),
                ("PGSSLKEY", "/tmp/hostile-client.key"),
                ("PGAPPNAME", "hostile-app"),
            ],
        )
    }

    #[test]
    #[ignore = "run by the parent with a controlled PostgreSQL environment"]
    fn postgres_options_inner() {
        let options = postgres_options(5432);

        assert!(matches!(options.get_ssl_mode(), PgSslMode::Disable));
        assert_eq!(options.get_application_name(), Some("pv"));
    }

    #[tokio::test]
    async fn rejects_unsafe_database_identifier_before_connecting() {
        for engine in [SqlEngine::Mysql, SqlEngine::Postgres] {
            for action in [DatabaseAction::Create, DatabaseAction::Drop] {
                let result = engine.execute(0, action, "bad-name").await;
                assert!(
                    matches!(result, Err(DaemonError::InvalidSqlIdentifier { identifier }) if identifier == "bad-name")
                );
            }
        }
    }
}
