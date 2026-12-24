use std::collections::BTreeMap;

use rusqlite::{Connection, Transaction, params};

use crate::{PvPaths, Result, StateError, backup};

// Keep the stored version and name tied to the SQL filename at compile time.
macro_rules! migration {
    ($number:literal, $name:literal) => {{
        let Ok(version) = i64::from_str_radix($number, 10) else {
            panic!("migration numbers must be decimal");
        };
        Migration::new(
            version,
            $name,
            include_str!(concat!("sql/", $number, "_", $name, ".sql")),
        )
    }};
}

pub const DEFAULT_MIGRATIONS: &[Migration] = &[
    migration!("001", "core_state_schema"),
    migration!("002", "managed_resource_removal_intent"),
    migration!("003", "project_primary_hostname_updates"),
    migration!("004", "project_original_path"),
    migration!("005", "project_resource_requirements"),
    migration!("006", "global_php_default"),
    migration!("007", "resource_port_roles"),
    migration!("008", "project_php_runtime_extensions"),
    migration!("009", "project_mode_and_slug"),
    migration!("010", "job_diagnostic_outcomes"),
    migration!("011", "remove_admin_ports"),
    // PV no longer uses postgres_track_preload_libraries. Drop it in a new migration
    // once no release PV can roll back to reads it. PV 0.3.1 reads it during
    // PostgreSQL startup and health checks.
    migration!("012", "postgres_track_preload_libraries"),
    migration!("013", "retired_resource_allocations"),
    migration!("014", "discovered_worktrees"),
    migration!("015", "project_first_reconciled_at"),
    migration!("016", "pending_cleanups"),
    migration!("017", "hook_approvals"),
    migration!("018", "remove_gateway_ports"),
    migration!("019", "project_proxy_port"),
    migration!("020", "release_channel"),
    migration!("021", "cleanup_schedule"),
    migration!("022", "unlinked_projects"),
    migration!("023", "missing_worktrees"),
];

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

impl Migration {
    pub const fn new(version: i64, name: &'static str, sql: &'static str) -> Self {
        Self { version, name, sql }
    }
}

pub(crate) fn run(
    paths: &PvPaths,
    connection: &mut Connection,
    migrations: &[Migration],
    database_existed: bool,
) -> Result<()> {
    let pending = pending(connection, migrations)?;
    if pending.is_empty() {
        connection.execute_batch(MIGRATION_TABLE_SQL)?;
        return Ok(());
    }

    if database_existed {
        backup::database(paths, connection)?;
    }

    let transaction = connection.transaction()?;
    transaction.execute_batch(MIGRATION_TABLE_SQL)?;

    for migration in pending {
        apply_migration(&transaction, migration)?;
    }

    transaction.commit()?;

    Ok(())
}

pub(crate) fn pending(connection: &Connection, migrations: &[Migration]) -> Result<Vec<Migration>> {
    let applied = applied_migrations(connection)?;
    let mut pending = Vec::new();
    for &migration in migrations {
        match applied.get(&migration.version) {
            Some(actual) if actual != migration.name => {
                return Err(StateError::MigrationNameMismatch {
                    version: migration.version,
                    expected: migration.name,
                    actual: actual.clone(),
                });
            }
            Some(_) => {}
            None => pending.push(migration),
        }
    }
    Ok(pending)
}

const MIGRATION_TABLE_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS pv_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at TEXT NOT NULL
);
"#;

fn apply_migration(transaction: &Transaction<'_>, migration: Migration) -> Result<()> {
    let failed = |source| StateError::MigrationFailed {
        version: migration.version,
        name: migration.name,
        source,
    };
    transaction.execute_batch(migration.sql).map_err(failed)?;
    transaction.execute(
        "INSERT INTO pv_migrations (version, name, applied_at) VALUES (?1, ?2, datetime('now'))",
        params![migration.version, migration.name],
    ).map_err(failed)?;
    Ok(())
}

fn applied_migrations(connection: &Connection) -> Result<BTreeMap<i64, String>> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'pv_migrations')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(BTreeMap::new());
    }

    let mut statement = connection.prepare("SELECT version, name FROM pv_migrations")?;
    Ok(statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}
