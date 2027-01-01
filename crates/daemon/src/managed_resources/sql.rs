use std::io;
use std::time::Duration;

use async_trait::async_trait;
use camino::Utf8Path;
use platform::clock::{self, Limit};
use sqlx::mysql::{MySqlConnectOptions, MySqlPool};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use sqlx::{Connection, MySqlConnection};
use state::{Database, EnvContextValues, PvPaths, ResourceAllocationRecord};

use super::{
    ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, RESOURCE_HOST,
    mysql::{self, TimeZoneTables},
    postgres,
};
use crate::{DaemonError, ProcessSpec, ReadinessCheck, Result, structured_log};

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
    let scheme = engine.resource_name();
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

async fn mysql_ddl_connection(port: u16) -> Result<MySqlConnection> {
    let mut connection = clock::timeout(
        &MYSQL_CONNECT_TIMEOUT,
        MySqlConnection::connect_with(&mysql_options(port).database("mysql")),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MySQL admin connection timed out"))??;
    // A client using the database can block DROP DATABASE. MySQL's default metadata lock wait is
    // a year, which would hold up every daemon job.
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
    pub(super) fn statement(self, engine: SqlEngine, name: &str) -> Result<String> {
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

#[derive(Clone)]
pub(super) struct SqlEndpoint {
    pub(super) port: u16,
    postgres: Option<PgPool>,
}

impl ManagedResourceRuntimeContext {
    pub(super) fn sql_endpoint(&self) -> Result<SqlEndpoint> {
        Ok(SqlEndpoint {
            port: self.required_port(&self.resource_name)?,
            postgres: self.postgres_admin.clone(),
        })
    }
}

impl SqlEndpoint {
    fn postgres(&self) -> PgPool {
        self.postgres
            .clone()
            .unwrap_or_else(|| postgres_admin(self.port))
    }
}

/// Administrative operations on the running server. Runtime setup and allocation
/// bookkeeping stay in the adapter, including when a test records these operations.
pub(super) trait SqlAdmin: Clone + Send + Sync + 'static {
    fn engine(&self) -> SqlEngine;
    fn ping_admin(self, server: SqlEndpoint) -> impl Future<Output = Result<()>> + Send;
    fn ensure_time_zones(
        &self,
        port: u16,
        artifact_path: &Utf8Path,
    ) -> impl Future<Output = Result<()>> + Send;
    fn execute(
        &self,
        server: &SqlEndpoint,
        action: DatabaseAction,
        database: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// The name of every database on the server, as the server spells it.
    fn databases(&self, server: &SqlEndpoint) -> impl Future<Output = Result<Vec<String>>> + Send;
}

impl SqlAdmin for SqlEngine {
    fn engine(&self) -> SqlEngine {
        *self
    }

    async fn ping_admin(self, server: SqlEndpoint) -> Result<()> {
        match self {
            SqlEngine::Mysql => {
                let pool = MySqlPool::connect_with(mysql_options(server.port)).await?;
                sqlx::query("SELECT 1").execute(&pool).await?;
            }
            SqlEngine::Postgres => {
                let pool = server.postgres();
                sqlx::query("SELECT 1").execute(&pool).await?;
            }
        }

        Ok(())
    }

    async fn ensure_time_zones(&self, port: u16, artifact_path: &Utf8Path) -> Result<()> {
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
        server: &SqlEndpoint,
        action: DatabaseAction,
        name: &str,
    ) -> Result<()> {
        let statement = sqlx::AssertSqlSafe(action.statement(*self, name)?);
        if matches!(action, DatabaseAction::Drop) {
            return self.drop_database(server, statement).await;
        }
        match self {
            SqlEngine::Mysql => {
                let mut connection = mysql_ddl_connection(server.port).await?;
                // An import, a migration or an open transaction can block even CREATE DATABASE IF NOT
                // EXISTS, and every other Project waits for this one.
                if matches!(action, DatabaseAction::Create)
                    && sqlx::query(
                        "SELECT 1 FROM information_schema.schemata WHERE schema_name = ?",
                    )
                    .bind(name)
                    .fetch_optional(&mut connection)
                    .await?
                    .is_some()
                {
                    return Ok(());
                }
                sqlx::query(statement).execute(&mut connection).await?;
            }
            SqlEngine::Postgres => {
                let pool = server.postgres();
                if sqlx::query("SELECT 1 FROM pg_database WHERE datname = $1")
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

    async fn databases(&self, server: &SqlEndpoint) -> Result<Vec<String>> {
        Ok(match self {
            SqlEngine::Mysql => {
                sqlx::query_scalar("SELECT schema_name FROM information_schema.schemata")
                    .fetch_all(&mut mysql_ddl_connection(server.port).await?)
                    .await?
            }
            SqlEngine::Postgres => {
                sqlx::query_scalar("SELECT datname FROM pg_database")
                    .fetch_all(&server.postgres())
                    .await?
            }
        })
    }
}

impl SqlEngine {
    /// Runs a `DROP DATABASE` that gives up soon when a client blocks it, because every other job
    /// waits meanwhile. The server enforces the limit, so the statement doesn't run on without PV.
    async fn drop_database(
        self,
        server: &SqlEndpoint,
        statement: sqlx::AssertSqlSafe<String>,
    ) -> Result<()> {
        match self {
            Self::Mysql => {
                let mut connection = mysql_ddl_connection(server.port).await?;
                // In seconds, for each lock another client's open transaction holds.
                sqlx::query("SET SESSION lock_wait_timeout = 1")
                    .execute(&mut connection)
                    .await?;
                sqlx::query(statement).execute(&mut connection).await?;
            }
            Self::Postgres => {
                let mut connection = server.postgres().acquire().await?;
                // Postgres writes out its cache and then waits until every session on the server
                // has noticed the drop. A session whose client stopped reading a result never does.
                // Writing a full cache takes up to a second, more on a slow disk. It goes on after
                // the statement ends, so the next attempt has less to write.
                sqlx::query("SET statement_timeout = '5s'")
                    .execute(&mut *connection)
                    .await?;
                let dropped = sqlx::query(statement).execute(&mut *connection).await;
                // The next Project's CREATE DATABASE may use this connection.
                let reset = sqlx::query("RESET statement_timeout")
                    .execute(&mut *connection)
                    .await;
                dropped.and(reset)?;
            }
        }
        Ok(())
    }

    fn port_spec(self) -> &'static (&'static str, u16) {
        match self {
            Self::Mysql => &("mysql", 3306),
            Self::Postgres => &("postgres", 5432),
        }
    }
}

#[async_trait]
impl<Admin: SqlAdmin> ManagedResourceRuntimeAdapter for Admin {
    fn resource_name(&self) -> &'static str {
        self.engine().port_spec().0
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        std::slice::from_ref(self.engine().port_spec())
    }

    async fn prepare_runtime(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<()> {
        // Spawn on the same task as the other tracks' monitors, then await the slow work.
        // Concurrent spawns on separate threads can leak a new output pipe into a monitor
        // on macOS, leaving the initializer waiting for EOF until that monitor exits.
        match self.engine() {
            SqlEngine::Mysql => mysql::prepare_runtime(context).await,
            SqlEngine::Postgres => postgres::prepare_runtime(paths, context).await,
        }
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec> {
        match self.engine() {
            SqlEngine::Mysql => mysql::build_process_spec(paths, context),
            SqlEngine::Postgres => postgres::build_process_spec(paths, context),
        }
    }

    fn readiness(&self, context: &ManagedResourceRuntimeContext) -> Result<ReadinessCheck> {
        let admin = self.clone();
        let server = context.sql_endpoint()?;
        let name = match admin.engine() {
            SqlEngine::Mysql => "mysql-admin",
            SqlEngine::Postgres => "sql:postgres:admin",
        };
        Ok(ReadinessCheck::admin(name, move || {
            Box::pin(admin.clone().ping_admin(server.clone()))
        }))
    }

    fn resource_env(&self, context: &ManagedResourceRuntimeContext) -> Result<EnvContextValues> {
        Ok(sql_env(
            self.engine(),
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
    ) -> Result<()> {
        let server = context.sql_endpoint()?;
        // Check MySQL's named zones here, including on existing data directories, so
        // health stays read-only and hosts without zone data still get their databases.
        if let Err(error) = self
            .ensure_time_zones(server.port, &context.artifact_path)
            .await
        {
            structured_log::mysql_time_zones_not_loaded(paths, &context.track, &error.to_string());
        }

        for requested in allocations {
            // Provision only the current allocation on this track. Another project apply
            // may have changed it while the database server was starting.
            let allocation = database.resource_allocation(
                &requested.project_id,
                &requested.resource_name,
                &requested.allocation_name,
                Some(&requested.track),
            )?;
            self.execute(&server, DatabaseAction::Create, &allocation.generated_name)
                .await?;
            let env = sql_env(self.engine(), server.port, Some(&allocation.generated_name));
            database.reconcile_allocation_env(&allocation, &env)?;
        }
        Ok(())
    }

    async fn delete_allocation(
        &self,
        context: &ManagedResourceRuntimeContext,
        generated_name: &str,
        other_names: &[String],
    ) -> Result<()> {
        let server = context.sql_endpoint()?;
        // Drop the copies first. If one fails, the database's own cleanup stays queued and the
        // next run finds the copies that are left.
        for database in self.databases(&server).await? {
            if is_test_copy(&database, generated_name)
                && !other_names
                    .iter()
                    .any(|other| database == *other || is_test_copy(&database, other))
            {
                self.execute(&server, DatabaseAction::Drop, &database)
                    .await?;
            }
        }
        self.execute(&server, DatabaseAction::Drop, generated_name)
            .await
    }
}

/// Whether `database` is named like a copy of `name` that a parallel test runner made:
/// `<name>_<N>` or `<name>_test_<N>`, where `N` is one or two digits. Anything looser could be a
/// database the user made, such as `<name>_2025`. Generated names are lowercase, so comparing
/// exact bytes also leaves alone a name that only MySQL's collation would call equal.
fn is_test_copy(database: &str, name: &str) -> bool {
    database
        .strip_prefix(name)
        .map(|suffix| suffix.strip_prefix("_test").unwrap_or(suffix))
        .and_then(|suffix| suffix.strip_prefix('_'))
        .is_some_and(|number| {
            matches!(number.len(), 1 | 2) && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn mysql_options(port: u16) -> MySqlConnectOptions {
    MySqlConnectOptions::new()
        .host(RESOURCE_HOST)
        .port(port)
        .username(MYSQL_USER)
        .password(PASSWORD)
}

pub(super) fn postgres_admin(port: u16) -> PgPool {
    // SQLx checks the idle connection before each acquisition. The server may
    // disconnect it while other tracks are still starting.
    PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(postgres_options(port))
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
    use super::{DatabaseAction, SqlAdmin, SqlEndpoint, SqlEngine, postgres_options};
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
        let server = SqlEndpoint {
            port: 0,
            postgres: None,
        };
        for engine in [SqlEngine::Mysql, SqlEngine::Postgres] {
            for action in [DatabaseAction::Create, DatabaseAction::Drop] {
                let result = engine.execute(&server, action, "bad-name").await;
                assert!(
                    matches!(result, Err(DaemonError::InvalidSqlIdentifier { identifier }) if identifier == "bad-name")
                );
            }
        }
    }
}
