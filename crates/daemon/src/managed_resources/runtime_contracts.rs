//! Run PV's start, readiness and stop paths with the adapter's environment and process spec.
//! Real artifacts also exercise cleanup with Redis cursors, connected Postgres clients and
//! MySQL transactions that the fakes cannot reproduce.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::{RetryPartition, TokenBucket};
use aws_sdk_s3::operation::head_bucket::HeadBucketError;
use camino::{Utf8Path, Utf8PathBuf};
use platform::clock::real;
use pv_fake::{FakeSettings, Persona};
use resources::testing::real_artifact_home;
use rustix::process::{Pid, Signal, kill_process};
use sqlx::mysql::{MySqlDatabaseError, MySqlPool};
use sqlx::postgres::PgPool;
use state::testing::initialized_home;
use state::{Database, PvPaths};

use super::sql::{self, DatabaseAction, SqlAdmin, SqlEngine};
use super::{ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, start_or_adopt_runtime};
use crate::test_host::{RuntimeGuard, install_latest, runtime_log, wait_until};
use crate::{DaemonError, supervisor};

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

fn fake_postgres_artifact(paths: &PvPaths, settings: FakeSettings) -> Result<Utf8PathBuf> {
    let artifact_path = paths.resources().join("postgres/18/releases/fake");
    pv_fake::install_with_settings(
        &artifact_path.join("bin/postgres"),
        Persona::Postgres,
        settings,
    )?;
    pv_fake::install(&artifact_path.join("bin/initdb"), Persona::Initdb)?;
    Ok(artifact_path)
}

#[tokio::test]
async fn fake_postgres_satisfies_the_runtime_contract() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    let artifact_path = fake_postgres_artifact(&paths, FakeSettings::default())?;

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
async fn fake_postgres_starts_again_after_a_crash() -> Result<()> {
    let (_tempdir, paths) = initialized_home()?;
    let artifact_path = fake_postgres_artifact(
        &paths,
        FakeSettings {
            postgres_busy_backend: true,
            ..FakeSettings::default()
        },
    )?;

    postgres_crash_contract(&paths, &artifact_path, "18", Artifact::Fake).await
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_postgres_starts_again_after_a_crash() -> Result<()> {
    let Some((_tempdir, paths, commands)) = real_artifact_home()? else {
        return Ok(());
    };
    let postgres = install_latest(&commands, "postgres")?;

    postgres_crash_contract(
        &paths,
        postgres.current_artifact_path(),
        postgres.track().as_str(),
        Artifact::Real,
    )
    .await
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_mysql_satisfies_the_runtime_contract() -> Result<()> {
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
        // Prefix, other recorded prefixes, and keys that must survive.
        let cases: [(&str, &[&str], &[&str]); 2] = [
            (
                "acme.cache.",
                &[],
                &[
                    "acme.cache-jobs.1",
                    "acme-feat.cache.1",
                    "acme-cache-1",
                    "acme.cachex",
                ],
            ),
            // The format before `.` lets one prefix start another, in either format.
            (
                "acme-cache-",
                &["acme-cache-v2-", "acme-cache-v3.jobs.", "acme-"],
                &["acme-cache-v2-1", "acme-cache-v3.jobs.1", "acme-cachex"],
            ),
        ];
        let mut connections = Vec::new();
        for &database in databases {
            let client = redis::Client::open(format!("redis://127.0.0.1:{port}/{database}"))?;
            connections.push((database, client.get_multiplexed_async_connection().await?));
        }

        for (prefix, others, kept) in cases {
            let others = others.iter().map(ToString::to_string).collect::<Vec<_>>();
            let deleted = (0..key_count)
                .map(|index| format!("{prefix}{index}"))
                .chain([format!("{prefix}v2")])
                .collect::<Vec<_>>();
            for (_, connection) in &mut connections {
                let mut pipeline = redis::pipe();
                for key in deleted
                    .iter()
                    .map(String::as_str)
                    .chain(kept.iter().copied())
                {
                    pipeline.cmd("SET").arg(key).arg("1").ignore();
                }
                pipeline.query_async::<()>(connection).await?;
            }

            for attempt in 1..=attempts {
                adapter.delete_allocation(context, prefix, &others).await?;
                for (database, connection) in &mut connections {
                    let left: (usize, usize) = redis::pipe()
                        .cmd("EXISTS")
                        .arg(&deleted)
                        .cmd("EXISTS")
                        .arg(kept)
                        .query_async(connection)
                        .await?;
                    ensure!(
                        left == (0, kept.len()),
                        "after cleanup {attempt} of {prefix}, database {database} has {left:?} \
                         (target, other) keys"
                    );
                }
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
        adapter.delete_allocation(context, deleted, &[]).await?;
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

/// Copies of `pv_contract` that cleanup drops with it.
const TEST_COPIES: [&str; 3] = ["pv_contract_1", "pv_contract_test_1", "pv_contract_test_16"];
/// Named like a copy, but recorded for another Project.
const RECORDED_COPY: &str = "pv_contract_7";
const KEPT_DATABASES: [&str; 4] = [
    "pv_contract_2025",
    RECORDED_COPY,
    "pv_contract_backup",
    "pv_contract_v2",
];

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
        let attempts = match artifact {
            Artifact::Fake => {
                // A copy that can't be dropped keeps its database for the next cleanup, and must
                // not block the next Project on this connection.
                let blocked = "pv_contract_blocked";
                let blocked_copy = context
                    .data_dir
                    .join("databases/pv_contract_blocked_test_1");
                SqlEngine::Postgres
                    .execute(&server, DatabaseAction::Create, blocked)
                    .await?;
                state::fs::ensure_user_dir(&blocked_copy)?;
                ensure!(
                    adapter
                        .delete_allocation(context, blocked, &[])
                        .await
                        .is_err()
                );
                ensure!(
                    SqlEngine::Postgres
                        .databases(&server)
                        .await?
                        .contains(&blocked.to_owned())
                );
                state::fs::delete_dir_all(&blocked_copy)?;
                adapter.delete_allocation(context, blocked, &[]).await?;

                // Reconciliation must find the existing database.
                SqlEngine::Postgres
                    .execute(&server, DatabaseAction::Create, database)
                    .await?;
                2
            }
            Artifact::Real => {
                // A session that can't notice a drop blocks it, even one of another database. An app
                // gets there by not reading a large result; a stopped process does so reliably.
                let blocked = "pv_contract_blocked";
                SqlEngine::Postgres
                    .execute(&server, DatabaseAction::Create, blocked)
                    .await?;
                let mut client = pool.acquire().await?;
                let session = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *client)
                    .await?;
                let session = Pid::from_raw(session).context("invalid pid")?;
                kill_process(session, Signal::STOP)?;
                // Without its limit, the drop would wait for this process to go on.
                let drop = adapter.delete_allocation(context, blocked, &[]);
                let dropped = real::timeout(Duration::from_secs(30), drop).await;
                kill_process(session, Signal::CONT)?;
                let dropped = dropped.context("the drop has no limit")?;
                // query_canceled: the server gave up, not PV.
                ensure!(
                    matches!(
                        &dropped,
                        Err(DaemonError::SqlAdmin(sqlx::Error::Database(error)))
                            if error.code().as_deref() == Some("57014")
                    ),
                    "the drop didn't give up: {dropped:?}"
                );
                let admin = context.postgres_admin.as_ref().context("no admin pool")?;
                let limit = sqlx::query_scalar::<_, String>("SHOW statement_timeout")
                    .fetch_one(admin)
                    .await?;
                ensure!(limit == "0", "the next statement would get {limit}");
                adapter.delete_allocation(context, blocked, &[]).await?;
                1
            }
        };
        for name in TEST_COPIES.iter().chain(&KEPT_DATABASES) {
            SqlEngine::Postgres
                .execute(&server, DatabaseAction::Create, name)
                .await?;
        }
        // A real app connection would block an ordinary DROP DATABASE.
        let _app = PgPool::connect_with(sql::postgres_options(port).database(database)).await?;
        for attempt in 1..=attempts {
            adapter
                .delete_allocation(context, database, &[RECORDED_COPY.to_owned()])
                .await?;
            let mut left = SqlEngine::Postgres.databases(&server).await?;
            left.retain(|name| name.starts_with(database));
            left.sort();
            ensure!(
                left == KEPT_DATABASES,
                "cleanup {attempt} of {database} left {left:?}"
            );
        }
        Ok(pool)
    })
    .await
}

/// Kills the postmaster while a backend is busy. A backend is outside the postmaster's process
/// group and doesn't notice that it died until its query ends.
async fn postgres_crash_contract(
    paths: &PvPaths,
    artifact_path: &Utf8Path,
    track: &str,
    artifact: Artifact,
) -> Result<()> {
    let adapter = SqlEngine::Postgres;
    run_contract(paths, &adapter, artifact_path, track, async |context| {
        let server = context.sql_endpoint()?;
        let database = "pv_contract";
        SqlEngine::Postgres
            .execute(&server, DatabaseAction::Create, database)
            .await?;
        if let Artifact::Real = artifact {
            let pool = PgPool::connect_with(sql::postgres_options(server.port)).await?;
            let mut backend = pool.acquire().await?;
            tokio::spawn(async move {
                let _killed = sqlx::raw_sql("DO $$ BEGIN LOOP END LOOP; END $$")
                    .execute(&mut *backend)
                    .await;
            });
            wait_until(Duration::from_secs(10), async || {
                let busy = "SELECT EXISTS (SELECT FROM pg_stat_activity
                    WHERE state = 'active' AND query LIKE 'DO %')";
                Ok(sqlx::query_scalar(busy).fetch_one(&pool).await?)
            })
            .await?;
        }
        let spec = adapter.build_process_spec(paths, context)?;
        let postmaster = supervisor::adopt_recorded(paths, &spec.metadata_path)?
            .context("Postgres ownership was not verified")?
            .pid();
        let lock = paths.postgres_process_lock(&format!("resources/postgres/{track}"));
        let postmaster_pid = Pid::from_raw(i32::try_from(postmaster)?).context("invalid pid")?;
        kill_process(postmaster_pid, Signal::KILL)?;
        // Every idle process exits by itself.
        wait_until(Duration::from_secs(10), async || {
            Ok(platform::processes_with_open_file(&lock)?.len() == 1)
        })
        .await?;
        let backend = platform::processes_with_open_file(&lock)?;
        ensure!(!platform::process_group_has_live_members(postmaster)?);

        start_or_adopt_runtime(
            paths,
            spec,
            adapter.readiness(context)?,
            adapter.prepare_runtime(paths, context),
        )
        .await?
        .await?;

        let running = platform::processes_with_open_file(&lock)?;
        ensure!(!running.is_empty() && !running.contains(&backend[0]));
        ensure!(
            SqlEngine::Postgres
                .databases(&server)
                .await?
                .contains(&database.to_owned())
        );
        Ok(())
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
        adapter
            .reconcile_allocations(paths, &mut database, context, &[])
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
            SqlEngine::Mysql.execute(&server, DatabaseAction::Create, deleted),
            // The drop holds up other jobs, so it must give up well before the create does.
            real::timeout(
                Duration::from_secs(5),
                adapter.delete_allocation(context, deleted, &[]),
            ),
        );
        let drop = drop.context("the drop waited longer than its limit")?;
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
        for name in TEST_COPIES.iter().chain(&KEPT_DATABASES) {
            SqlEngine::Mysql
                .execute(&server, DatabaseAction::Create, name)
                .await?;
        }
        adapter
            .delete_allocation(context, deleted, &[RECORDED_COPY.to_owned()])
            .await?;
        let mut left = SqlEngine::Mysql.databases(&server).await?;
        left.retain(|name| name.starts_with(deleted));
        left.sort();
        ensure!(left == KEPT_DATABASES, "cleanup of {deleted} left {left:?}");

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
