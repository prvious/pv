//! Run PV's start, readiness and stop paths with the adapter's environment and process spec.
//! Real artifacts also exercise cleanup with Redis cursors, connected Postgres clients and
//! MySQL transactions that the fakes cannot reproduce.

use std::collections::BTreeMap;
use std::future;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use aws_sdk_s3::operation::head_bucket::HeadBucketError;
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use pv_fake::Persona;
use resources::{
    ManagedResourceCommands, ManagedResourceInstall, ResourceAdapter, TargetPlatform,
    TrackSelector, mysql_adapter, postgres_adapter, redis_adapter,
};
use sqlx::mysql::{MySqlDatabaseError, MySqlPool};
use sqlx::postgres::PgPool;
use state::{Database, PvPaths};

use super::sql::{self, SqlEngine};
use super::tests::ManagedResourceFixtureGuard;
use super::{ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, start_or_adopt_runtime};
use crate::{DaemonError, ProcessSupervisor};

enum Artifact {
    Fake,
    Real,
}

#[tokio::test]
async fn fake_redis_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = contract_paths()?;
    let artifact_path = fake_artifact(
        &paths,
        "redis",
        "8.8",
        "bin/redis-server",
        Persona::RedisServer,
    )?;

    redis_contract(&paths, &artifact_path, "8.8", Artifact::Fake).await
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_redis_satisfies_the_runtime_contract() -> Result<()> {
    let Some(manifest_url) = real_artifact_manifest_url()? else {
        return Ok(());
    };
    let (_tempdir, paths) = contract_paths()?;
    let redis = install_real_artifact(&paths, manifest_url, &redis_adapter()?)?;

    redis_contract(
        &paths,
        redis.current_artifact_path(),
        redis.track().as_str(),
        Artifact::Real,
    )
    .await
}

#[tokio::test]
async fn fake_mailpit_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = contract_paths()?;
    let artifact_path = fake_artifact(&paths, "mailpit", "1", "bin/mailpit", Persona::Mailpit)?;

    let [smtp_port, dashboard_port] = pv_fake::ports()?;
    run_contract(
        &paths,
        &super::mailpit::MailpitRuntimeAdapter::new(),
        runtime_context(
            &paths,
            "mailpit",
            "1",
            &artifact_path,
            [("smtp", smtp_port), ("dashboard", dashboard_port)],
        ),
        future::ready(Ok(())),
    )
    .await
}

#[tokio::test]
async fn fake_rustfs_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = contract_paths()?;
    let artifact_path = fake_artifact(&paths, "rustfs", "1", "bin/rustfs", Persona::Rustfs)?;

    let [api_port, console_port] = pv_fake::ports()?;
    let adapter = super::rustfs::RustfsRuntimeAdapter;
    let mut context = runtime_context(
        &paths,
        "rustfs",
        "1",
        &artifact_path,
        [("api", api_port), ("console", console_port)],
    );
    // Sign requests with the same generated keys the runtime receives.
    context.env = adapter.resource_env(&context)?;

    run_contract(
        &paths,
        &adapter,
        context.clone(),
        rustfs_deletes_allocations(&adapter, &context),
    )
    .await
}

fn fake_postgres_artifact(paths: &PvPaths) -> Result<Utf8PathBuf> {
    let artifact_path = fake_artifact(paths, "postgres", "18", "bin/postgres", Persona::Postgres)?;
    pv_fake::install(&artifact_path.join("bin/initdb"), Persona::Initdb)?;
    Ok(artifact_path)
}

#[tokio::test]
async fn fake_postgres_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = contract_paths()?;
    let artifact_path = fake_postgres_artifact(&paths)?;

    postgres_contract(&paths, &artifact_path, "18", Artifact::Fake).await
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_postgres_satisfies_the_runtime_contract() -> Result<()> {
    let Some(manifest_url) = real_artifact_manifest_url()? else {
        return Ok(());
    };
    let (_tempdir, paths) = contract_paths()?;
    let postgres = install_real_artifact(
        &paths,
        manifest_url,
        &postgres_adapter(TargetPlatform::current()?)?,
    )?;

    postgres_contract(
        &paths,
        postgres.current_artifact_path(),
        postgres.track().as_str(),
        Artifact::Real,
    )
    .await
}

#[tokio::test]
async fn postgres_forced_exit_keeps_recovery_records() -> Result<()> {
    let (_tempdir, paths) = contract_paths()?;
    let artifact_path = fake_postgres_artifact(&paths)?;
    let port = pv_fake::port()?;
    let adapter = super::postgres::PostgresRuntimeAdapter::new(TargetPlatform::current()?);
    let context = runtime_context(
        &paths,
        "postgres",
        "18",
        &artifact_path,
        [("postgres", port)],
    );

    run_contract(&paths, &adapter, context, async {
        let metadata = paths.resource_runtime_metadata("postgres", "18");
        let postmaster = ProcessSupervisor::new(paths.clone())
            .adopt_recorded(&metadata)?
            .context("Postgres ownership was not verified")?;
        postmaster.kill_and_wait_for_test(Duration::from_secs(2))?;

        let stopped = crate::stop_recorded_runtimes(paths.clone()).await;
        ensure!(
            matches!(&stopped, Err(DaemonError::RuntimeStopFailures { failures })
                if failures.iter().any(|failure| matches!(failure.error(),
                    DaemonError::RuntimeCleanupUnproven { pid, .. } if *pid == postmaster.pid()))),
            "forced Postgres exit did not block cleanup: {stopped:?}"
        );
        let subject = "resources/postgres/18";
        ensure!(crate::recorded_monitor_subjects(&paths)? == [subject]);
        ensure!(state::fs::path_entry_exists(&metadata)?);
        ensure!(state::fs::path_entry_exists(
            &artifact_path.join("bin/postgres")
        )?);

        // This fake has no backend processes outside the group we just verified was gone.
        crate::release_monitor(&paths, subject).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn fake_mysql_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = contract_paths()?;
    let artifact_path = fake_artifact(&paths, "mysql", "8.4", "bin/mysqld", Persona::Mysqld)?;

    let port = pv_fake::port()?;
    // The fake only accepts TCP connections. Real MySQL below exercises PV's SQL client.
    let adapter = super::mysql::MysqlRuntimeAdapter::with_recording_admin(
        super::mysql::RecordingMysqlAdmin::default(),
    )?;
    run_contract(
        &paths,
        &adapter,
        runtime_context(&paths, "mysql", "8.4", &artifact_path, [("mysql", port)]),
        future::ready(Ok(())),
    )
    .await
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_mysql_satisfies_the_runtime_contract() -> Result<()> {
    let Some(manifest_url) = real_artifact_manifest_url()? else {
        return Ok(());
    };
    let (_tempdir, paths) = contract_paths()?;
    let mysql = install_real_artifact(&paths, manifest_url, &mysql_adapter()?)?;

    real_mysql_deletes_allocations(
        &paths,
        mysql.current_artifact_path(),
        mysql.track().as_str(),
    )
    .await
}

async fn redis_contract(
    paths: &PvPaths,
    artifact_path: &Utf8Path,
    track: &str,
    artifact: Artifact,
) -> Result<()> {
    let [port] = pv_fake::ports()?;
    let adapter = super::redis::RedisRuntimeAdapter::new();
    let context = runtime_context(paths, "redis", track, artifact_path, [("redis", port)]);

    run_contract(paths, &adapter, context.clone(), async {
        let (databases, key_count, attempts): (&[u8], _, _) = match artifact {
            // Check isolation across databases and retry after the keys are gone.
            Artifact::Fake => (&[0, 1], 2, 2),
            // Only real Redis returns a nonzero SCAN cursor. One large keyspace is enough.
            Artifact::Real => (&[1], 1500, 1),
        };
        let deleted = (0..key_count)
            .map(|index| format!("acme.cache.{index}"))
            .collect::<Vec<_>>();
        let kept = [
            "acme.cache-jobs.1",
            "acme-feat.cache.1",
            "acme-cache-1",
            "acme.cachex",
        ];
        let mut connections = Vec::new();
        for &database in databases {
            let client = redis::Client::open(format!("redis://127.0.0.1:{port}/{database}"))?;
            let mut connection = client.get_multiplexed_async_connection().await?;
            let mut pipeline = redis::pipe();
            for key in deleted.iter().map(String::as_str).chain(kept) {
                pipeline.cmd("SET").arg(key).arg("1").ignore();
            }
            pipeline.query_async::<()>(&mut connection).await?;
            connections.push((database, connection));
        }

        for attempt in 1..=attempts {
            adapter
                .delete_allocation(&context, &context.env, "acme.cache.")
                .await?;
            for (database, connection) in &mut connections {
                let left: (usize, usize) = redis::pipe()
                    .cmd("EXISTS")
                    .arg(&deleted)
                    .cmd("EXISTS")
                    .arg(&kept)
                    .query_async(connection)
                    .await?;
                ensure!(
                    left == (0, kept.len()),
                    "after cleanup {attempt}, database {database} has {left:?} (target, other) keys"
                );
            }
        }
        Ok(())
    })
    .await
}

async fn rustfs_deletes_allocations(
    adapter: &dyn ManagedResourceRuntimeAdapter,
    context: &ManagedResourceRuntimeContext,
) -> Result<()> {
    let env = &context.env;
    let (deleted, kept) = ("acme-uploads", "acme-uploads-kept");
    let keys = ["a.txt", "nested/b.txt"];
    let client = super::rustfs::s3_client(env)?;
    for bucket in [deleted, kept] {
        client.create_bucket().bucket(bucket).send().await?;
        for key in keys {
            client
                .put_object()
                .bucket(bucket)
                .key(key)
                .body(key.as_bytes().to_vec().into())
                .send()
                .await?;
        }
    }

    // Checked after each call: the first must finish the job, and a retried cleanup that runs
    // again after the bucket is gone must succeed.
    for attempt in 1..=2 {
        adapter.delete_allocation(context, env, deleted).await?;
        let deleted_bucket = client.head_bucket().bucket(deleted).send().await;
        let kept_objects = client
            .list_objects_v2()
            .bucket(kept)
            .send()
            .await?
            .contents()
            .iter()
            .filter_map(|object| object.key().map(str::to_owned))
            .collect::<Vec<_>>();
        ensure!(
            deleted_bucket.as_ref().is_err_and(|error| error
                .as_service_error()
                .is_some_and(HeadBucketError::is_not_found)),
            "after cleanup {attempt}, the deleted bucket answered {deleted_bucket:?}"
        );
        ensure!(
            kept_objects == keys,
            "after cleanup {attempt}, the kept bucket holds {kept_objects:?}"
        );
    }

    Ok(())
}

async fn postgres_contract(
    paths: &PvPaths,
    artifact_path: &Utf8Path,
    track: &str,
    artifact: Artifact,
) -> Result<()> {
    let [port] = pv_fake::ports()?;
    let adapter = super::postgres::PostgresRuntimeAdapter::new(TargetPlatform::current()?);
    let context = runtime_context(
        paths,
        "postgres",
        track,
        artifact_path,
        [("postgres", port)],
    );

    run_contract(paths, &adapter, context.clone(), async {
        let database = "pv_contract";
        sql::create_database_if_missing(SqlEngine::Postgres, port, database).await?;
        // Keep an admin client connected through PV's monitored stop (#391).
        let pool = PgPool::connect_with(sql::postgres_options(port)).await?;
        let kept = "pv_contract_kept";
        let attempts = match artifact {
            Artifact::Fake => {
                // Reconciliation must find the existing database and leave its neighbor alone.
                sql::create_database_if_missing(SqlEngine::Postgres, port, database).await?;
                sql::create_database_if_missing(SqlEngine::Postgres, port, kept).await?;
                2
            }
            Artifact::Real => 1,
        };
        // A real app connection would block an ordinary DROP DATABASE.
        let _app = PgPool::connect_with(sql::postgres_options(port).database(database)).await?;
        let exists = async |name: &str| {
            sqlx::query("SELECT 1 FROM pg_database WHERE datname = $1")
                .bind(name)
                .fetch_optional(&pool)
                .await
                .map(|row| row.is_some())
        };
        for attempt in 1..=attempts {
            adapter
                .delete_allocation(&context, &context.env, database)
                .await?;
            ensure!(
                !exists(database).await?,
                "{database} survived cleanup {attempt}"
            );
            if let Artifact::Fake = artifact {
                ensure!(exists(kept).await?, "{kept} lost after cleanup {attempt}");
            }
        }
        Ok(pool)
    })
    .await
}

/// The MySQL fake accepts TCP connections but cannot run PV's SQL client.
async fn real_mysql_deletes_allocations(
    paths: &PvPaths,
    artifact_path: &Utf8Path,
    track: &str,
) -> Result<()> {
    let [port] = pv_fake::ports()?;
    let adapter = super::mysql::MysqlRuntimeAdapter::new();
    let context = runtime_context(paths, "mysql", track, artifact_path, [("mysql", port)]);

    run_contract(paths, &adapter, context.clone(), async {
        let deleted = "pv_contract";
        sql::create_database_if_missing(SqlEngine::Mysql, port, deleted).await?;
        let pool = MySqlPool::connect(&adapter.resource_env(&context)?["url"]).await?;
        let mut database = Database::open(paths)?;
        adapter
            .reconcile_allocations(paths, &mut database, &context, &context.env, &[])
            .await?;
        sqlx::query("SELECT 1 FROM mysql.time_zone_name LIMIT 1")
            .fetch_one(&pool)
            .await
            .context("reconciliation left the MySQL time zone tables empty")?;

        // A text query in an open transaction holds a schema lock that blocks both statements.
        sqlx::query("CREATE TABLE pv_contract.items (id INT)")
            .execute(&pool)
            .await?;
        let mut transaction = pool.begin().await?;
        sqlx::raw_sql("SELECT * FROM pv_contract.items")
            .execute(&mut *transaction)
            .await?;
        let (create, drop) = tokio::join!(
            sql::create_database_if_missing(SqlEngine::Mysql, port, deleted),
            adapter.delete_allocation(&context, &context.env, deleted),
        );
        for (operation, held) in [("create", create), ("drop", drop)] {
            // ER_LOCK_WAIT_TIMEOUT: the held lock, not some other server error, stopped it.
            ensure!(
                matches!(
                    &held,
                    Err(DaemonError::SqlAdmin(sqlx::Error::Database(error)))
                        if error.downcast_ref::<MySqlDatabaseError>().number() == 1205
                ),
                "{operation} didn't give up on a held database: {held:?}"
            );
        }
        transaction.rollback().await?;
        adapter
            .delete_allocation(&context, &context.env, deleted)
            .await?;
        let remaining =
            sqlx::query("SELECT 1 FROM information_schema.schemata WHERE schema_name = ?")
                .bind(deleted)
                .fetch_optional(&pool)
                .await?;
        ensure!(remaining.is_none(), "{deleted} survived cleanup");

        Ok(())
    })
    .await
}

/// Starts the runtime as reconciliation does and runs `check` once it's ready. Anything
/// `check` returns, such as an open client, stays alive through the monitored stop.
/// The fixture guard handles early exits and reports cleanup failures alongside test failures.
async fn run_contract<Held>(
    paths: &PvPaths,
    adapter: &dyn ManagedResourceRuntimeAdapter,
    context: ManagedResourceRuntimeContext,
    check: impl Future<Output = Result<Held>>,
) -> Result<()> {
    let env = adapter.resource_env(&context)?;
    let context = ManagedResourceRuntimeContext { env, ..context };
    let mut runtimes = ManagedResourceFixtureGuard::new(paths)?;

    let outcome = start_wait_and_stop(paths, adapter, &context, check).await;
    match (outcome, runtimes.cleanup().await) {
        (Ok(()), cleanup) => cleanup,
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup_error)) => Err(anyhow!(
            "{error:#}; fixture cleanup also failed: {cleanup_error:#}"
        )),
    }
}

async fn start_wait_and_stop<Held>(
    paths: &PvPaths,
    adapter: &dyn ManagedResourceRuntimeAdapter,
    context: &ManagedResourceRuntimeContext,
    check: impl Future<Output = Result<Held>>,
) -> Result<()> {
    let spec = adapter.build_process_spec(paths, context)?;
    let (log_path, metadata_path) = (spec.log_path.clone(), spec.metadata_path.clone());
    let supervisor = ProcessSupervisor::new(paths.clone());
    let pending = start_or_adopt_runtime(
        &supervisor,
        spec,
        adapter.stop_signal(),
        adapter.readiness(context)?,
        adapter.prepare_runtime(paths, context),
    )
    .await?;
    let checked = match pending.wait().await {
        Ok(()) => check.await,
        Err(error) => Err(error.into()),
    };
    // A runtime that failed its readiness wait has been stopped and its records removed already.
    let stopped = crate::stop_recorded_runtimes(paths.clone()).await;

    // Released only now, so whatever the check held stayed open through the stop.
    checked.with_context(|| runtime_log(&log_path))?;
    stopped?;
    ensure!(
        !state::fs::path_entry_exists(&metadata_path)?,
        "runtime metadata remains after stop"
    );

    Ok(())
}

/// Installs a fake as an artifact in the resource's directory, where the fixture guard expects a
/// runtime's command.
fn fake_artifact(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
    executable: &str,
    persona: Persona,
) -> Result<Utf8PathBuf> {
    let artifact_path = paths
        .resources()
        .join(resource_name)
        .join(track)
        .join("releases/fake");
    pv_fake::install(&artifact_path.join(executable), persona)?;

    Ok(artifact_path)
}

fn runtime_context<const PORTS: usize>(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
    artifact_path: &Utf8Path,
    ports: [(&str, u16); PORTS],
) -> ManagedResourceRuntimeContext {
    ManagedResourceRuntimeContext {
        resource_name: resource_name.to_owned(),
        track: track.to_owned(),
        artifact_path: artifact_path.to_owned(),
        data_dir: paths.resource_data_dir(resource_name, track),
        ports: ports
            .into_iter()
            .map(|(name, port)| (name.to_owned(), port))
            .collect::<BTreeMap<_, _>>(),
        env: BTreeMap::new(),
    }
}

fn install_real_artifact(
    paths: &PvPaths,
    manifest_url: String,
    adapter: &impl ResourceAdapter,
) -> Result<ManagedResourceInstall> {
    let commands =
        ManagedResourceCommands::new(paths.clone(), manifest_url, TargetPlatform::current()?);

    Ok(commands.install(
        adapter,
        TrackSelector::Latest,
        &resources::UreqResourceHttpClient::new(),
    )?)
}

fn contract_paths() -> Result<(Utf8TempDir, PvPaths)> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    state::fs::ensure_layout(&paths)?;
    pv_fake::install_monitor(&paths)?;

    Ok((tempdir, paths))
}

fn runtime_log(path: &Utf8Path) -> String {
    let log = state::fs::read_to_string(path).unwrap_or_default();
    format!("runtime log {path}:\n{log}")
}

#[expect(
    clippy::disallowed_methods,
    reason = "ignored real-artifact contracts use environment variables as an explicit opt-in gate"
)]
fn real_artifact_manifest_url() -> Result<Option<String>> {
    if std::env::var("PV_E2E_REAL_ARTIFACTS").as_deref() != Ok("1") {
        return Ok(None);
    }

    match std::env::var("PV_E2E_ARTIFACT_MANIFEST_URL") {
        Ok(url) => Ok(Some(url)),
        Err(error) => bail!("PV_E2E_ARTIFACT_MANIFEST_URL is required: {error}"),
    }
}
