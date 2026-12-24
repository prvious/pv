//! Run PV's start, readiness and stop paths with the adapter's environment and process spec.
//! Real artifacts also exercise cleanup with Redis cursors, connected Postgres clients and
//! MySQL transactions that the fakes cannot reproduce.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::{RetryPartition, TokenBucket};
use aws_sdk_s3::operation::head_bucket::HeadBucketError;
use camino::{Utf8Path, Utf8PathBuf};
use pv_fake::{FakeSettings, Lifeline, Persona};
use resources::testing::{local_mysql_home, real_artifact_home};
use sqlx::mysql::{MySqlDatabaseError, MySqlPool};
use sqlx::postgres::PgPool;
use state::testing::initialized_home;
use state::{Database, PvPaths};

use super::sql::{self, DatabaseAction, SqlAdmin, SqlEngine};
use super::{ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, start_or_adopt_runtime};
use crate::test_host::{RuntimeGuard, install_latest, runtime_log};
use crate::{DaemonError, MysqlImportAccount, supervisor};

enum Artifact {
    Fake,
    Real,
}

#[tokio::test]
async fn fake_redis_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    let artifact_path = paths.resources().join("redis/8.8/releases/fake");
    pv_fake::install(
        &artifact_path.join("bin/redis-server"),
        Persona::RedisServer,
    )?;

    redis_contract(&paths, &artifact_path, "8.8", Artifact::Fake).await
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_redis_satisfies_the_runtime_contract() -> Result<()> {
    let Some((_tempdir, paths, commands)) = real_artifact_home()? else {
        return Ok(());
    };
    let redis = install_latest(&commands, "redis")?;

    redis_contract(
        &paths,
        redis.current_artifact_path(),
        redis.track().as_str(),
        Artifact::Real,
    )
    .await
}

#[tokio::test]
async fn fake_rustfs_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    let artifact_path = paths.resources().join("rustfs/1/releases/fake");
    pv_fake::install_with_settings(
        &artifact_path.join("bin/rustfs"),
        Persona::Rustfs,
        FakeSettings {
            rustfs_reject_first_create: true,
            ..FakeSettings::default()
        },
    )?;

    let adapter = super::rustfs::RustfsRuntimeAdapter::DEFAULT;
    run_contract(&paths, &adapter, &artifact_path, "1", async |context| {
        rustfs_deletes_allocations(&adapter, context).await
    })
    .await
}

fn fake_postgres_artifact(paths: &PvPaths) -> Result<(Utf8PathBuf, Lifeline)> {
    let artifact_path = paths.resources().join("postgres/18/releases/fake");
    let lifeline = Lifeline::new()?;
    lifeline.install(
        &artifact_path.join("bin/postgres"),
        Persona::Postgres,
        Default::default(),
    )?;
    pv_fake::install(&artifact_path.join("bin/initdb"), Persona::Initdb)?;
    Ok((artifact_path, lifeline))
}

#[tokio::test]
async fn fake_postgres_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    let (artifact_path, _lifeline) = fake_postgres_artifact(&paths)?;

    postgres_contract(&paths, &artifact_path, "18", Artifact::Fake).await
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_postgres_satisfies_the_runtime_contract() -> Result<()> {
    let Some((_tempdir, paths, commands)) = real_artifact_home()? else {
        return Ok(());
    };
    let postgres = install_latest(&commands, "postgres")?;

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
    let (_tempdir, paths) = initialized_home()?;
    let (artifact_path, lifeline) = fake_postgres_artifact(&paths)?;
    let adapter = SqlEngine::Postgres;
    run_contract(&paths, &adapter, &artifact_path, "18", async |_| {
        let metadata = paths.resource_runtime_metadata("postgres", "18");
        let postmaster = supervisor::adopt_recorded(&paths, &metadata)?
            .context("Postgres ownership was not verified")?;
        lifeline.close_and_wait(postmaster.pid()).await?;

        let stopped = crate::stop_recorded_runtimes(&paths).await;
        ensure!(
            matches!(&stopped, Err(DaemonError::RuntimeStopFailures { failures })
                if failures.iter().any(|(_, error)| matches!(error,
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
#[ignore = "requires PV_E2E_MYSQL_ARTIFACTS or the real artifact manifest"]
async fn real_mysql_satisfies_the_runtime_contract() -> Result<()> {
    if let Some((_tempdir, paths, artifact)) = local_mysql_home("8.4")? {
        return real_mysql_deletes_allocations(&paths, &artifact, "8.4").await;
    }
    let Some((_tempdir, paths, commands)) = real_artifact_home()? else {
        return Ok(());
    };
    let mysql = install_latest(&commands, "mysql")?;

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
    let adapter = super::redis::RedisRuntimeAdapter::DEFAULT;
    run_contract(paths, &adapter, artifact_path, track, async |context| {
        let port = context.required_port("redis")?;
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
            adapter.delete_allocation(context, "acme.cache.").await?;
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
    // Earlier starts exhausted the shared retry quota. A fresh runtime can still return 503
    // on the first bucket request after a successful /health probe.
    let exhausted = RetryPartition::custom("exhausted")
        .token_bucket(TokenBucket::new(0))
        .build();
    let client = Client::from_conf(
        super::rustfs::s3_client(env)?
            .config()
            .to_builder()
            .retry_partition(exhausted)
            .build(),
    );
    for bucket in [deleted, kept] {
        super::rustfs::ensure_bucket(&client, bucket).await?;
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
        adapter.delete_allocation(context, deleted).await?;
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
    let adapter = SqlEngine::Postgres;
    run_contract(paths, &adapter, artifact_path, track, async |context| {
        let server = context.sql_endpoint()?;
        let port = server.port;
        let database = "pv_contract";
        SqlEngine::Postgres
            .execute(&server, DatabaseAction::Create, database)
            .await?;
        // Keep an admin client connected through PV's monitored stop (#391).
        let pool = PgPool::connect_with(sql::postgres_options(port)).await?;
        let kept = "pv_contract_kept";
        let attempts = match artifact {
            Artifact::Fake => {
                // One failed statement must not block the next Project on this connection.
                let blocked = context.data_dir.join("databases/pv_contract_blocked");
                state::fs::ensure_user_dir(&blocked)?;
                ensure!(
                    adapter
                        .delete_allocation(context, "pv_contract_blocked")
                        .await
                        .is_err()
                );

                // Reconciliation must find the existing database and leave its neighbor alone.
                SqlEngine::Postgres
                    .execute(&server, DatabaseAction::Create, database)
                    .await?;
                SqlEngine::Postgres
                    .execute(&server, DatabaseAction::Create, kept)
                    .await?;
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
            adapter.delete_allocation(context, database).await?;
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
    let adapter = SqlEngine::Mysql;
    run_contract(paths, &adapter, artifact_path, track, async |context| {
        let server = context.sql_endpoint()?;
        let deleted = "pv_contract";
        SqlEngine::Mysql
            .execute(&server, DatabaseAction::Create, deleted)
            .await?;
        let pool = MySqlPool::connect(&context.env["url"]).await?;
        let mut database = Database::open(paths)?;
        // Leave an interrupted import's two-schema account unlocked. A
        // reconciliation must lock it without changing either database.
        let retained = "pv_contract_reports";
        let mut connection = pool.acquire().await?;
        let owner = MysqlImportAccount::prepare(
            &mut connection,
            "contract",
            &[deleted.to_owned(), retained.to_owned()],
        )
        .await?;
        owner.unlock(&mut connection).await?;
        let scratch = paths.run().join(state::fs::MYSQL_IMPORT_DIR);
        state::fs::write_sensitive_file(&scratch.join("client.cnf"), &owner.client_options())?;
        let owners = || {
            sqlx::query_as::<_, (String, String)>(
                "SELECT u.account_locked, d.Db FROM mysql.user u JOIN mysql.db d USING (Host, User) \
                 WHERE u.User_attributes->'$.metadata.pv_import' IS NOT NULL ORDER BY d.Db",
            )
            .fetch_all(&pool)
        };
        let before = owners().await?;
        ensure!(before.len() == 2 && before.iter().all(|(locked, _)| locked == "N"));
        adapter
            .reconcile_allocations(paths, &mut database, context, &[])
            .await?;
        let grants = owners().await?;
        ensure!(grants.len() == 2 && grants.iter().all(|(locked, _)| locked == "Y"));
        ensure!(!state::fs::path_entry_exists(&scratch)?);
        // A file where the scratch directory belongs prevents its removal.
        // It must not block allocation provisioning or be overwritten.
        state::fs::write_sensitive_file(&scratch, "occupied")?;
        adapter
            .reconcile_allocations(paths, &mut database, context, &[])
            .await?;
        ensure!(state::fs::read_to_string(&scratch)? == "occupied");
        state::fs::remove_file(&scratch)?;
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
            SqlEngine::Mysql.execute(&server, DatabaseAction::Create, deleted),
            adapter.delete_allocation(context, deleted),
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
        adapter.delete_allocation(context, deleted).await?;
        let remaining =
            sqlx::query("SELECT 1 FROM information_schema.schemata WHERE schema_name = ?")
                .bind(deleted)
                .fetch_optional(&pool)
                .await?;
        ensure!(remaining.is_none(), "{deleted} survived cleanup");
        // Retry the first cleanup as after interruption between MySQL and
        // pv.db. Dropping one database must retire just its grant.
        adapter.delete_allocation(context, deleted).await?;
        ensure!(owners().await? == [("Y".to_owned(), r"pv\_contract\_reports".to_owned())]);
        adapter.delete_allocation(context, retained).await?;
        let left = sqlx::query(
            "SELECT User FROM mysql.user WHERE User_attributes->'$.metadata.pv_import' IS NOT NULL",
        )
        .fetch_optional(&pool)
        .await?;
        ensure!(left.is_none(), "MySQL import owner survived its last database");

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
    artifact_path: &Utf8Path,
    track: &str,
    check: impl AsyncFnOnce(&ManagedResourceRuntimeContext) -> Result<Held>,
) -> Result<()> {
    let resource_name = adapter.resource_name();
    let mut context = ManagedResourceRuntimeContext {
        resource_name: resource_name.to_owned(),
        track: track.to_owned(),
        artifact_path: artifact_path.to_owned(),
        data_dir: paths.resource_data_dir(resource_name, track),
        ports: adapter
            .port_specs()
            .iter()
            .map(|&(name, _)| Ok((name.to_owned(), pv_fake::port()?)))
            .collect::<Result<_>>()?,
        env: BTreeMap::new(),
        postgres_admin: None,
    };
    context.prepare_admin()?;
    context.env = adapter.resource_env(&context)?;
    let spec = adapter.build_process_spec(paths, &context)?;
    let log_path = spec.log_path.clone();
    let metadata_path = spec.metadata_path.clone();
    let mut runtimes = RuntimeGuard::new(paths)?;
    let checked = async {
        let start = start_or_adopt_runtime(
            paths,
            spec,
            adapter.readiness(&context)?,
            adapter.prepare_runtime(paths, &context),
        )
        .await?;
        start.await?;
        check(&context).await
    }
    .await
    .with_context(|| runtime_log(&log_path));

    // Hold any client returned by the check through the monitored stop.
    pv_fake::propagate_after_cleanup(checked, runtimes.cleanup().await)?;
    ensure!(
        !state::fs::path_entry_exists(&metadata_path)?,
        "runtime metadata remains after stop"
    );
    Ok(())
}
