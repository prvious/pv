use async_trait::async_trait;
use camino::Utf8Path;
use platform::clock;
use resources::{TargetPlatform, ensure_postgres_user_config, postgres_user_config};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgRow;
use sqlx::{Connection, FromRow, PgConnection};
use state::{EnvContextValues, PvPaths, ResourceAllocationRecord};

use crate::jobs::ResourceRestartProgress;
use crate::managed_resources::sql::{self, DatabaseAction, SqlEngine};
use crate::managed_resources::{
    ManagedResourceReadiness, ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext,
    RESOURCE_HOST, RESOURCE_READINESS_TIMEOUT,
};
use crate::{DaemonError, ProcessSpec, StopSignal};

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

#[expect(
    clippy::disallowed_types,
    reason = "Postgres adapter runs the one-shot postgres -C check outside the runtime supervisor"
)]
type PostgresCheckCommand = tokio::process::Command;

#[derive(Clone, Debug)]
pub(crate) struct PostgresRuntimeAdapter {
    target_platform: TargetPlatform,
}

pub(super) async fn check_restart_config(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
    spec: &ProcessSpec,
    progress: &ResourceRestartProgress,
) -> Result<Option<String>, DaemonError> {
    progress.log("Checking PostgreSQL configuration").await;
    let user_config = postgres_user_config(paths, &context.track);
    let output = clock::timeout(
        &RESOURCE_READINESS_TIMEOUT,
        PostgresCheckCommand::new(&spec.command)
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
    progress: &ResourceRestartProgress,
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
) -> Result<Vec<Row>, String>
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

impl PostgresRuntimeAdapter {
    pub(crate) fn new(target_platform: TargetPlatform) -> Self {
        Self { target_platform }
    }
}

#[async_trait]
impl ManagedResourceRuntimeAdapter for PostgresRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        "postgres"
    }

    fn artifact_adapter(&self) -> Result<resources::RuntimeArtifactAdapter, DaemonError> {
        resources::postgres_adapter(self.target_platform).map_err(Into::into)
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        &[("postgres", 5432)]
    }

    async fn prepare_runtime(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<(), DaemonError> {
        let paths = paths.clone();
        let context = context.clone();
        tokio::task::spawn_blocking(move || {
            ensure_postgres_user_config(&paths, &context.track)?;
            initialize_data_dir_if_missing(&paths, &context)?;
            let config = postgres_config(&paths, &context);
            state::fs::write_sensitive_file(&context.data_dir.join("postgresql.conf"), &config)?;
            state::fs::write_sensitive_file(
                &paths.resource_runtime_config(&context.resource_name, &context.track),
                &config,
            )?;
            Ok(())
        })
        .await?
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec, DaemonError> {
        let arguments = postgres_arguments(context)?;
        let config = postgres_config(paths, context);

        Ok(ProcessSpec {
            config_fingerprint: Some(format!("sha256:v1:{:x}", Sha256::digest(&config))),
            ..context.process_spec(
                paths,
                &self.artifact_adapter()?,
                paths.resource_runtime_config(&context.resource_name, &context.track),
                arguments,
            )
        })
    }

    fn readiness(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ManagedResourceReadiness, DaemonError> {
        let port = context.required_port("postgres")?;

        Ok(ManagedResourceReadiness::async_check(
            "sql:postgres:admin",
            move || Box::pin(sql::ping_admin(SqlEngine::Postgres, port)),
        ))
    }

    /// Use PostgreSQL's fast shutdown so open clients do not delay stopping the track (#391).
    fn stop_signal(&self) -> StopSignal {
        StopSignal::Interrupt
    }

    fn resource_env(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<EnvContextValues, DaemonError> {
        Ok(sql::sql_env(
            SqlEngine::Postgres,
            context.required_port("postgres")?,
            None,
        ))
    }

    async fn reconcile_allocations(
        &self,
        _paths: &PvPaths,
        database: &mut state::Database,
        context: &ManagedResourceRuntimeContext,
        allocations: &[ResourceAllocationRecord],
    ) -> Result<(), DaemonError> {
        let port = context.required_port("postgres")?;

        sql::reconcile_database_allocations(
            database,
            allocations,
            SqlEngine::Postgres,
            port,
            |name| async move {
                DatabaseAction::Create
                    .execute(SqlEngine::Postgres, port, &name)
                    .await
            },
        )
        .await
    }

    async fn delete_allocation(
        &self,
        context: &ManagedResourceRuntimeContext,
        generated_name: &str,
    ) -> Result<(), DaemonError> {
        DatabaseAction::Drop
            .execute(
                SqlEngine::Postgres,
                context.required_port("postgres")?,
                generated_name,
            )
            .await
    }
}

fn initialize_data_dir_if_missing(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
) -> Result<(), DaemonError> {
    if state::fs::read_optional_to_string(&context.data_dir.join("PG_VERSION"))?.is_some() {
        return Ok(());
    }

    let password_file = paths.run().join(format!(
        "resources/postgres-{}.initdb-password",
        context.track
    ));
    state::fs::write_sensitive_file(&password_file, sql::PASSWORD)?;
    run_initdb(context, &password_file)
        .and(state::fs::remove_file_if_exists(&password_file).map_err(DaemonError::from))
}

#[expect(
    clippy::disallowed_types,
    reason = "Postgres adapter runs one-shot initdb outside the runtime supervisor"
)]
fn run_initdb(
    context: &ManagedResourceRuntimeContext,
    password_file: &Utf8Path,
) -> Result<(), DaemonError> {
    let output = std::process::Command::new(context.artifact_path.join("bin/initdb"))
        .args([
            "-D",
            context.data_dir.as_str(),
            "--encoding",
            "UTF8",
            "--locale",
            if cfg!(target_os = "macos") {
                "en_US.UTF-8"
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
        .output()?;

    if output.status.success() {
        return Ok(());
    }

    Err(DaemonError::UnexpectedProtocolResponse {
        reason: format!(
            "{} initdb failed: {}",
            context.resource_name,
            String::from_utf8_lossy(&output.stderr)
        ),
    })
}

fn postgres_arguments(context: &ManagedResourceRuntimeContext) -> Result<Vec<String>, DaemonError> {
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
