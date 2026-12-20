use std::io::Write as _;

use camino::Utf8Path;
use platform::clock;
use resources::{ensure_postgres_user_config, postgres_user_config};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgRow;
use sqlx::{Connection, FromRow, PgConnection};
use state::PvPaths;
use tokio::process::Command;

use crate::jobs::ForegroundJobProgress;
use crate::managed_resources::sql;
use crate::managed_resources::{
    ManagedResourceRuntimeContext, RESOURCE_HOST, RESOURCE_READINESS_TIMEOUT, write_runtime_config,
};
use crate::{DaemonError, ProcessSpec, Result};

/// Written before the user include, so the user's settings file overrides them. Eight worktrees
/// running Pest with 14 parallel processes each peaked at 224 connections (#574).
const POSTGRES_DEFAULTS: &str = concat!(
    "max_connections = 300\n",
    "max_locks_per_transaction = 4096\n",
    "timezone = 'UTC'\n",
    "log_timezone = 'UTC'\n",
    "default_text_search_config = 'pg_catalog.english'\n",
    "wal_buffers = 16MB\n",
    "synchronous_commit = off\n",
);
const SETTINGS_SHADOWED_BY_ALTER_SYSTEM: &str = concat!(
    "WITH settings AS (SELECT lower(name COLLATE \"C\") AS name, sourcefile ",
    "FROM pg_catalog.pg_file_settings) ",
    "SELECT name FROM settings WHERE sourcefile = $1 ",
    "INTERSECT SELECT name FROM settings WHERE sourcefile NOT IN ($1, $2) ORDER BY name"
);
// A setting superseded by a later assignment is unapplied without an error.
const USER_SETTING_ERRORS: &str = concat!(
    "SELECT name, sourcefile, sourceline, error FROM pg_catalog.pg_file_settings ",
    "WHERE sourcefile NOT IN ($1, $2) AND error IS NOT NULL ",
    "ORDER BY seqno"
);

pub(super) async fn check_restart_config(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
    spec: &ProcessSpec,
    progress: &ForegroundJobProgress,
) -> Result<Option<String>> {
    progress.log("Checking PostgreSQL configuration").await;
    let user_config = postgres_user_config(paths, &context.track);
    let output = clock::timeout(
        &RESOURCE_READINESS_TIMEOUT,
        Command::new(&spec.command)
            .args(&spec.arguments)
            .args(["-C", "max_locks_per_transaction"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| {
        format!(
            "timed out after {} seconds",
            RESOURCE_READINESS_TIMEOUT.duration().as_secs()
        )
    })
    .and_then(|result| result.map_err(|error| error.to_string()))
    .map_err(|message| DaemonError::PostgresConfigCheckFailed {
        path: user_config.clone(),
        message,
    })?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(DaemonError::PostgresConfigCheckFailed {
            path: user_config,
            message: if message.trim().is_empty() {
                output.status.to_string()
            } else {
                message.trim().to_owned()
            },
        });
    }

    // Ask the running server to parse the files, including any nested includes. It does
    // not reload them. Exclude the generated file and settings fixed on the command line.
    let pinned = spec.arguments[2..]
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|[_, setting]| setting.split_once('=').map(|(name, _)| name))
        .collect::<Vec<_>>();
    let overrides = query_settings::<(String,)>(context, SETTINGS_SHADOWED_BY_ALTER_SYSTEM).await;
    let overrides = match overrides {
        Ok(overrides) => overrides,
        Err(reason) => {
            let warning = format!("could not check for ALTER SYSTEM overrides: {reason}");
            progress.log(format!("warning: {warning}")).await;
            return Ok(Some(warning));
        }
    };
    for (name,) in overrides
        .into_iter()
        .filter(|(name,)| !pinned.contains(&name.as_str()))
    {
        progress.log(format!(
            "warning: ALTER SYSTEM overrides {name} in postgresql.conf. Run ALTER SYSTEM RESET {name} to clear the override."
        )).await;
    }
    Ok(None)
}

pub(super) async fn warn_on_unapplied_settings(
    context: &ManagedResourceRuntimeContext,
    progress: &ForegroundJobProgress,
) -> Vec<String> {
    let settings =
        query_settings::<(Option<String>, String, i32, String)>(context, USER_SETTING_ERRORS).await;
    let warnings = match settings {
        Ok(settings) => settings
            .into_iter()
            .map(|(name, file, line, error)| {
                let name = name.as_deref().unwrap_or("configuration entry");
                format!("PostgreSQL did not apply {name} from {file}:{line}: {error}")
            })
            .collect(),
        Err(reason) => vec![format!(
            "could not check for unapplied PostgreSQL settings: {reason}"
        )],
    };
    for warning in &warnings {
        progress.log(format!("warning: {warning}")).await;
    }
    warnings
}

// The generated file only includes the user config. PostgreSQL reads ALTER SYSTEM separately.
async fn query_settings<Row>(
    context: &ManagedResourceRuntimeContext,
    query: &'static str,
) -> std::result::Result<Vec<Row>, String>
where
    Row: for<'row> FromRow<'row, PgRow> + Send + Unpin,
{
    clock::timeout(&RESOURCE_READINESS_TIMEOUT, async {
        let mut connection =
            PgConnection::connect_with(&sql::postgres_options(context.required_port("postgres")?))
                .await?;
        Ok::<_, DaemonError>(
            sqlx::query_as::<_, Row>(query)
                .bind(context.data_dir.join("postgresql.auto.conf").as_str())
                .bind(context.data_dir.join("postgresql.conf").as_str())
                .fetch_all(&mut connection)
                .await?,
        )
    })
    .await
    .map_err(|_| "timed out".to_owned())
    .and_then(|result| result.map_err(|error| error.to_string()))
}

pub(super) async fn prepare_runtime(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
) -> Result<()> {
    ensure_postgres_user_config(paths, &context.track)?;
    initialize_data_dir_if_missing(paths, context).await?;
    let config = postgres_config(paths, context);
    write_runtime_config(&context.data_dir.join("postgresql.conf"), &config)?;
    write_runtime_config(
        &paths.resource_runtime_config(&context.resource_name, &context.track),
        &config,
    )?;
    Ok(())
}

pub(super) fn build_process_spec(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
) -> Result<ProcessSpec> {
    let arguments = postgres_arguments(context)?;
    let config = postgres_config(paths, context);

    Ok(ProcessSpec {
        config_fingerprint: Some(format!("sha256:v1:{:x}", Sha256::digest(&config))),
        ..context.process_spec(
            paths,
            paths.resource_runtime_config(&context.resource_name, &context.track),
            arguments,
        )?
    })
}

async fn initialize_data_dir_if_missing(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
) -> Result<()> {
    if state::fs::read_optional_to_string(&context.data_dir.join("PG_VERSION"))?.is_some() {
        return Ok(());
    }

    // Dropping the future also removes the password file if the job is cancelled.
    let mut password_file = pv_fs::temporary_file(&paths.run().join("initdb-password"))
        .map_err(|error| error.source)?;
    state::fs::secure_sensitive_file(password_file.path())?;
    password_file.write_all(sql::PASSWORD.as_bytes())?;
    run_initdb(context, password_file.path())
        .await
        .and(password_file.close().map_err(DaemonError::from))
}

async fn run_initdb(
    context: &ManagedResourceRuntimeContext,
    password_file: &Utf8Path,
) -> Result<()> {
    let mut command = Command::new(
        context
            .artifact_path
            .join(format!("bin/initdb{}", std::env::consts::EXE_SUFFIX)),
    );
    // Windows rejects the Unix libc locale C.UTF-8. Both supported
    // PostgreSQL majors provide this collation through the builtin provider.
    #[cfg(windows)]
    command.args(["--locale-provider=builtin", "--builtin-locale=C.UTF-8"]);
    let output = command
        .args([
            "-D",
            context.data_dir.as_str(),
            "--encoding",
            "UTF8",
            "--locale",
            if cfg!(target_os = "macos") {
                "en_US.UTF-8"
            } else if cfg!(windows) {
                "C"
            } else {
                "C.UTF-8"
            },
            "--username",
            sql::POSTGRES_USER,
            "--pwfile",
            password_file.as_str(),
            "--auth-host",
            "scram-sha-256",
            "--auth-local",
            "trust",
        ])
        .output()
        .await?;

    if output.status.success() {
        return Ok(());
    }

    Err(DaemonError::unexpected(format!(
        "{} initdb failed: {}",
        context.resource_name,
        String::from_utf8_lossy(&output.stderr)
    )))
}

fn postgres_arguments(context: &ManagedResourceRuntimeContext) -> Result<Vec<String>> {
    let data_dir = &context.data_dir;
    let port = context.required_port("postgres")?;
    let settings = [
        format!("data_directory={data_dir}"),
        format!("hba_file={}", data_dir.join("pg_hba.conf")),
        format!("ident_file={}", data_dir.join("pg_ident.conf")),
        format!("listen_addresses={RESOURCE_HOST}"),
        format!("port={port}"),
        "unix_socket_directories=".to_owned(),
        "dynamic_library_path=$libdir".to_owned(),
        "logging_collector=off".to_owned(),
        "log_destination=stderr".to_owned(),
    ];

    let mut arguments = vec!["-D".to_owned(), data_dir.to_string()];
    arguments.extend(
        settings
            .into_iter()
            .flat_map(|setting| ["-c".to_owned(), setting]),
    );
    Ok(arguments)
}

fn postgres_config(paths: &PvPaths, context: &ManagedResourceRuntimeContext) -> String {
    let path = postgres_user_config(paths, &context.track)
        .as_str()
        .replace('\\', "\\\\")
        .replace('\'', "''");
    format!("{POSTGRES_DEFAULTS}include = '{path}'\n")
}
