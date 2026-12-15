use std::io;
use std::time::Duration;

use platform::clock::{self, Limit};
use sqlx::mysql::{MySqlConnectOptions, MySqlPool};
use sqlx::postgres::{PgConnectOptions, PgPool, PgSslMode};
use sqlx::{Connection, MySqlConnection};
use state::{Database, EnvContextValues, ResourceAllocationRecord, StateError};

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

pub(super) async fn reconcile_database_allocations<
    F: Future<Output = Result<(), DaemonError>> + Send,
>(
    database: &mut Database,
    allocations: &[ResourceAllocationRecord],
    engine: SqlEngine,
    port: u16,
    create: impl Fn(String) -> F + Send,
) -> Result<(), DaemonError> {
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
        create(allocation.generated_name.clone()).await?;
        let env = sql_env(engine, port, Some(&allocation.generated_name));
        database.reconcile_allocation_env(&allocation, &env)?;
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

pub(super) fn create_database_statement(
    engine: SqlEngine,
    database: &str,
) -> Result<String, DaemonError> {
    let identifier = quote_database_identifier(engine, database)?;
    let statement = match engine {
        SqlEngine::Mysql => format!("CREATE DATABASE IF NOT EXISTS {identifier}"),
        SqlEngine::Postgres => format!("CREATE DATABASE {identifier}"),
    };

    Ok(statement)
}

pub(super) fn drop_database_statement(
    engine: SqlEngine,
    database: &str,
) -> Result<String, DaemonError> {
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

    if identifier.is_empty()
        || !identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(DaemonError::InvalidSqlIdentifier {
            identifier: identifier.to_string(),
        });
    }

    Ok(format!("{quote}{identifier}{quote}"))
}

#[cfg(test)]
mod tests {
    use super::{SqlEngine, create_database_if_missing, postgres_options};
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
        let result = create_database_if_missing(SqlEngine::Mysql, 3306, "bad-name").await;
        assert!(
            matches!(result, Err(DaemonError::InvalidSqlIdentifier { identifier }) if identifier == "bad-name")
        );
    }
}
