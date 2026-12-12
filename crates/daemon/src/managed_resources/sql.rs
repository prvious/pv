use std::io;
use std::time::Duration;

use platform::clock::{self, Limit};
use sqlx::mysql::{MySqlConnectOptions, MySqlPool};
use sqlx::postgres::{PgConnectOptions, PgPool, PgSslMode};
use sqlx::{Connection, MySqlConnection};
use state::{
    Database, EnvContextValues, ResourceAllocationRecord, ResourceAllocationStatus, StateError,
};

use super::RESOURCE_HOST;
use crate::DaemonError;

const MYSQL_CONNECT_TIMEOUT: Limit = Limit::new("MySQL admin connection", Duration::from_secs(30));

pub(crate) const MYSQL_USER: &str = "root";
pub(crate) const POSTGRES_USER: &str = "postgres";
pub(crate) const PASSWORD: &str = "password";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SqlEngine {
    Mysql,
    Postgres,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SqlAllocationRequest<'a> {
    pub project_id: &'a str,
    pub resource_name: &'a str,
    pub track: &'a str,
    pub allocation_name: &'a str,
    pub engine: SqlEngine,
    pub port: u16,
}

pub(crate) fn sql_env(engine: SqlEngine, port: u16, database: Option<&str>) -> EnvContextValues {
    let (scheme, username) = match engine {
        SqlEngine::Mysql => ("mysql", MYSQL_USER),
        SqlEngine::Postgres => ("postgres", POSTGRES_USER),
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

pub(crate) async fn ping_admin(engine: SqlEngine, port: u16) -> Result<(), DaemonError> {
    match engine {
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

pub(super) async fn mysql_ddl_connection(port: u16) -> Result<MySqlConnection, DaemonError> {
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

pub(crate) async fn create_database_if_missing(
    engine: SqlEngine,
    port: u16,
    database: &str,
) -> Result<(), DaemonError> {
    let statement = create_database_statement(engine, database)?;

    match engine {
        SqlEngine::Mysql => {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&mut mysql_ddl_connection(port).await?)
                .await?;
        }
        SqlEngine::Postgres => {
            let pool = PgPool::connect_with(postgres_options(port)).await?;
            let exists = sqlx::query("SELECT 1 FROM pg_database WHERE datname = $1")
                .bind(database)
                .fetch_optional(&pool)
                .await?;

            if exists.is_none() {
                sqlx::query(sqlx::AssertSqlSafe(statement))
                    .execute(&pool)
                    .await?;
            }
        }
    }

    Ok(())
}

pub(crate) async fn drop_database_if_exists(
    engine: SqlEngine,
    port: u16,
    database: &str,
) -> Result<(), DaemonError> {
    let statement = drop_database_statement(engine, database)?;

    match engine {
        SqlEngine::Mysql => {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&mut mysql_ddl_connection(port).await?)
                .await?;
        }
        SqlEngine::Postgres => {
            let pool = PgPool::connect_with(postgres_options(port)).await?;
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&pool)
                .await?;
        }
    }

    Ok(())
}

pub(crate) async fn ensure_database_allocation(
    database: &mut Database,
    request: SqlAllocationRequest<'_>,
) -> Result<(), DaemonError> {
    let allocation = desired_database_allocation(database, request)?;

    create_database_if_missing(request.engine, request.port, &allocation.generated_name).await?;
    mark_database_allocation_ready(database, request, allocation)
}

#[cfg(test)]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RecordingSqlAdmin {
    pub(super) operations: Vec<RecordedSqlAdminOperation>,
    pub(super) mysql_time_zones_loaded: bool,
    pub(super) mysql_time_zone_import_fails: bool,
}

#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecordedSqlAdminOperation {
    pub engine: SqlEngine,
    pub database: String,
    pub statement: String,
}

#[cfg(test)]
impl RecordingSqlAdmin {
    pub(crate) fn operations(&self) -> &[RecordedSqlAdminOperation] {
        &self.operations
    }

    async fn create_database_if_missing(
        &mut self,
        engine: SqlEngine,
        database: &str,
    ) -> Result<(), DaemonError> {
        self.operations.push(RecordedSqlAdminOperation {
            engine,
            database: database.to_string(),
            statement: create_database_statement(engine, database)?,
        });

        Ok(())
    }

    pub(crate) fn drop_database_if_exists(
        &mut self,
        engine: SqlEngine,
        database: &str,
    ) -> Result<(), DaemonError> {
        self.operations.push(RecordedSqlAdminOperation {
            engine,
            database: database.to_string(),
            statement: drop_database_statement(engine, database)?,
        });

        Ok(())
    }
}

#[cfg(test)]
pub(crate) async fn ensure_database_allocation_for_test(
    database: &mut Database,
    admin: &mut RecordingSqlAdmin,
    request: SqlAllocationRequest<'_>,
) -> Result<(), DaemonError> {
    let allocation = desired_database_allocation(database, request)?;

    admin
        .create_database_if_missing(request.engine, &allocation.generated_name)
        .await?;

    mark_database_allocation_ready(database, request, allocation)
}

fn desired_database_allocation(
    database: &Database,
    request: SqlAllocationRequest<'_>,
) -> Result<ResourceAllocationRecord, DaemonError> {
    let allocation = database
        .resource_allocations(request.project_id, request.resource_name)?
        .into_iter()
        .find(|allocation| {
            allocation.track == request.track
                && allocation.allocation_name == request.allocation_name
        })
        .ok_or_else(|| StateError::ResourceAllocationNotFound {
            project_id: request.project_id.to_string(),
            resource: request.resource_name.to_string(),
            allocation: request.allocation_name.to_string(),
        })?;

    Ok(allocation)
}

fn mark_database_allocation_ready(
    database: &mut Database,
    request: SqlAllocationRequest<'_>,
    allocation: ResourceAllocationRecord,
) -> Result<(), DaemonError> {
    let env = sql_env(
        request.engine,
        request.port,
        Some(&allocation.generated_name),
    );

    match allocation.status {
        ResourceAllocationStatus::Desired => {
            database.mark_resource_allocation_ready(
                request.project_id,
                request.resource_name,
                request.track,
                request.allocation_name,
                &env,
            )?;
        }
        ResourceAllocationStatus::Ready if allocation.env != env => {
            database.record_resource_allocation_env_context(
                request.project_id,
                request.resource_name,
                request.track,
                request.allocation_name,
                &env,
            )?;
        }
        _ => {}
    }

    Ok(())
}

fn mysql_options(port: u16) -> MySqlConnectOptions {
    MySqlConnectOptions::new()
        .host(RESOURCE_HOST)
        .port(port)
        .username(MYSQL_USER)
        .password(PASSWORD)
}

pub(crate) fn postgres_options(port: u16) -> PgConnectOptions {
    PgConnectOptions::new()
        .host(RESOURCE_HOST)
        .port(port)
        .username(POSTGRES_USER)
        .password(PASSWORD)
        .database("postgres")
        .ssl_mode(PgSslMode::Disable)
        .application_name("pv")
}

fn create_database_statement(engine: SqlEngine, database: &str) -> Result<String, DaemonError> {
    let identifier = quote_database_identifier(engine, database)?;
    let statement = match engine {
        SqlEngine::Mysql => format!("CREATE DATABASE IF NOT EXISTS {identifier}"),
        SqlEngine::Postgres => format!("CREATE DATABASE {identifier}"),
    };

    Ok(statement)
}

fn drop_database_statement(engine: SqlEngine, database: &str) -> Result<String, DaemonError> {
    let identifier = quote_database_identifier(engine, database)?;
    let statement = match engine {
        SqlEngine::Mysql => format!("DROP DATABASE IF EXISTS {identifier}"),
        // `WITH (FORCE)` ends other sessions on the database, such as a running app's, which
        // would otherwise make the drop fail.
        SqlEngine::Postgres => format!("DROP DATABASE IF EXISTS {identifier} WITH (FORCE)"),
    };

    Ok(statement)
}

fn quote_database_identifier(engine: SqlEngine, identifier: &str) -> Result<String, DaemonError> {
    let quote = match engine {
        SqlEngine::Mysql => '`',
        SqlEngine::Postgres => '"',
    };

    quote_ascii_identifier(identifier, quote)
}

fn quote_ascii_identifier(identifier: &str, quote: char) -> Result<String, DaemonError> {
    if identifier.is_empty()
        || !identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(DaemonError::InvalidSqlIdentifier {
            identifier: identifier.to_string(),
        });
    }

    let mut quoted = String::with_capacity(identifier.len() + 2);
    quoted.push(quote);
    quoted.push_str(identifier);
    quoted.push(quote);

    Ok(quoted)
}
