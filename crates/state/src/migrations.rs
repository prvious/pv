use std::collections::BTreeMap;

use rusqlite::{Connection, Transaction, params};

use crate::{PvPaths, StateError, backup};

const CORE_SCHEMA_SQL: &str = include_str!("sql/001_core_state_schema.sql");
const MANAGED_RESOURCE_REMOVAL_INTENT_SQL: &str =
    include_str!("sql/002_managed_resource_removal_intent.sql");
const PROJECT_PRIMARY_HOSTNAME_UPDATES_SQL: &str =
    include_str!("sql/003_project_primary_hostname_updates.sql");
const PROJECT_ORIGINAL_PATH_SQL: &str = include_str!("sql/004_project_original_path.sql");
const PROJECT_RESOURCE_REQUIREMENTS_SQL: &str =
    include_str!("sql/005_project_resource_requirements.sql");
const GLOBAL_PHP_DEFAULT_SQL: &str = include_str!("sql/006_global_php_default.sql");
const RESOURCE_PORT_ROLES_SQL: &str = include_str!("sql/007_resource_port_roles.sql");
const PROJECT_PHP_RUNTIME_EXTENSIONS_SQL: &str =
    include_str!("sql/008_project_php_runtime_extensions.sql");
const PROJECT_MODE_AND_SLUG_SQL: &str = include_str!("sql/009_project_mode_and_slug.sql");
const JOB_DIAGNOSTIC_OUTCOMES_SQL: &str = include_str!("sql/010_job_diagnostic_outcomes.sql");
const REMOVE_ADMIN_PORTS_SQL: &str = include_str!("sql/011_remove_admin_ports.sql");
const POSTGRES_TRACK_PRELOAD_LIBRARIES_SQL: &str =
    include_str!("sql/012_postgres_track_preload_libraries.sql");
const RETIRED_RESOURCE_ALLOCATIONS_SQL: &str =
    include_str!("sql/013_retired_resource_allocations.sql");
const DISCOVERED_WORKTREES_SQL: &str = include_str!("sql/014_discovered_worktrees.sql");
const PROJECT_FIRST_RECONCILED_AT_SQL: &str =
    include_str!("sql/015_project_first_reconciled_at.sql");
const PENDING_CLEANUPS_SQL: &str = include_str!("sql/016_pending_cleanups.sql");
const HOOK_APPROVALS_SQL: &str = include_str!("sql/017_hook_approvals.sql");
const REMOVE_GATEWAY_PORTS_SQL: &str = include_str!("sql/018_remove_gateway_ports.sql");
const PROJECT_PROXY_PORT_SQL: &str = include_str!("sql/019_project_proxy_port.sql");

pub(crate) const DEFAULT_MIGRATIONS: &[Migration] = &[
    Migration::new(1, "core_state_schema", CORE_SCHEMA_SQL),
    Migration::new(
        2,
        "managed_resource_removal_intent",
        MANAGED_RESOURCE_REMOVAL_INTENT_SQL,
    ),
    Migration::new(
        3,
        "project_primary_hostname_updates",
        PROJECT_PRIMARY_HOSTNAME_UPDATES_SQL,
    ),
    Migration::new(4, "project_original_path", PROJECT_ORIGINAL_PATH_SQL),
    Migration::new(
        5,
        "project_resource_requirements",
        PROJECT_RESOURCE_REQUIREMENTS_SQL,
    ),
    Migration::new(6, "global_php_default", GLOBAL_PHP_DEFAULT_SQL),
    Migration::new(7, "resource_port_roles", RESOURCE_PORT_ROLES_SQL),
    Migration::new(
        8,
        "project_php_runtime_extensions",
        PROJECT_PHP_RUNTIME_EXTENSIONS_SQL,
    ),
    Migration::new(9, "project_mode_and_slug", PROJECT_MODE_AND_SLUG_SQL),
    Migration::new(10, "job_diagnostic_outcomes", JOB_DIAGNOSTIC_OUTCOMES_SQL),
    Migration::new(11, "remove_admin_ports", REMOVE_ADMIN_PORTS_SQL),
    // PV no longer uses postgres_track_preload_libraries. Drop it in a new migration
    // once no release PV can roll back to reads it. PV 0.3.1 reads it during
    // PostgreSQL startup and health checks.
    Migration::new(
        12,
        "postgres_track_preload_libraries",
        POSTGRES_TRACK_PRELOAD_LIBRARIES_SQL,
    ),
    Migration::new(
        13,
        "retired_resource_allocations",
        RETIRED_RESOURCE_ALLOCATIONS_SQL,
    ),
    Migration::new(14, "discovered_worktrees", DISCOVERED_WORKTREES_SQL),
    Migration::new(
        15,
        "project_first_reconciled_at",
        PROJECT_FIRST_RECONCILED_AT_SQL,
    ),
    Migration::new(16, "pending_cleanups", PENDING_CLEANUPS_SQL),
    Migration::new(17, "hook_approvals", HOOK_APPROVALS_SQL),
    Migration::new(18, "remove_gateway_ports", REMOVE_GATEWAY_PORTS_SQL),
    Migration::new(19, "project_proxy_port", PROJECT_PROXY_PORT_SQL),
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
) -> Result<(), StateError> {
    let applied_migrations = applied_migrations(connection)?;
    validate_applied_migration_names(&applied_migrations, migrations)?;
    let pending = migrations
        .iter()
        .filter(|migration| !applied_migrations.contains_key(&migration.version))
        .copied()
        .collect::<Vec<_>>();

    if pending.is_empty() {
        ensure_migration_table(connection)?;
        return Ok(());
    }

    if database_existed {
        backup::database(paths, |backup_path| {
            connection.execute("VACUUM main INTO ?1", params![backup_path.as_str()])?;
            Ok(())
        })?;
    }

    let transaction = connection.transaction()?;
    transaction.execute_batch(MIGRATION_TABLE_SQL)?;

    for migration in pending {
        apply_migration(&transaction, migration)?;
    }

    transaction.commit()?;

    Ok(())
}

/// Whether `connection` still lacks any of `migrations`.
pub(crate) fn pending(
    connection: &Connection,
    migrations: &[Migration],
) -> Result<bool, StateError> {
    let applied_migrations = applied_migrations(connection)?;
    validate_applied_migration_names(&applied_migrations, migrations)?;

    Ok(migrations
        .iter()
        .any(|migration| !applied_migrations.contains_key(&migration.version)))
}

fn validate_applied_migration_names(
    applied_migrations: &BTreeMap<i64, String>,
    migrations: &[Migration],
) -> Result<(), StateError> {
    for migration in migrations {
        if let Some(actual) = applied_migrations.get(&migration.version)
            && actual.as_str() != migration.name
        {
            return Err(StateError::MigrationNameMismatch {
                version: migration.version,
                expected: migration.name,
                actual: actual.clone(),
            });
        }
    }

    Ok(())
}

fn ensure_migration_table(connection: &Connection) -> Result<(), StateError> {
    connection.execute_batch(MIGRATION_TABLE_SQL)?;

    Ok(())
}

const MIGRATION_TABLE_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS pv_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at TEXT NOT NULL
);
"#;

fn apply_migration(transaction: &Transaction<'_>, migration: Migration) -> Result<(), StateError> {
    transaction
        .execute_batch(migration.sql)
        .map_err(|source| StateError::MigrationFailed {
            version: migration.version,
            name: migration.name,
            source,
        })?;
    transaction
        .execute(
            "INSERT INTO pv_migrations (version, name, applied_at) VALUES (?1, ?2, datetime('now'))",
            params![migration.version, migration.name],
        )
        .map_err(|source| StateError::MigrationFailed {
            version: migration.version,
            name: migration.name,
            source,
        })?;

    Ok(())
}

fn applied_migrations(connection: &Connection) -> Result<BTreeMap<i64, String>, StateError> {
    if !table_exists(connection, "pv_migrations")? {
        return Ok(BTreeMap::new());
    }

    let mut statement = connection.prepare("SELECT version, name FROM pv_migrations")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut migrations = BTreeMap::new();

    for row in rows {
        let (version, name) = row?;
        migrations.insert(version, name);
    }

    Ok(migrations)
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool, StateError> {
    let count = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get::<_, i64>(0),
    )?;

    Ok(count > 0)
}
