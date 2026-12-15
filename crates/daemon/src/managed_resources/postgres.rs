use std::collections::BTreeMap;
use std::io;

use camino::Utf8Path;
use platform::clock;
use resources::{TargetPlatform, ensure_postgres_user_config, postgres_user_config};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use state::{EnvContextValues, PvPaths, ResourceAllocationRecord};

use crate::jobs::ResourceRestartProgress;
use crate::managed_resources::sql::{self, SqlAllocationRequest, SqlEngine};
use crate::managed_resources::{
    ManagedResourcePortSpec, ManagedResourcePreparationFuture, ManagedResourceReadiness,
    ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, RESOURCE_HOST,
    RESOURCE_READINESS_TIMEOUT,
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
const POSTGRES_PORTS: &[ManagedResourcePortSpec] = &[ManagedResourcePortSpec {
    name: "postgres",
    preferred_port: 5432,
}];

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
    let overrides = clock::timeout(&RESOURCE_READINESS_TIMEOUT, async {
        let mut connection =
            PgConnection::connect_with(&sql::postgres_options(required_port(context)?)).await?;
        Ok::<_, DaemonError>(
            sqlx::query_scalar::<_, String>(SETTINGS_SHADOWED_BY_ALTER_SYSTEM)
                .bind(context.data_dir.join("postgresql.auto.conf").as_str())
                .bind(context.data_dir.join("postgresql.conf").as_str())
                .fetch_all(&mut connection)
                .await?,
        )
    })
    .await
    .map_err(|_| "timed out".to_owned())
    .and_then(|result| result.map_err(|error| error.to_string()));
    let overrides = match overrides {
        Ok(overrides) => overrides,
        Err(reason) => {
            let warning = format!("could not check for ALTER SYSTEM overrides: {reason}");
            progress.log(format!("warning: {warning}")).await;
            return Ok(Some(warning));
        }
    };
    for name in overrides
        .into_iter()
        .filter(|name| !pinned.contains(&name.as_str()))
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
    // The generated file only includes the user config. PostgreSQL reads ALTER SYSTEM separately.
    let settings = clock::timeout(&RESOURCE_READINESS_TIMEOUT, async {
        let mut connection =
            PgConnection::connect_with(&sql::postgres_options(required_port(context)?)).await?;
        Ok::<_, DaemonError>(
            sqlx::query_as::<_, (Option<String>, String, i32, String)>(USER_SETTING_ERRORS)
                .bind(context.data_dir.join("postgresql.auto.conf").as_str())
                .bind(context.data_dir.join("postgresql.conf").as_str())
                .fetch_all(&mut connection)
                .await?,
        )
    })
    .await
    .map_err(|_| "timed out".to_owned())
    .and_then(|result| result.map_err(|error| error.to_string()));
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

impl PostgresRuntimeAdapter {
    pub(crate) fn new(target_platform: TargetPlatform) -> Self {
        Self { target_platform }
    }
}

impl ManagedResourceRuntimeAdapter for PostgresRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        "postgres"
    }

    fn artifact_adapter(&self) -> Result<resources::RuntimeArtifactAdapter, DaemonError> {
        resources::postgres_adapter(self.target_platform).map_err(Into::into)
    }

    fn port_specs(&self) -> &'static [ManagedResourcePortSpec] {
        POSTGRES_PORTS
    }

    fn prepare_runtime<'a>(
        &'a self,
        paths: &'a PvPaths,
        context: &'a ManagedResourceRuntimeContext,
    ) -> ManagedResourcePreparationFuture<'a> {
        Box::pin(async move {
            let paths = paths.clone();
            let context = context.clone();
            spawn_postgres_preparation(move || {
                ensure_postgres_user_config(&paths, &context.track)?;
                initialize_data_dir_if_missing(&paths, &context)?;
                write_postgres_config(&paths, &context, &postgres_config(&paths, &context))
            })
            .await
        })
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec, DaemonError> {
        let arguments = postgres_arguments(context)?;
        let config = postgres_config(paths, context);

        Ok(ProcessSpec {
            name: format!("{}-{}", context.resource_name, context.track),
            command: self
                .artifact_adapter()?
                .executable_path(&context.artifact_path),
            arguments,
            private_environment: BTreeMap::new(),
            config_path: paths.resource_runtime_config(&context.resource_name, &context.track),
            config_fingerprint: Some(config_fingerprint(&config)),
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
        let port = required_port(context)?;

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
            required_port(context)?,
            None,
        ))
    }

    fn reconcile_allocations<'a>(
        &'a self,
        _paths: &'a PvPaths,
        database: &'a mut state::Database,
        context: &'a ManagedResourceRuntimeContext,
        _resource_env: &'a EnvContextValues,
        allocations: &'a [ResourceAllocationRecord],
    ) -> crate::managed_resources::ManagedResourceAllocationFuture<'a> {
        Box::pin(async move {
            let port = required_port(context)?;

            for allocation in allocations {
                sql::ensure_database_allocation(
                    database,
                    SqlAllocationRequest {
                        project_id: &allocation.project_id,
                        resource_name: &allocation.resource_name,
                        track: &allocation.track,
                        allocation_name: &allocation.allocation_name,
                        engine: SqlEngine::Postgres,
                        port,
                    },
                )
                .await?;
            }

            Ok(())
        })
    }

    fn delete_allocation<'a>(
        &'a self,
        context: &'a ManagedResourceRuntimeContext,
        _resource_env: &'a EnvContextValues,
        generated_name: &'a str,
    ) -> crate::managed_resources::ManagedResourceAllocationFuture<'a> {
        Box::pin(async move {
            sql::drop_database_if_exists(
                SqlEngine::Postgres,
                required_port(context)?,
                generated_name,
            )
            .await
        })
    }
}

async fn spawn_postgres_preparation<Prepare>(prepare: Prepare) -> Result<(), DaemonError>
where
    Prepare: FnOnce() -> Result<(), DaemonError> + Send + 'static,
{
    tokio::task::spawn_blocking(prepare).await?
}

fn initialize_data_dir_if_missing(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
) -> Result<(), DaemonError> {
    if data_dir_is_initialized(context)? {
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

fn data_dir_is_initialized(context: &ManagedResourceRuntimeContext) -> Result<bool, DaemonError> {
    match state::fs::read_to_string(&context.data_dir.join("PG_VERSION")) {
        Ok(_) => Ok(true),
        Err(state::StateError::Filesystem { source, .. })
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

fn run_initdb(
    context: &ManagedResourceRuntimeContext,
    password_file: &camino::Utf8Path,
) -> Result<(), DaemonError> {
    let initdb = context.artifact_path.join("bin/initdb");
    let output = run_postgres_command(
        &initdb,
        [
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
        ],
    )?;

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

#[expect(
    clippy::disallowed_types,
    reason = "Postgres adapter runs one-shot initdb outside the runtime supervisor"
)]
fn run_postgres_command(
    executable: &Utf8Path,
    arguments: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
) -> io::Result<std::process::Output> {
    std::process::Command::new(executable)
        .args(arguments)
        .output()
}

fn write_postgres_config(
    paths: &PvPaths,
    context: &ManagedResourceRuntimeContext,
    config: &str,
) -> Result<(), DaemonError> {
    state::fs::write_sensitive_file(&context.data_dir.join("postgresql.conf"), config)?;
    state::fs::write_sensitive_file(
        &paths.resource_runtime_config(&context.resource_name, &context.track),
        config,
    )?;

    Ok(())
}

fn postgres_arguments(context: &ManagedResourceRuntimeContext) -> Result<Vec<String>, DaemonError> {
    let data_dir = &context.data_dir;
    let port = required_port(context)?;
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
    let mut config = POSTGRES_DEFAULTS.to_owned();
    let path = postgres_user_config(paths, &context.track)
        .as_str()
        .replace('\\', "\\\\")
        .replace('\'', "''");
    config.push_str(&format!("include = '{path}'\n"));
    config
}

fn config_fingerprint(config: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(config.as_bytes());

    format!("sha256:v1:{:x}", hasher.finalize())
}

fn required_port(context: &ManagedResourceRuntimeContext) -> Result<u16, DaemonError> {
    context
        .ports
        .get("postgres")
        .copied()
        .ok_or_else(|| DaemonError::ManagedResourcePortMissing {
            resource: context.resource_name.clone(),
            track: context.track.clone(),
            port: "postgres".to_string(),
        })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use anyhow::Result;

    use super::spawn_postgres_preparation;

    #[tokio::test(flavor = "current_thread")]
    async fn postgres_preparation_does_not_block_the_async_executor() -> Result<()> {
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let preparation = tokio::spawn(spawn_postgres_preparation(move || {
            let _result = started_sender.send(());
            release_receiver
                .recv_timeout(Duration::from_secs(5))
                .map_err(std::io::Error::other)?;

            Ok(())
        }));

        started_receiver.await?;
        tokio::task::yield_now().await;
        release_sender.send(())?;
        preparation.await??;

        Ok(())
    }
}
