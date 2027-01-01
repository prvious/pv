use crate::test_host::{
    RuntimeGuard, install_postgres_fakes, link_named_project, link_project, pid_of, read_dotenv,
    read_optional_dotenv, runtime_log, runtime_metadata, runtime_pid, test_gateway_listeners,
    timestamp_settings, wait_until, write_project_certificate, write_project_config,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crate::artifact_fixture::{TestArtifact, seed_mailpit_ports, seed_release};
use crate::{
    DaemonError, ProcessSpec, ReadinessCheck,
    jobs::tests::{background_job, download_progress, reconcile_project_env},
    managed_resources::{
        InstallPlan, InstallScope, MailpitRuntimeAdapter, ManagedResourceRuntimeAdapter,
        ManagedResourceRuntimeContext, RESOURCE_READINESS_TIMEOUT, RESOURCE_STARTUP_TIMEOUT,
        RESOURCE_STOP_GRACE_PERIOD, RuntimeCatalog, clean_up_removed_allocations,
        cleanups_to_request,
        mysql_tests::{RecordingMysqlAdmin, seed_mysql_fixture_artifact},
        reconcile_persisted_resource_track, reconcile_project_resources,
        reconcile_system_resources,
        redis::RedisRuntimeAdapter,
        remove_uninstalled_tracks,
        rustfs::RustfsRuntimeAdapter,
        sql::{SqlEngine, sql_env},
        stop_undemanded_system_resource_runtimes,
    },
    project_env::{ProjectApplyStage, SystemDemand, apply_project_env},
    reconciliation::{EnqueueResult, QueueRequest, ReconciliationQueue, ReconciliationScope},
    supervisor,
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use aws_sdk_s3::operation::head_bucket::HeadBucketError;
use camino::Utf8Path;
use camino_tempfile::Utf8TempDir;
use futures_util::{StreamExt, TryFutureExt};
use insta::{Settings, assert_debug_snapshot, assert_snapshot};
use platform::clock::{self, Limit, real};
use protocol::{DaemonResponse, ResponseStatus};
use pv_fake::{
    EventKind, FakeSettings, InstalledFake, MailpitAfterResponse, Persona, write_fixture,
};
use regex::escape;
use resources::testing::{
    MANIFEST_URL, ScriptedClient, fixture_executable, manifest_document,
    manifest_with_resources as manifest,
};
use resources::{ManagedResourceCommandError, ResourcesError};
use rusqlite::{Connection, TransactionBehavior};
use rustix::process::{Signal, kill_process};
use serde_json::Value;

use sqlx::postgres::PgPool;
use state::RuntimeObservedStatus::{Failed, Running, Stopped};
use state::testing::{execute_batch, test_home};
use state::{
    CleanupDelay, Database, EnvContextValues, JobDiagnosticSubject, JobRecord, JobStatus,
    ManagedResourceDesiredState, PendingCleanupRecord, PortOwner, ProjectEnvObservedStateRecord,
    ProjectEnvObservedStatus, ProjectRecord, PvPaths, ReleaseChannel, ResourceAllocationRecord,
    ResourceAllocationStatus, ResourceTrack, RuntimeSubject, StateError,
};

use tokio::net::UnixStream;
use tokio::sync::Semaphore;

const NO_RESOURCES: &str = r#"env:
  APP_URL: "${url}"
"#;
const MAILPIT_ENV: &str = r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAIL_USERNAME: "${smtp_username}"
    MAIL_PASSWORD: "${smtp_password}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#;
const RUSTFS_BUCKET: &str = r#"rustfs:
  version: "1.0"
  env:
    S3_ENDPOINT: "${endpoint}"
    S3_ACCESS_KEY: "${access_key}"
    S3_SECRET_KEY: "${secret_key}"
  allocations:
    uploads:
      env:
        AWS_BUCKET: "${bucket}"
        AWS_ENDPOINT: "${endpoint}"
        AWS_ACCESS_KEY_ID: "${access_key}"
        AWS_SECRET_ACCESS_KEY: "${secret_key}"
        AWS_URL: "${url}"
"#;

const FAKE_MAILPIT_TRACK: &str = "1.0";
const FAKE_MAILPIT_NEXT_TRACK: &str = "1.1";
const FAKE_MAILPIT_ARTIFACT_VERSION: &str = "1.0.0-pv1";
const FAKE_SQL_TRACK: &str = "8.0";
const FAKE_SQL_ARTIFACT_VERSION: &str = "8.0.0-pv1";
const REDIS_TRACK: &str = "7.2";
const REDIS_ARTIFACT_VERSION: &str = "7.2.0-pv1";
const RUSTFS_TRACK: &str = "1.0";
const RUSTFS_ARTIFACT_VERSION: &str = "1.0.0-pv1";
const POSTGRES_TRACK: &str = "16";
// Resource name, track and artifact version, as in the manifest.
type SetupDefault = (&'static str, &'static str, &'static str);

const DEFAULT_CADDY: SetupDefault = ("caddy", "2", "2.11.4-pv1");
const DEFAULT_FRANKENPHP: SetupDefault = ("frankenphp", "8.5", "8.5.0-pv1");
const DEFAULT_MYSQL: SetupDefault = ("mysql", "8.4", "8.4.0-pv1");
const DEFAULT_PHP: SetupDefault = ("php", "8.5", "8.5.0-pv1");
const DEFAULT_REDIS: SetupDefault = ("redis", "8.8", "8.8.0-pv1");

const SETUP_DEFAULTS: [SetupDefault; 9] = [
    DEFAULT_CADDY,
    ("composer", "2", "2.8.0-pv1"),
    DEFAULT_FRANKENPHP,
    ("mailpit", "1", "1.27.0-pv1"),
    DEFAULT_MYSQL,
    DEFAULT_PHP,
    ("postgres", "18", "18.0-pv1"),
    DEFAULT_REDIS,
    ("rustfs", "1", "1.0.0-pv1"),
];

fn setup_key((name, track, _): SetupDefault) -> (&'static str, &'static str) {
    (name, track)
}

#[test]
fn caddy_updates_after_other_managed_resources() -> Result<()> {
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(MailpitRuntimeAdapter);
    let resource_names = super::update_artifact_adapters(&catalog)?
        .into_iter()
        .map(|adapter| adapter.resource_name().as_str().to_owned())
        .collect::<Vec<_>>();

    assert_eq!(resource_names, ["mailpit", "caddy"]);

    Ok(())
}

#[test]
fn running_daemon_follows_machine_channel_switches() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let mut beta = manifest_document(&[]);
    beta["channel"] = "beta".into();
    let client = ScriptedClient::default()
        .with_text(&manifest(&[]))
        .with_text(&beta.to_string())
        .with_text(&manifest(&[]));
    let mut catalog = RuntimeCatalog::production()?;
    catalog.http_client = Arc::new(client.clone());

    super::update_check(paths.clone(), &catalog)?;
    ReleaseChannel::Beta.save(&paths)?;
    super::update_check(paths.clone(), &catalog)?;
    ReleaseChannel::Stable.save(&paths)?;
    super::update_check(paths, &catalog)?;
    assert_eq!(
        client.text_requests(),
        [
            resources::default_artifact_manifest_url(),
            "https://blob.pv.prvious.dev/channels/beta/resources.json",
            resources::default_artifact_manifest_url(),
        ]
    );
    Ok(())
}

#[test]
fn update_check_refreshes_manifest_when_no_resources_are_installed() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let client = ScriptedClient::default().with_text(&manifest(&[]));
    let catalog = RuntimeCatalog::new(MANIFEST_URL, client.clone())?;
    let check = super::update_check(paths, &catalog)?;

    assert!(check.managed_resources.is_empty());
    assert_eq!(client.text_requests(), [MANIFEST_URL]);
    assert_eq!(client.byte_request_count(), 0);
    Ok(())
}

#[derive(Debug)]
struct GatedArtifactClient {
    inner: ScriptedClient,
    active: AtomicUsize,
    peak: AtomicUsize,
    started: tokio::sync::mpsc::UnboundedSender<mpsc::Sender<()>>,
}

impl resources::ResourceHttpClient for GatedArtifactClient {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        self.inner.get_text(url)
    }

    fn download(
        &self,
        url: &str,
        offset: u64,
        writer: &mut dyn std::io::Write,
    ) -> resources::Result<()> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        // The test holds the first batch. Closing its receiver frees later downloads.
        let (release, gate) = mpsc::channel();
        if self.started.send(release).is_ok() {
            // If the check fails, dropping the release handle also frees the worker.
            assert_ne!(
                gate.recv_timeout(Duration::from_secs(15)),
                Err(mpsc::RecvTimeoutError::Timeout),
                "held download was not released"
            );
        }
        let result = self.inner.download(url, offset, writer);
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
struct RuntimeFilePresence {
    metadata: bool,
    config: bool,
}

#[tokio::test]
async fn postgres_allocates_a_database_and_restarts_a_stopped_track_to_clean_it_up() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let (project, fake, port) = postgres_fixture(&paths, tempdir.path())?;
    let catalog = RuntimeCatalog::production()?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    let mut database = Database::open(&paths)?;
    let snapshot = (
        read_dotenv(&project)?,
        database.managed_resource_track("postgres", POSTGRES_TRACK)?,
        database.assigned_ports()?,
        database.resource_allocations(&project.id, "postgres")?,
        database.runtime_observed_states()?,
    );
    let data_dir = paths.resource_data_dir("postgres", POSTGRES_TRACK);
    let runtime_config =
        state::fs::read_to_string(&paths.resource_runtime_config("postgres", POSTGRES_TRACK))?;
    let arguments = runtime_arguments(&paths, "postgres", POSTGRES_TRACK)?;
    assert_eq!(
        state::fs::read_to_string(&data_dir.join("postgresql.conf"))?,
        runtime_config
    );
    runtime_settings(tempdir.path(), &[(port, "<postgres_port>")]).bind(|| {
        assert_debug_snapshot!(
            "postgres_reconciliation_creates_database_allocation_and_renders_env",
            snapshot
        );
        assert_debug_snapshot!(
            "postgres_reconciliation_writes_tcp_only_runtime_config",
            (runtime_config, arguments)
        );
    });

    // The fake keeps a file per database so the allocation survives the stop.
    let database_file = data_dir.join("databases/project_app_db");
    assert!(state::fs::path_entry_exists(&database_file)?);
    // Two copies from a parallel test run. The second is also another Project's own database.
    let copies = ["project_app_db_test_1", "project_app_db_1"]
        .map(|name| data_dir.join("databases").join(name));
    for copy in &copies {
        write_fixture(copy, "")?;
    }
    let other = link_project(&paths, &tempdir.path().join("other"), "other.test", "{}")?;
    database.replace_project_resource_allocations(
        &other.id,
        "postgres",
        POSTGRES_TRACK,
        &[("app-db-1", "project_app_db_1")],
    )?;
    database.remove_discovered_project(&project.id)?;
    stop_undemanded_system_resource_runtimes(&paths, &catalog).await?;
    assert!(state::fs::path_entry_exists(&database_file)?);
    reserve_postgres_port(&paths)?;

    // Until the period has passed, PV keeps the database and doesn't start its track.
    let clock = clock::install_fake_for_test();
    clean_up_removed_allocations(&paths, &catalog).await?;
    assert_eq!(database.pending_cleanups()?.len(), 1);
    assert_eq!(postgres_lifecycle(&fake)?, ["started", "clean exit"]);
    let period = Limit::new("cleanup period", Duration::from_secs(5 * 60));
    let (_, passed) = tokio::join!(clock::sleep(&period), clock.advance_when_waiting(&period));
    passed?;
    clean_up_removed_allocations(&paths, &catalog).await?;

    assert_eq!(database.pending_cleanups()?, []);
    assert_eq!(
        postgres_lifecycle(&fake)?,
        ["started", "clean exit", "started", "clean exit"]
    );
    assert!(!state::fs::path_entry_exists(&database_file)?);
    assert!(!state::fs::path_entry_exists(&copies[0])?);
    assert!(state::fs::path_entry_exists(&copies[1])?);
    let logged = state::fs::read_to_string(&paths.daemon_log())?
        .lines()
        .filter(|line| line.contains("allocation_deleted"))
        .map(|line| {
            let line = serde_json::from_str::<Value>(line)?;
            Ok(["resource", "track", "name"].map(|field| line[field].clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(
        logged,
        [["postgres", POSTGRES_TRACK, "project_app_db"].map(Value::from)]
    );
    assert_eq!(
        RuntimeSubject::resource("postgres", POSTGRES_TRACK)
            .status_in(&database.runtime_observed_states()?),
        Some(Stopped)
    );
    runtimes.cleanup().await
}

#[tokio::test]
async fn postgres_takeover_restarts_only_after_a_proven_stop() -> Result<()> {
    for (hidden_file, hide_run_directory) in [
        (None, false),
        (Some("sock"), false),
        (Some("monitor.json"), false),
        (None, true),
    ] {
        let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
        let (project, fake, _) = postgres_fixture(&paths, tempdir.path())?;

        reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;
        let metadata = paths.resource_runtime_metadata("postgres", POSTGRES_TRACK);
        let original_pid = runtime_pid(&metadata)?;
        let data_config = paths
            .resource_data_dir("postgres", POSTGRES_TRACK)
            .join("postgresql.conf");
        let old_config = state::fs::read_to_string(&data_config)?;
        let untouched_config = format!("{old_config}\n# PV must leave this alone until the stop\n");
        write_fixture(&data_config, &untouched_config)?;
        let incompatible_metadata = format!(r#"{{"pid":{original_pid},"name":[]}}"#);
        write_fixture(&metadata, &incompatible_metadata)?;
        let assigned_ports = Database::open(&paths)?.assigned_ports()?;

        let monitor_dir = paths.monitor_dir(&format!("resources/postgres/{POSTGRES_TRACK}"));
        let held_path = monitor_dir.join("held");
        let held_run = paths.root().join("held-run");
        if hide_run_directory {
            write_postgres_lock(&paths, original_pid, platform::current_boot_time_secs()?)?;
            state::fs::rename(paths.run(), &held_run)?;
        }
        if let Some(file) = hidden_file {
            state::fs::rename(&monitor_dir.join(file), &held_path)?;
        }
        let result =
            reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await;
        if let Some(file) = hidden_file {
            state::fs::rename(&held_path, &monitor_dir.join(file))?;
        }

        let configs_after_takeover = state::fs::read_to_string(&data_config)?;
        let metadata_after_takeover = state::fs::read_optional_to_string(&metadata)?;
        let old_runtime_is_live = platform::process_group_has_live_members(original_pid)?;
        let database = Database::open(&paths)?;
        let status = RuntimeSubject::resource("postgres", POSTGRES_TRACK)
            .status_in(&database.runtime_observed_states()?);
        let ports_after_takeover = database.assigned_ports()?;
        let lifecycle = postgres_lifecycle(&fake)?;
        let mut shutdown_without_records = None;
        if hide_run_directory {
            // Clean up any replacement before returning the old monitor to its control path.
            shutdown_without_records = Some(crate::stop_recorded_runtimes(&paths).await);
            state::fs::delete_dir_all(paths.run())?;
            state::fs::rename(&held_run, paths.run())?;
            // This lock was written by the test. The fake does not know to remove it.
            state::fs::remove_file(&data_config.with_file_name("postmaster.pid"))?;
        }
        let cleanup = runtimes.cleanup().await;

        if hidden_file.is_none() && !hide_run_directory {
            result?;
            assert_eq!(lifecycle, ["started", "clean exit", "started"]);
            assert!(!old_runtime_is_live);
            assert_eq!(configs_after_takeover, old_config);
            assert_eq!(status, Some(Running));
        } else {
            assert!(result.is_err());
            assert_eq!(lifecycle, ["started"]);
            assert!(old_runtime_is_live);
            assert_eq!(configs_after_takeover, untouched_config);
            if hide_run_directory {
                assert_eq!(metadata_after_takeover, None);
                assert_eq!(ports_after_takeover, assigned_ports);
                assert!(matches!(
                    shutdown_without_records,
                    Some(Err(DaemonError::PostgresDataMayBeInUse { .. }))
                ));
            } else {
                assert_eq!(metadata_after_takeover, Some(incompatible_metadata));
            }
            assert_eq!(status, Some(Failed));
        }
        cleanup?;
    }

    Ok(())
}

#[tokio::test]
async fn postgres_reconciliation_starts_with_a_stale_cluster_lock() -> Result<()> {
    for (seconds_before_boot, earlier_boot) in [(601, true), (0, false), (599, false)] {
        let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
        let (project, fake, _) = postgres_fixture(&paths, tempdir.path())?;
        reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;
        let original_pid = postgres_pid(&paths)?;
        runtimes.cleanup().await?;

        let boot_time = platform::current_boot_time_secs()?;
        let pid = if earlier_boot {
            std::process::id()
        } else {
            assert!(platform::inspect_process_start_identity(original_pid)?.is_none());
            original_pid
        };
        write_postgres_lock(&paths, pid, boot_time.saturating_sub(seconds_before_boot))?;
        let data_dir = paths.resource_data_dir("postgres", POSTGRES_TRACK);
        let lock_path = data_dir.join("postmaster.pid");
        let old_lock = state::fs::read_to_string(&lock_path)?;
        let mut replacement = RuntimeGuard::new(&paths)?;
        let result =
            reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await;
        let cleanup = replacement.cleanup().await;
        result.with_context(|| format!("replacement shutdown result: {cleanup:?}"))?;
        cleanup?;
        assert_eq!(
            postgres_lifecycle(&fake)?,
            ["started", "clean exit", "started", "clean exit"]
        );

        let archived = state::fs::read_dir_paths(&data_dir)?
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.starts_with("postmaster.pid."))
            })
            .collect::<Vec<_>>();
        if earlier_boot {
            assert!(!state::fs::path_entry_exists(&lock_path)?);
            let [archive] = archived.as_slice() else {
                bail!("expected one archived Postgres lock, got {archived:?}");
            };
            assert_eq!(state::fs::read_to_string(archive)?, old_lock);
        } else {
            assert!(
                archived.is_empty(),
                "lock {seconds_before_boot}s before boot was archived: {archived:?}"
            );
            // The fake leaves the lock in place through startup and disable.
            assert_eq!(state::fs::read_to_string(&lock_path)?, old_lock);
        }
    }

    Ok(())
}

#[tokio::test]
async fn postgres_starts_again_when_its_monitor_died_with_it() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let (project, fake, _) = postgres_fixture(&paths, tempdir.path())?;
    let fake = pv_fake::install_with_settings(
        fake.executable(),
        Persona::Postgres,
        FakeSettings {
            postgres_busy_backend: true,
            ..FakeSettings::default()
        },
    )?;
    let catalog = RuntimeCatalog::production()?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    let backend = fake
        .wait_for_event(Duration::from_secs(10), |event| match event.kind {
            EventKind::DescendantSpawned { descendant_pid } => Some(descendant_pid),
            _ => None,
        })
        .await?;
    let subject = format!("resources/postgres/{POSTGRES_TRACK}");
    let monitor = crate::monitor_state(&paths, &subject).await?;
    for pid in [monitor.monitor_pid, monitor.runtime_pid] {
        kill_process(pid_of(pid)?, Signal::KILL)?;
        wait_until(Duration::from_secs(10), async || {
            Ok(platform::inspect_process_start_identity(pid)?.is_none())
        })
        .await?;
    }
    assert!(platform::inspect_process_start_identity(backend)?.is_some());

    reconcile_project_env(&paths, &project.id, &catalog).await?;

    assert!(platform::inspect_process_start_identity(backend)?.is_none());
    assert_eq!(postgres_lifecycle(&fake)?, ["started", "started"]);
    runtimes.cleanup().await
}

#[tokio::test]
async fn postgres_starts_once_the_cause_of_a_failed_start_is_fixed() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let (project, fake, _) = postgres_fixture(&paths, tempdir.path())?;
    let catalog = RuntimeCatalog::production()?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    crate::stop_recorded_runtimes(&paths).await?;
    // The fake reads this only once it runs, so its start fails as with a missing library.
    let needed = paths
        .resource_data_dir("postgres", POSTGRES_TRACK)
        .join("initdb.password");
    let held = needed.with_extension("held");

    state::fs::rename(&needed, &held)?;
    let failed = reconcile_project_env(&paths, &project.id, &catalog).await;
    state::fs::rename(&held, &needed)?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;

    runtime_settings(tempdir.path(), &[])
        .bind(|| assert_snapshot!(failed.unwrap_err().to_string()));
    assert_eq!(
        postgres_lifecycle(&fake)?,
        ["started", "clean exit", "started", "started"]
    );
    runtimes.cleanup().await
}

fn write_postgres_lock(paths: &PvPaths, pid: u32, started_at: u64) -> Result<()> {
    let data_dir = paths.resource_data_dir("postgres", POSTGRES_TRACK);
    write_fixture(
        &data_dir.join("postmaster.pid"),
        &format!("{pid}\n{data_dir}\n{started_at}\n"),
    )
}

#[tokio::test]
async fn cleanup_waits_for_an_uninstalled_track_unless_its_data_is_gone() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    // Postgres 17 was never installed here, as after `pv postgres:uninstall`.
    let project = link_postgres_project(&paths, tempdir.path(), "17")?;
    let mut database = Database::open(&paths)?;
    database.replace_project_resource_allocations(
        &project.id,
        "postgres",
        "17",
        &[("app-db", "project_app_db")],
    )?;
    database.remove_discovered_project(&project.id)?;
    database.record_cleanup_delay(CleanupDelay::Minutes(0))?;
    let data_dir = paths.resource_data_dir("postgres", "17");
    state::fs::ensure_user_dir(&data_dir)?;

    clean_up_removed_allocations(&paths, &RuntimeCatalog::production()?).await?;
    let waiting = Database::open(&paths)?.pending_cleanups()?;
    // `--prune` deletes the data directory, and the database with it, whatever the period.
    database.record_cleanup_delay(CleanupDelay::Never)?;
    Database::open(&paths)?.record_managed_resource_tracks_removal_intent(
        &[ResourceTrack::new("postgres", "17")],
        true,
        false,
    )?;
    remove_uninstalled_tracks(&paths, true).await?;
    clean_up_removed_allocations(&paths, &RuntimeCatalog::production()?).await?;

    let mut settings = Settings::clone_current();
    settings.add_filter(r"queued_at: .*", "queued_at: <timestamp>,");
    settings.bind(|| assert_debug_snapshot!(waiting));
    assert_eq!(Database::open(&paths)?.pending_cleanups()?, []);

    Ok(())
}

#[tokio::test]
async fn cleanup_spares_data_the_user_keeps_while_its_track_starts() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let catalog = RuntimeCatalog::production()?;
    let (project, fake, _) = postgres_fixture(&paths, tempdir.path())?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    let mut database = Database::open(&paths)?;
    database.remove_discovered_project(&project.id)?;
    database.record_cleanup_delay(CleanupDelay::Minutes(0))?;
    stop_undemanded_system_resource_runtimes(&paths, &catalog).await?;
    reserve_postgres_port(&paths)?;
    let gate = tempdir.path().join("start-postgres");
    let fake = pv_fake::install_with_settings(
        fake.executable(),
        Persona::Postgres,
        FakeSettings {
            start_hold_until: Some(gate.clone()),
            ..FakeSettings::default()
        },
    )?;

    let user = async {
        fake.wait_for_hold(&gate).await?;
        database.record_cleanup_delay(CleanupDelay::Never)?;
        write_fixture(&gate, "")
    };
    tokio::try_join!(
        clean_up_removed_allocations(&paths, &catalog).map_err(anyhow::Error::from),
        user
    )?;

    let database_file = paths
        .resource_data_dir("postgres", POSTGRES_TRACK)
        .join("databases/project_app_db");
    assert!(state::fs::path_entry_exists(&database_file)?);
    let waiting = Database::open(&paths)?.pending_cleanups()?;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].last_error, None);
    runtimes.cleanup().await
}

#[tokio::test]
async fn a_failed_cleanup_waits_while_others_go_on() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let catalog = RuntimeCatalog::production()?;
    let (project, _, _) = postgres_fixture(&paths, tempdir.path())?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    let mut database = Database::open(&paths)?;
    let allocations = [("app-db", "project_app_db"), ("jobs", "project_jobs")];
    database.replace_project_resource_allocations(
        &project.id,
        "postgres",
        POSTGRES_TRACK,
        &allocations,
    )?;
    database.remove_discovered_project(&project.id)?;
    database.record_cleanup_delay(CleanupDelay::Minutes(0))?;
    stop_undemanded_system_resource_runtimes(&paths, &catalog).await?;

    // Both objects waited for this track. Once it's back, a blocked first drop must
    // still leave the second one for the next health scan.
    database.record_managed_resource_tracks_removal_intent(
        &[ResourceTrack::new("postgres", POSTGRES_TRACK)],
        false,
        false,
    )?;
    remove_uninstalled_tracks(&paths, true).await?;
    clean_up_removed_allocations(&paths, &catalog).await?;
    database.request_managed_resource_install("postgres", POSTGRES_TRACK)?;
    assert!(cleanups_to_request(&database)?.is_empty());
    let fake = seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;

    // The fake can't drop a database whose file is a directory.
    let blocked = paths
        .resource_data_dir("postgres", POSTGRES_TRACK)
        .join("databases/project_app_db");
    state::fs::remove_file(&blocked)?;
    state::fs::ensure_user_dir(&blocked)?;
    let clock = clock::install_fake_for_test();

    // What is left on the list, what the health scan requests a job for, and how often the track ran.
    let clean_up = async || -> Result<String> {
        reserve_postgres_port(&paths)?;
        clean_up_removed_allocations(&paths, &catalog).await?;
        let database = Database::open(&paths)?;
        let names = |cleanups: Vec<PendingCleanupRecord>| {
            let names = cleanups.into_iter().map(|cleanup| cleanup.generated_name);
            names.collect::<Vec<_>>().join(" ")
        };
        let left = names(database.pending_cleanups()?);
        let requested = names(cleanups_to_request(&database)?);
        let runs = postgres_lifecycle(&fake)?.len() / 2;
        Ok(format!("left [{left}] requested [{requested}] runs {runs}"))
    };
    assert_eq!(
        clean_up().await?,
        "left [project_jobs project_app_db] requested [project_jobs project_app_db] runs 1"
    );
    assert_eq!(
        clean_up().await?,
        "left [project_app_db] requested [] runs 2"
    );
    // Nothing else is due, so the track doesn't start.
    assert_eq!(
        clean_up().await?,
        "left [project_app_db] requested [] runs 2"
    );
    // `pv cleanup:run` gets one attempt at once.
    database.request_cleanups(&database.pending_cleanups()?)?;
    assert_eq!(
        clean_up().await?,
        "left [project_app_db] requested [] runs 3"
    );
    state::fs::delete_dir_all(&blocked)?;
    assert_eq!(
        clean_up().await?,
        "left [project_app_db] requested [] runs 3"
    );
    let pause = Limit::new("failed cleanup pause", Duration::from_secs(5 * 60));
    let (_, passed) = tokio::join!(clock::sleep(&pause), clock.advance_when_waiting(&pause));
    passed?;
    assert_eq!(clean_up().await?, "left [] requested [] runs 4");
    runtimes.cleanup().await
}

#[tokio::test]
async fn postgres_restart_checks_edits_and_replaces_only_the_running_track() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let (project, _, port) = postgres_fixture(&paths, tempdir.path())?;
    let mut database = Database::open(&paths)?;
    seed_postgres_fixture_artifact(&paths, "17")?;
    let config = resources::postgres_user_config(&paths, POSTGRES_TRACK);
    let auto_config = paths
        .resource_data_dir("postgres", POSTGRES_TRACK)
        .join("postgresql.auto.conf");
    reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;
    let original_pid = postgres_pid(&paths)?;
    let seeded = state::fs::read_to_string(&config)?;
    database.request_managed_resource_install("postgres", "18")?;
    let queue = ReconciliationQueue::new(paths.clone(), None);
    let not_running = postgres_job_events(&queue, "restart", "17").await?;
    let not_installed = postgres_job_events(&queue, "restart", "18").await?;
    let unknown = postgres_job_events(&queue, "restart", "19").await?;
    assert!(
        !database
            .recent_jobs()?
            .iter()
            .any(|job| job.kind == "restart")
    );
    assert!(database.unresolved_job_failures()?.is_empty());

    let edits = concat!(
        "max_locks_per_transaction = 8192\n",
        "logging_collector = on\n",
        "log_destination = 'csvlog'\n",
        "log_min_duration_statement = 1000\n",
        "log_min_duration_statement = 2000\n",
        "pg_stat_statements.track = 'invalid'\n",
        "shared_preload_libraries = 'pg_stat_statements'\n",
    );
    write_fixture(&config, edits)?;
    reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;
    assert_eq!(state::fs::read_to_string(&config)?, edits);
    assert_eq!(postgres_pid(&paths)?, original_pid);
    write_fixture(&auto_config, "max_locks_per_transaction = '9000'\n")?;
    let interrupted =
        database.start_job("restart", &format!("resource:postgres:{POSTGRES_TRACK}"))?;
    database.fail_running_jobs("daemon was interrupted before job completed")?;
    let unresolved = database.unresolved_job_failures()?;
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].job.id, interrupted.id);

    let completed = postgres_job_events(&queue, "restart", POSTGRES_TRACK).await?;
    assert!(database.unresolved_job_failures()?.is_empty());
    let replacement_pid = postgres_pid(&paths)?;
    assert_ne!(original_pid, replacement_pid);
    connect_postgres_admin(port).await?.close().await;
    assert_eq!(state::fs::read_to_string(&config)?, edits);

    write_fixture(&auto_config, "")?;
    let invalid_config = "max_locks_per_transaction = 3\n";
    write_fixture(&config, invalid_config)?;
    let failed = postgres_job_events(&queue, "restart", POSTGRES_TRACK).await?;
    assert_eq!(database.unresolved_job_failures()?.len(), 1);
    let reconciled = postgres_job_events(&queue, "reconcile", POSTGRES_TRACK).await?;
    assert_eq!(
        reconciled.last().and_then(|event| event["type"].as_str()),
        Some("job_completed"),
        "{reconciled:?}",
    );
    assert!(database.unresolved_job_failures()?.is_empty());
    assert_eq!(state::fs::read_to_string(&config)?, invalid_config);
    assert_eq!(postgres_pid(&paths)?, replacement_pid);
    connect_postgres_admin(port).await?.close().await;
    runtimes.cleanup().await?;

    let jobs = database.recent_jobs()?;
    let succeeded = jobs
        .iter()
        .filter(|job| job.kind == "restart" && job.status == JobStatus::Succeeded)
        .collect::<Vec<_>>();
    assert_eq!(succeeded.len(), 1);
    assert_eq!(
        jobs.iter()
            .filter(|job| job.kind == "restart" && job.status == JobStatus::Failed)
            .count(),
        2
    );
    let observed = (
        seeded,
        succeeded[0].summary.as_deref(),
        completed,
        failed,
        not_running,
        not_installed,
        unknown,
    );
    runtime_settings(tempdir.path(), &[(port, "<postgres_port>")])
        .bind(|| assert_debug_snapshot!(observed));

    Ok(())
}

#[tokio::test]
async fn postgres_restart_skips_a_track_stopped_while_queued() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let (project, _, _) = postgres_fixture(&paths, tempdir.path())?;
    reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;

    let queue = ReconciliationQueue::new(paths.clone(), None);
    let EnqueueResult::Queued(blocker) =
        queue.enqueue(QueueRequest::Reconcile(ReconciliationScope::System))?
    else {
        bail!("system reconciliation did not take the first queue slot");
    };
    let blocker = blocker.wait_for_turn().await;
    let mut database = Database::open(&paths)?;
    let (events, ()) = tokio::try_join!(
        postgres_job_events(&queue, "restart", POSTGRES_TRACK),
        async {
            wait_until(Duration::from_secs(5), async || {
                Ok(database
                    .recent_jobs()?
                    .iter()
                    .any(|job| job.kind == "restart"))
            })
            .await?;
            database.unlink_project(&project.id)?;
            stop_undemanded_system_resource_runtimes(&paths, &RuntimeCatalog::production()?)
                .await?;
            database.complete_job(blocker.job_id(), "Stopped undemanded runtimes")?;
            blocker.finish();
            Ok(())
        },
    )?;
    runtimes.cleanup().await?;

    let job = database
        .recent_jobs()?
        .into_iter()
        .find(|job| job.kind == "restart")
        .context("missing queued PostgreSQL restart")?;
    assert_eq!(job.status, JobStatus::Succeeded);
    assert!(database.unresolved_job_failures()?.is_empty());
    let coverage_count = Connection::open(paths.db().as_std_path())?.query_row(
        "SELECT COUNT(*) FROM job_diagnostic_outcomes WHERE job_id = ?1",
        [&job.id],
        |row| row.get::<_, i64>(0),
    )?;
    assert_eq!(coverage_count, 0);
    assert_debug_snapshot!((job.summary, events));
    Ok(())
}

#[tokio::test]
async fn postgres_restart_warns_on_lookup_failure_and_refuses_a_duplicate() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let (project, fake, port) = postgres_fixture(&paths, tempdir.path())?;
    let database = Database::open(&paths)?;
    let fake = pv_fake::install_with_settings(
        fake.executable(),
        Persona::Postgres,
        FakeSettings {
            postgres_reject_file_settings_lookup: true,
            postgres_ignore_sigint: true,
            ..FakeSettings::default()
        },
    )?;
    let monitor_clock = paths.home().join("pv-monitor-clock");
    state::fs::ensure_user_dir(&monitor_clock)?;
    reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;
    let original_pid = postgres_pid(&paths)?;
    let queue = ReconciliationQueue::new(paths.clone(), None);

    let (completed, duplicate) = tokio::join!(
        postgres_job_events(&queue, "restart", POSTGRES_TRACK),
        async {
            let duplicate = real::timeout(Duration::from_secs(5), async {
                fake.wait_for_signal("SIGINT").await?;
                postgres_job_events(&queue, "restart", POSTGRES_TRACK).await
            })
            .await;
            write_fixture(&monitor_clock.join("stop-grace"), "")?;
            duplicate?
        },
    );
    let (completed, duplicate) = (completed?, duplicate?);
    assert_ne!(postgres_pid(&paths)?, original_pid);
    connect_postgres_admin(port).await?.close().await;
    runtimes.cleanup().await?;

    let jobs = database.recent_jobs()?;
    let restarts = jobs
        .iter()
        .filter(|job| job.kind == "restart")
        .collect::<Vec<_>>();
    assert_eq!(restarts.len(), 1);
    assert_eq!(restarts[0].status, JobStatus::Succeeded);
    assert_debug_snapshot!((restarts[0].summary.as_deref(), completed, duplicate));

    Ok(())
}

#[tokio::test]
async fn postgres_restart_refuses_a_config_check_that_does_not_finish() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let (project, _, port) = postgres_fixture(&paths, tempdir.path())?;
    reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;
    let original_pid = postgres_pid(&paths)?;
    // Reading a named pipe nobody writes to never finishes.
    let config = resources::postgres_user_config(&paths, POSTGRES_TRACK);
    state::fs::remove_file(&config)?;
    make_fifo(&config)?;
    let clock = clock::install_fake_for_test();
    let queue = ReconciliationQueue::new(paths.clone(), None);

    let (failed, advanced) = tokio::join!(
        postgres_job_events(&queue, "restart", POSTGRES_TRACK),
        clock.advance_when_waiting(&RESOURCE_READINESS_TIMEOUT),
    );
    let (failed, ()) = (failed?, advanced?);
    assert_eq!(postgres_pid(&paths)?, original_pid);
    connect_postgres_admin(port).await?.close().await;
    runtimes.cleanup().await?;

    runtime_settings(tempdir.path(), &[(port, "<postgres_port>")])
        .bind(|| assert_debug_snapshot!(failed));

    Ok(())
}

#[tokio::test]
async fn resource_restart_replaces_running_processes_and_refuses_ineligible_requests() -> Result<()>
{
    let _clock = clock::install_fake_for_test();
    let mut outputs = Vec::new();
    for (name, track, executable, persona) in [
        ("mysql", FAKE_SQL_TRACK, "bin/mysqld", Persona::Mysqld),
        (
            "redis",
            REDIS_TRACK,
            "bin/redis-server",
            Persona::RedisServer,
        ),
        (
            "mailpit",
            FAKE_MAILPIT_TRACK,
            "bin/mailpit",
            Persona::Mailpit,
        ),
        ("rustfs", RUSTFS_TRACK, "bin/rustfs", Persona::Rustfs),
    ] {
        let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
        let catalog = if name == "mysql" {
            RuntimeCatalog::without_adapters()?
                .with_adapter(Arc::new(RecordingMysqlAdmin::default()))
        } else {
            RuntimeCatalog::production()?
        };
        let scope = format!("resource:{name}:{track}");
        let queue = ReconciliationQueue::new(paths.clone(), None);
        let mut database = Database::open(&paths)?;
        let uninstalled = job_events(&queue, "restart", &scope, &catalog).await?;

        let gate = tempdir.path().join("start");
        write_fixture(&gate, "")?;
        let fake = seed_release(&paths, name, track, "1.0.0-pv1", |release| {
            pv_fake::install_with_settings(
                &release.join(executable),
                persona,
                FakeSettings {
                    start_hold_until: Some(gate.clone()),
                    ..FakeSettings::default()
                },
            )
        })?;
        let stopped = job_events(&queue, "restart", &scope, &catalog).await?;
        assert!(database.recent_jobs()?.is_empty());

        let project = link_project(&paths, &tempdir.path().join("project"), "acme.test", "")?;
        for &(port_name, _) in catalog
            .adapter(name)
            .context("missing fixture adapter")?
            .port_specs()
        {
            pv_fake::seed_resource_port(&mut database, name, track, port_name)?;
        }
        let (_, failures) = reconcile_persisted_resource_track(
            &paths,
            &mut database,
            &ResourceTrack::new(name, track),
            &catalog,
            &[project],
            download_progress(&paths),
        )
        .await?;
        assert!(failures.is_empty());
        let original_pid = runtime_pid(&paths.resource_runtime_metadata(name, track))?;
        state::fs::remove_file(&gate)?;

        let (completed, duplicate) =
            tokio::join!(job_events(&queue, "restart", &scope, &catalog), async {
                let duplicate = real::timeout(Duration::from_secs(10), async {
                    let held_pid = fake.wait_for_hold(&gate).await?;
                    let duplicate = job_events(&queue, "restart", &scope, &catalog).await?;
                    Ok::<_, anyhow::Error>((held_pid, duplicate))
                })
                .await;
                write_fixture(&gate, "")?;
                duplicate?
            },);
        let replacement_pid = runtime_pid(&paths.resource_runtime_metadata(name, track))?;
        assert_ne!(replacement_pid, original_pid, "{name}");
        let jobs = database.recent_jobs()?;
        assert_eq!(jobs.len(), 1, "{name}");
        assert_eq!(jobs[0].status, JobStatus::Succeeded, "{name}");
        assert!(database.unresolved_job_failures()?.is_empty());
        runtimes.cleanup().await?;

        let (held_pid, duplicate) = duplicate?;
        assert_eq!(held_pid, replacement_pid, "{name}");
        outputs.push((name, uninstalled, stopped, completed?, duplicate));
    }
    assert_debug_snapshot!(outputs);
    Ok(())
}

#[tokio::test]
async fn restart_rejects_unsupported_scopes_without_recording_jobs() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let queue = ReconciliationQueue::new(paths.clone(), None);
    let mut responses = Vec::new();
    for scope in [
        "system",
        "project:acme",
        "resource:unknown:1",
        "resource:caddy:2",
        "resource:frankenphp:8.4",
    ] {
        responses.push(job_events(&queue, "restart", scope, &RuntimeCatalog::production()?).await?);
    }
    assert!(Database::open(&paths)?.recent_jobs()?.is_empty());
    assert_debug_snapshot!(responses);
    Ok(())
}

async fn postgres_job_events(
    queue: &Arc<ReconciliationQueue>,
    kind: &str,
    track: &str,
) -> Result<Vec<Value>> {
    job_events(
        queue,
        kind,
        &format!("resource:postgres:{track}"),
        &RuntimeCatalog::production()?,
    )
    .await
}

async fn job_events(
    queue: &Arc<ReconciliationQueue>,
    kind: &str,
    scope: &str,
    catalog: &RuntimeCatalog,
) -> Result<Vec<Value>> {
    let (client, server) = UnixStream::pair()?;
    let gateway_listeners = test_gateway_listeners()?;
    let mut transport = protocol::transport(client);
    let request = crate::jobs::run_job(
        &gateway_listeners,
        queue.clone(),
        protocol::transport(server),
        kind,
        scope,
        catalog,
    );
    let read = async {
        let response = transport
            .next()
            .await
            .context("missing daemon job response")??;
        let response: DaemonResponse = serde_json::from_str(&response)?;
        if response.status == ResponseStatus::Error {
            assert_eq!(response.job_id.as_deref(), None);
            return Ok(vec![serde_json::to_value(response)?]);
        }
        assert_eq!(response.status, ResponseStatus::Accepted);
        let mut events = Vec::new();
        while let Some(line) = transport.next().await {
            let mut event: Value = serde_json::from_str(&line?)?;
            assert_eq!(event["job_id"].as_str(), response.job_id.as_deref());
            event
                .as_object_mut()
                .context("expected job event object")?
                .remove("job_id");
            events.push(event);
        }
        Ok::<_, anyhow::Error>(events)
    };
    let (result, events) = tokio::join!(request, read);
    result?;
    events
}

/// The names left in a track's directory and beside its log.
fn track_files(paths: &PvPaths, resource: &str, track: &str) -> Result<Vec<String>> {
    let mut files = Vec::new();
    for directory in [
        paths.resource_track_dir(resource, track),
        paths.resources().join(resource),
        paths.logs().join("resources").join(resource),
    ] {
        for path in state::fs::read_dir_paths(&directory)? {
            files.push(path.strip_prefix(paths.root())?.to_string());
        }
    }
    files.sort();
    Ok(files)
}

#[tokio::test]
async fn forced_uninstall_stops_a_used_track_and_prunes_only_when_asked() -> Result<()> {
    for prune in [false, true] {
        let (tempdir, paths, mut runtimes, project) =
            runtime_project(&format!("serve: false\n{RUSTFS_BUCKET}"))?;
        let unaffected = link_project(
            &paths,
            &tempdir.path().join("unaffected"),
            "unaffected.test",
            &format!("serve: false\n{MAILPIT_ENV}"),
        )?;
        pv_fake::seed_local_ca(&paths)?;
        let (caddy, track, version) = DEFAULT_CADDY;
        seed_release(&paths, caddy, track, version, |release| {
            pv_fake::install(&release.join("bin/caddy"), Persona::Caddy)
        })?;
        seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
        let [api, console] = reserve_available_rustfs_ports(&paths)?;
        seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
        let catalog = offline_catalog()?;
        let listeners = test_gateway_listeners()?;
        let reconcile = async || {
            background_job(&paths, &listeners, ReconciliationScope::System, &catalog).await
        };
        reconcile().await?.1?;

        let mut database = Database::open(&paths)?;
        let credentials = |database: &Database| -> Result<_> {
            let env = database.managed_resource_track("rustfs", RUSTFS_TRACK)?.env;
            Ok(["access_key", "secret_key"].map(|name| env[name].clone()))
        };
        let original_credentials = credentials(&database)?;
        let metadata = |resource| paths.resource_runtime_metadata(resource, "1.0");
        let rustfs_pid = runtime_pid(&metadata("rustfs"))?;
        let mailpit_pid = runtime_pid(&metadata("mailpit"))?;
        let track_dir = paths.resource_track_dir("rustfs", RUSTFS_TRACK);
        let saved = paths
            .resource_data_dir("rustfs", RUSTFS_TRACK)
            .join("saved");
        let logs = paths.logs().join("resources/rustfs");
        for file in [
            &saved,
            &track_dir.join(".installing-1.0.1-pv1-1-1/partial"),
            &logs.join("1.0-20260101-000000-000.log"),
            &logs.join(".1.0.log.rotating"),
            // Another track's log starts with the same name.
            &logs.join("1.0-rc.log"),
        ] {
            write_fixture(file, "")?;
        }

        database.record_managed_resource_tracks_removal_intent(
            &[ResourceTrack::new("rustfs", RUSTFS_TRACK)],
            prune,
            true,
        )?;
        let (job, _) = reconcile().await?;
        let removed = database.managed_resource_track("rustfs", RUSTFS_TRACK)?;
        let files = track_files(&paths, "rustfs", RUSTFS_TRACK)?;
        let messages = [&project, &unaffected]
            .map(|project| database.project_env_observed_state(&project.id))
            .into_iter()
            .map(|observed| Ok(observed?.map(|observed| (observed.status, observed.message))))
            .collect::<Result<Vec<_>>>()?;
        assert!(platform::inspect_process_start_identity(rustfs_pid)?.is_none());
        assert_eq!(runtime_pid(&metadata("mailpit"))?, mailpit_pid);
        runtime_settings(
            tempdir.path(),
            &[(api, "<api_port>"), (console, "<console_port>")],
        )
        .bind(|| {
            assert_debug_snapshot!(
                format!("forced_uninstall_of_a_used_track_with_prune_{prune}"),
                (job.error, &removed, &files, messages)
            );
        });

        // Repeating it changes nothing, and nothing brings the service back.
        reconcile().await?.1.unwrap_err();
        assert_eq!(track_files(&paths, "rustfs", RUSTFS_TRACK)?, files);
        database.record_default_managed_resource_track("rustfs", "2.0")?;
        assert_eq!(
            database
                .managed_resource_tracks()?
                .iter()
                .filter(|record| record.resource_name == "rustfs")
                .count(),
            1
        );

        seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
        database.request_managed_resource_install("rustfs", RUSTFS_TRACK)?;
        reconcile().await?.1?;
        assert_eq!(credentials(&database)? == original_credentials, !prune);
        assert_eq!(state::fs::path_is_file(&saved)?, !prune);
        runtimes.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn uninstall_keeps_tracks_that_are_in_use_or_may_still_run() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    seed_redis_fixture_artifact(&paths, REDIS_TRACK)?;
    seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    resources::ensure_postgres_user_config(&paths, POSTGRES_TRACK)?;
    // This process stands in for a Postgres whose stop PV can't prove.
    write_postgres_lock(
        &paths,
        std::process::id(),
        platform::current_boot_time_secs()?,
    )?;
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_tracks_removal_intent(
        &[
            ResourceTrack::new("mailpit", FAKE_MAILPIT_TRACK),
            ResourceTrack::new("postgres", POSTGRES_TRACK),
            ResourceTrack::new("redis", REDIS_TRACK),
        ],
        true,
        false,
    )?;
    // The Project started using Redis after its uninstall was accepted.
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        REDIS_PROJECT,
    )?;
    database.replace_project_managed_resources(
        &project.id,
        &[ResourceTrack::new("redis", REDIS_TRACK)],
    )?;
    let files = || -> Result<Vec<_>> {
        [
            ("mailpit", FAKE_MAILPIT_TRACK),
            ("postgres", POSTGRES_TRACK),
            ("redis", REDIS_TRACK),
        ]
        .into_iter()
        .map(|(resource, track)| track_files(&paths, resource, track))
        .collect()
    };

    let blocked = remove_uninstalled_tracks(&paths, true).await;
    let kept = files()?;
    state::fs::remove_file(
        &paths
            .resource_data_dir("postgres", POSTGRES_TRACK)
            .join("postmaster.pid"),
    )?;
    remove_uninstalled_tracks(&paths, true).await?;
    let retried = files()?;

    runtime_settings(tempdir.path(), &[]).bind(|| {
        assert_debug_snapshot!((blocked.map_err(|error| error.to_string()), kept, retried));
    });
    runtimes.cleanup().await
}

/// PostgreSQL's SIGTERM is its smart shutdown, which waits until every client disconnects, so PV
/// stops it with SIGINT. Replacing it after a config change and stopping it once no Project needs
/// it both finish without waiting out the grace period for an open client (#391).
#[tokio::test]
async fn postgres_replacement_and_stop_do_not_wait_for_an_open_client() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let (project, _, postgres_port) = postgres_fixture(&paths, tempdir.path())?;
    reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;
    let original_pid = postgres_pid(&paths)?;

    let first_client = connect_postgres_admin(postgres_port).await?;
    super::release_resource_track_ports(&mut Database::open(&paths)?, "postgres", POSTGRES_TRACK)?;
    let replacement_port = reserve_postgres_port(&paths)?;
    let replacement_started = real::now();
    reconcile_project_env(&paths, &project.id, &RuntimeCatalog::production()?).await?;
    let replaced_within = real::elapsed(replacement_started);
    let replacement_pid = postgres_pid(&paths)?;

    let second_client = connect_postgres_admin(replacement_port).await?;
    Database::open(&paths)?.replace_project_managed_resources(&project.id, &[])?;
    let stop_started = real::now();
    reconcile_track(
        &paths,
        "postgres",
        POSTGRES_TRACK,
        &RuntimeCatalog::without_adapters()?.with_adapter(SqlEngine::Postgres),
    )
    .await?;
    let stopped_within = real::elapsed(stop_started);
    drop((first_client, second_client));
    let runtime_files = runtime_files_exist(&paths, "postgres", POSTGRES_TRACK)?;
    runtimes.cleanup().await?;

    assert_ne!(
        replacement_pid, original_pid,
        "expected the config change to replace Postgres"
    );
    assert!(
        replaced_within < RESOURCE_STOP_GRACE_PERIOD,
        "replacing Postgres waited {replaced_within:?} for an open client"
    );
    assert_eq!(
        runtime_files,
        RuntimeFilePresence::default(),
        "expected the final stop to remove the Postgres runtime records"
    );
    assert!(
        stopped_within < RESOURCE_STOP_GRACE_PERIOD,
        "stopping Postgres waited {stopped_within:?} for an open client"
    );

    Ok(())
}

#[tokio::test]
async fn postgres_reconciliation_cleans_up_after_readiness_failure() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let project = link_postgres_project(&paths, tempdir.path(), POSTGRES_TRACK)?;
    let fake = seed_postgres_fixture_artifact_with(&paths, POSTGRES_TRACK, Persona::LongRunning)?;
    let port = reserve_postgres_port(&paths)?;

    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(SqlEngine::Postgres);
    let clock = clock::install_fake_for_test();
    let result = tokio::try_join!(
        reconcile_project_env(&paths, &project.id, &catalog).map_err(anyhow::Error::from),
        async {
            // The fake records startup after installing its graceful signal handlers.
            fake.wait_for_start().await?;
            clock
                .advance_when_waiting(&RESOURCE_STARTUP_TIMEOUT)
                .await?;
            Ok(())
        },
    );
    let snapshot = (
        format!("{result:#?}"),
        read_optional_dotenv(&project)?,
        Database::open(&paths)?.runtime_observed_states()?,
        runtime_files_exist(&paths, "postgres", POSTGRES_TRACK)?,
    );
    runtimes.cleanup().await?;

    runtime_settings(tempdir.path(), &[(port, "<postgres_port>")])
        .bind(|| assert_debug_snapshot!(snapshot));

    Ok(())
}

fn runtime_arguments(paths: &PvPaths, resource: &str, track: &str) -> Result<Vec<String>> {
    let mut metadata = runtime_metadata(&paths.resource_runtime_metadata(resource, track))?;
    Ok(serde_json::from_value(metadata["arguments"].take())?)
}

#[tokio::test]
async fn demanded_resource_starts_fake_multi_port_runtime_before_env_rendering() -> Result<()> {
    let (tempdir, paths, mut runtimes, project) = runtime_project(MAILPIT_ENV)?;
    let [smtp, dashboard] = seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;

    let ports = &[(smtp, "<smtp_port>"), (dashboard, "<dashboard_port>")];
    let catalog = RuntimeCatalog::production()?;
    let snapshot = || -> Result<_> {
        let database = Database::open(&paths)?;
        Ok((
            read_dotenv(&project)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        ))
    };
    reconcile_project_env(&paths, &project.id, &catalog)
        .await
        .with_context(|| runtime_log(&paths.resource_log("mailpit", FAKE_MAILPIT_TRACK)))?;
    let arguments = runtime_arguments(&paths, "mailpit", FAKE_MAILPIT_TRACK)?;
    let settings = runtime_settings(tempdir.path(), ports);
    let observed = (
        arguments,
        state::fs::path_entry_exists(&paths.resource_data_dir("mailpit", FAKE_MAILPIT_TRACK))?,
    );
    settings.bind(|| {
        assert_debug_snapshot!(
            "mailpit_process_spec_uses_persistent_database_and_disables_version_check",
            observed
        )
    });
    let observed = snapshot()?;
    settings.bind(|| assert_debug_snapshot!(observed));
    write_project_config(&project, NO_RESOURCES)?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    let observed = snapshot()?;
    settings.bind(|| {
        assert_debug_snapshot!(
            "fake_multi_port_runtime_stops_when_project_demand_is_removed",
            observed
        )
    });
    runtimes.cleanup().await
}

#[tokio::test]
async fn targeted_resource_reconciliation_preserves_other_tracks_and_stops_final_consumer()
-> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let current = FAKE_MAILPIT_TRACK;
    let next = FAKE_MAILPIT_NEXT_TRACK;
    let link = |name: &str, track: &str| {
        link_named_project(
            &paths,
            tempdir.path(),
            name,
            &MAILPIT_ENV.replace(current, track),
        )
    };
    let first = link("first", current)?;
    let second = link("second", current)?;
    let other = link("other", next)?;
    for track in [current, next] {
        seed_fake_mailpit_artifact(&paths, track)?;
    }
    for project in [&first, &second, &other] {
        reconcile_with_mailpit(&paths, &project.id).await?;
    }
    let pid = |track| runtime_pid(&paths.resource_runtime_metadata("mailpit", track));
    let current_pid = pid(current)?;
    let other_pid = pid(next)?;
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(MailpitRuntimeAdapter);
    let reconcile = |track| reconcile_track(&paths, "mailpit", track, &catalog);
    reconcile(current).await?;
    assert_eq!(pid(current)?, current_pid);
    assert_eq!(pid(next)?, other_pid);

    Database::open(&paths)?.replace_project_managed_resources(&first.id, &[])?;
    reconcile(current).await?;
    assert_eq!(pid(current)?, current_pid);
    assert_eq!(pid(next)?, other_pid);

    for (project, track) in [(&second, current), (&other, next)] {
        Database::open(&paths)?.replace_project_managed_resources(&project.id, &[])?;
        reconcile(track).await?;
        let database = Database::open(&paths)?;
        assert_eq!(
            runtime_files_exist(&paths, "mailpit", track)?,
            RuntimeFilePresence::default()
        );
        assert_eq!(
            RuntimeSubject::resource("mailpit", track)
                .status_in(&database.runtime_observed_states()?),
            Some(Stopped)
        );
        assert!(database.assigned_ports()?.into_iter().all(|assignment| {
            !matches!(assignment.owner, PortOwner::Resource { name, track: owner, .. } if name == "mailpit" && owner == track)
        }));
        if track == current {
            assert_eq!(pid(next)?, other_pid);
        }
    }
    runtimes.cleanup().await
}

fn allocation_state(
    database: &Database,
    project: &ProjectRecord,
    resource: &str,
) -> Result<(
    Vec<ResourceAllocationRecord>,
    String,
    ProjectEnvObservedStateRecord,
)> {
    Ok((
        database.resource_allocations(&project.id, resource)?,
        read_dotenv(project)?,
        database
            .project_env_observed_state(&project.id)?
            .context("missing Project observation")?,
    ))
}

fn successful_subjects(
    database: &mut Database,
    job_id: &str,
) -> Result<BTreeSet<(String, String)>> {
    Ok(state::testing::transaction(database, |transaction| {
        let mut statement = transaction.prepare(
            "SELECT subject_kind, subject_id FROM job_diagnostic_outcomes
             WHERE job_id = ?1 AND outcome = 'success'",
        )?;
        statement
            .query_map([job_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    })?)
}

#[tokio::test]
async fn targeted_resource_reconciliation_isolates_project_allocation_failures() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let mut database = Database::open(&paths)?;
    let mut link = |name: &str, retired: Option<&str>| -> Result<ProjectRecord> {
        let config = format!(
            r#"mysql:
  version: "{FAKE_SQL_TRACK}"
  allocations:
    {name}:
      env:
        DATABASE_URL: "${{url}}"
"#
        );
        let project = link_named_project(&paths, tempdir.path(), name, &config)?;
        write_fixture(&project.path.join(".env"), &format!("EXISTING={name}\n"))?;
        let mysql = ResourceTrack::new("mysql", FAKE_SQL_TRACK);
        database.replace_project_managed_resources(&project.id, &[mysql])?;
        let generate = |key| resources::generated_allocation_name("mysql", &project.slug, key);
        let generated = generate(name)?;
        let desired = (name, generated.as_str());
        if let Some(previous) = retired {
            database.replace_project_resource_allocations(
                &project.id,
                "mysql",
                FAKE_SQL_TRACK,
                &[(previous, &generate(previous)?), desired],
            )?;
        }
        database.replace_project_resource_allocations(
            &project.id,
            "mysql",
            FAKE_SQL_TRACK,
            &[desired],
        )?;
        Ok(project)
    };
    let broken = link("broken", None)?;
    let healthy = link("healthy", Some("broken"))?;
    seed_mysql_fixture_artifact(&paths, FAKE_SQL_TRACK)?;
    let port = pv_fake::seed_resource_port(&mut database, "mysql", FAKE_SQL_TRACK, "mysql")?;
    let admin = Arc::new(RecordingMysqlAdmin::default());
    admin.reject_allocation("broken").await;
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(admin);

    // An established, running track can repair its own pending allocations.
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("mysql", FAKE_SQL_TRACK),
        Running,
        None,
    )?;
    let (job, result) = background_job(
        &paths,
        &test_gateway_listeners()?,
        ReconciliationScope::resource("mysql", FAKE_SQL_TRACK)?,
        &catalog,
    )
    .await?;
    result?;
    assert_eq!(
        successful_subjects(&mut database, &job.id)?,
        BTreeSet::from([
            ("resource".into(), format!("mysql:{FAKE_SQL_TRACK}")),
            ("project".into(), healthy.id.clone()),
        ])
    );
    let observed = (
        allocation_state(&database, &broken, "mysql")?,
        allocation_state(&database, &healthy, "mysql")?,
    );
    runtime_settings(tempdir.path(), &[(port, "<mysql_port>")])
        .bind(|| assert_debug_snapshot!(observed));
    database.replace_project_managed_resources(&broken.id, &[])?;
    database.replace_project_managed_resources(&healthy.id, &[])?;
    drop(database);
    reconcile_track(&paths, "mysql", FAKE_SQL_TRACK, &catalog).await?;

    runtimes.cleanup().await
}

#[tokio::test]
async fn system_resource_reconciliation_stops_unlinked_project_runtime() -> Result<()> {
    let (tempdir, paths, mut runtimes, project) = runtime_project(MAILPIT_ENV)?;
    let [smtp, dashboard] = seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;

    reconcile_with_mailpit(&paths, &project.id).await?;
    let first_project = link_project(
        &paths,
        &tempdir.path().join("first-project"),
        "first.test",
        "serve: false\n",
    )?;
    let demand = SystemDemand::discover(&paths)?;
    let mut database = Database::open(&paths)?;
    database.replace_project_managed_resources(&project.id, &[])?;
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(MailpitRuntimeAdapter);
    let pid_before_apply =
        state::fs::read_to_string(&paths.resource_runtime_metadata("mailpit", FAKE_MAILPIT_TRACK))?;

    apply_project_env(
        &paths,
        &mut database,
        &first_project.id,
        &catalog,
        &demand,
        ProjectApplyStage::CompleteStagedApply(None),
    )
    .await?;

    assert_eq!(
        state::fs::read_to_string(&paths.resource_runtime_metadata("mailpit", FAKE_MAILPIT_TRACK))?,
        pid_before_apply,
        "applying an earlier Project should preserve a later Project's discovered runtime"
    );
    pv_fake::seed_resource_port(
        &mut Database::open(&paths)?,
        "mailpit",
        FAKE_MAILPIT_TRACK,
        "obsolete",
    )?;
    cache_setup_defaults(&paths, &[DEFAULT_CADDY])?;

    let cleanup_snapshot = {
        let mut database = Database::open(&paths)?;
        database.unlink_project(&project.id)?;

        reconcile_system_resources(&paths, &catalog, &demand.tracks, download_progress(&paths))
            .await?;
        assert_eq!(
            runtime_files_exist(&paths, "mailpit", FAKE_MAILPIT_TRACK)?,
            RuntimeFilePresence {
                metadata: true,
                config: true,
            },
            "discovered demand should preserve the running runtime"
        );

        reconcile_without_demand(&paths, &catalog).await?;

        (
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
            runtime_files_exist(&paths, "mailpit", FAKE_MAILPIT_TRACK)?,
        )
    };

    runtime_settings(
        tempdir.path(),
        &[(smtp, "<smtp_port>"), (dashboard, "<dashboard_port>")],
    )
    .bind(|| assert_debug_snapshot!(cleanup_snapshot));
    runtimes.cleanup().await
}

#[tokio::test]
async fn system_reconciliation_installs_desired_setup_defaults_without_starting_runtimes()
-> Result<()> {
    let (_tempdir, paths) = test_home()?;

    cache_setup_defaults(&paths, &SETUP_DEFAULTS)?;
    let setup_default_tracks = SETUP_DEFAULTS.map(setup_key);
    let database = desired_setup_tracks(&paths, &setup_default_tracks)?;
    reconcile_without_demand(&paths, &offline_catalog()?).await?;

    assert_idle_setup_defaults(&database, &paths)
}

fn assert_idle_setup_defaults(database: &Database, paths: &PvPaths) -> Result<()> {
    assert_setup_installs(database, &SETUP_DEFAULTS, &[])?;
    assert_no_default_runtimes(database, paths, &SETUP_DEFAULTS.map(setup_key))
}

#[tokio::test]
async fn system_setup_adds_caddy_and_limits_default_downloads_to_four() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let (manifest, archives) = remote_setup_defaults(&SETUP_DEFAULTS)?;
    // Existing homes without Caddy still need the gateway.
    let mut tracks = SETUP_DEFAULTS.map(setup_key).to_vec();
    tracks.retain(|&track| track != setup_key(DEFAULT_CADDY));
    let database = desired_setup_tracks(&paths, &tracks)?;
    let (started, mut downloads) = tokio::sync::mpsc::unbounded_channel();
    let client = Arc::new(GatedArtifactClient {
        inner: ScriptedClient::serving(manifest, archives),
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        started,
    });
    let mut catalog = RuntimeCatalog::production()?;
    catalog.manifest_url = Some(MANIFEST_URL.to_owned());
    catalog.http_client = client.clone();

    let check_wave = async {
        let mut releases = Vec::new();
        for _ in 0..4 {
            releases.push(
                real::timeout(Duration::from_secs(5), downloads.recv())
                    .await
                    .context("expected four concurrent downloads")?
                    .context("missing download")?,
            );
        }
        assert_eq!(client.active.load(Ordering::SeqCst), 4);
        assert!(
            real::timeout(Duration::from_millis(250), downloads.recv())
                .await
                .is_err(),
            "a fifth download started before the first four were released"
        );
        for track in database.managed_resource_tracks()? {
            assert!(
                track.installed_version.is_none() && track.current_artifact_path.is_none(),
                "{track:?}"
            );
        }
        drop(downloads);
        for release in releases {
            release.send(())?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let (installed, checked) = tokio::join!(reconcile_without_demand(&paths, &catalog), check_wave);
    installed?;
    checked?;
    assert_eq!(client.peak.load(Ordering::SeqCst), 4);
    assert_eq!(client.inner.text_request_count(), 1);
    assert_idle_setup_defaults(&database, &paths)
}

#[test]
fn setup_default_download_failures_follow_original_plan_order() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let fixtures = [
        DEFAULT_CADDY,
        DEFAULT_PHP,
        DEFAULT_FRANKENPHP,
        DEFAULT_MYSQL,
        DEFAULT_REDIS,
    ];
    let (manifest, _archives) = remote_setup_defaults(&fixtures)?;
    // MySQL 9.9 fails selection before the other tracks fail to download.
    let mut tracks = fixtures.map(setup_key).to_vec();
    tracks.push(("mysql", "9.9"));
    let (catalog, plan) = setup_plan(&paths, &tracks)?;
    let mut client = ScriptedClient::default().with_text(&manifest);
    for _ in &fixtures {
        client = client.with_download_status(404);
    }
    let progress = download_progress(&paths);
    let result = plan.apply_blocking(catalog.commands(paths.clone())?, &client, progress.clone());
    let Err(DaemonError::ManagedResourceDefaultInstallFailures { failures }) = result else {
        bail!("expected setup default download failures");
    };

    assert_debug_snapshot!(failures, @r###"
    [
        "caddy 2: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/caddy-2.11.4-pv1-any.tar.gz`",
        "php 8.5: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/php-8.5.0-pv1-any.tar.gz`",
        "frankenphp 8.5: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/frankenphp-8.5.0-pv1-any.tar.gz`",
        "mysql 8.4: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/mysql-8.4.0-pv1-any.tar.gz`",
        "mysql 9.9: Managed Resource command failed: artifact manifest resource `mysql` has no track `9.9`",
        "redis 8.8: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/redis-8.8.0-pv1-any.tar.gz`",
    ]
    "###);

    let verification = super::verify_system_resource_installations(
        &paths,
        &Database::open(&paths)?,
        &catalog,
        &BTreeSet::new(),
        &progress,
    );
    let Err(DaemonError::ManagedResourceDefaultInstallFailures { failures }) = verification else {
        bail!("expected current installation failures: {verification:?}");
    };
    assert_debug_snapshot!(failures, @r#"
    [
        "caddy 2: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/caddy-2.11.4-pv1-any.tar.gz`",
        "php/frankenphp 8.5: php 8.5: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/php-8.5.0-pv1-any.tar.gz`; frankenphp 8.5: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/frankenphp-8.5.0-pv1-any.tar.gz`",
        "mysql 8.4: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/mysql-8.4.0-pv1-any.tar.gz`",
        "mysql 9.9: Managed Resource command failed: artifact manifest resource `mysql` has no track `9.9`",
        "redis 8.8: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/redis-8.8.0-pv1-any.tar.gz`",
    ]
    "#);
    Ok(())
}

#[test]
fn setup_plan_keeps_unsupported_tracks_and_only_fetches_a_manifest_for_supported_ones() -> Result<()>
{
    let run = |tracks: &[(&str, &str)], requests| -> Result<DaemonError> {
        let (_tempdir, paths) = test_home()?;
        let (catalog, plan) = setup_plan(&paths, tracks)?;
        let client = ScriptedClient::default();
        let progress = download_progress(&paths);
        let error = plan
            .apply_blocking(catalog.commands(paths)?, &client, progress)
            .unwrap_err();
        assert_eq!(client.text_request_count(), requests);
        assert_eq!(client.byte_request_count(), 0);
        Ok(error)
    };

    let unsupported = ("unsupported", "1");
    assert!(matches!(
        run(&[unsupported], 0)?,
        DaemonError::UnsupportedManagedResourceRuntime { resource } if resource == "unsupported"
    ));
    let DaemonError::ManagedResourceDefaultInstallFailures { failures } =
        run(&[unsupported, setup_key(DEFAULT_REDIS)], 1)?
    else {
        bail!("expected existing and manifest failures to be aggregated");
    };
    let labels = failures
        .iter()
        .map(|failure| failure.split(':').next().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(labels, ["unsupported 1", "artifact manifest"]);

    Ok(())
}

async fn failed_setup_job(paths: &PvPaths) -> Result<(Database, JobRecord, DaemonError)> {
    let (job, result) = background_job(
        paths,
        &test_gateway_listeners()?,
        ReconciliationScope::System,
        &offline_catalog()?,
    )
    .await?;
    Ok((Database::open(paths)?, job, result.unwrap_err()))
}

#[tokio::test]
async fn system_reconciliation_job_records_missing_gateway_when_caddy_install_fails() -> Result<()>
{
    let (_tempdir, paths) = test_home()?;
    cache_setup_defaults(&paths, &[])?;
    let (database, job, error) = failed_setup_job(&paths).await?;
    let DaemonError::ManagedResourceDefaultInstallFailures { failures } = error else {
        bail!("expected missing Caddy installation to fail system reconciliation job: {error:#?}");
    };
    assert_debug_snapshot!(failures, @r#"
    [
        "caddy 2: Managed Resource command failed: artifact manifest does not include Managed Resource `caddy`",
    ]
    "#);
    assert_setup_installs(&database, &[], &[setup_key(DEFAULT_CADDY)])?;
    assert_eq!(
        RuntimeSubject::Gateway.status_in(&database.runtime_observed_states()?),
        Some(Stopped)
    );
    assert!(!state::fs::path_entry_exists(
        &paths.gateway_runtime_metadata()
    )?);
    assert_eq!(
        database.unresolved_job_failures()?,
        vec![state::UnresolvedJobFailure {
            job,
            subject: JobDiagnosticSubject::SystemReconciliation,
        }]
    );

    Ok(())
}

#[tokio::test]
async fn system_reconciliation_rejects_incomplete_php_default_pair_without_partial_install()
-> Result<()> {
    let (_tempdir, paths) = test_home()?;

    cache_setup_defaults(&paths, &[DEFAULT_CADDY, DEFAULT_PHP])?;
    let pair = [setup_key(DEFAULT_FRANKENPHP), setup_key(DEFAULT_PHP)];
    let database = desired_setup_tracks(&paths, &pair)?;
    let result = reconcile_without_demand(&paths, &offline_catalog()?).await;
    let Err(DaemonError::ManagedResourceCommand(ManagedResourceCommandError::Resources(
        ResourcesError::ResourceNotInManifest { resource },
    ))) = result
    else {
        bail!("expected missing frankenphp manifest entry to fail setup default install");
    };

    assert_eq!(resource, "frankenphp");
    assert_setup_installs(&database, &[DEFAULT_CADDY], &pair)?;
    assert!(database.assigned_ports()?.is_empty());
    assert!(database.runtime_observed_states()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn system_reconciliation_job_fails_unsupported_manifest_track_without_partial_install()
-> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let unsupported_track = "9.9";
    cache_setup_defaults(&paths, &[DEFAULT_CADDY, DEFAULT_MYSQL])?;
    desired_setup_tracks(&paths, &[("mysql", unsupported_track)])?;

    let (database, _job, error) = failed_setup_job(&paths).await?;
    let DaemonError::SystemReconciliationFailures { failures } = error else {
        bail!("expected install and Gateway fixture failures: {error:#?}");
    };
    let [
        DaemonError::ManagedResourceDefaultInstallFailures { failures: pending },
        _gateway_failure,
    ] = failures.as_slice()
    else {
        bail!("expected the pending MySQL track before the Gateway failure: {failures:#?}");
    };
    assert_debug_snapshot!(pending, @r#"
    [
        "mysql 9.9: Managed Resource command failed: artifact manifest resource `mysql` has no track `9.9`",
    ]
    "#);
    assert_setup_installs(&database, &[DEFAULT_CADDY], &[("mysql", unsupported_track)])
}

#[tokio::test]
async fn system_reconciliation_continues_independent_setup_defaults_after_failures() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let unsupported_track = "1";
    let missing_mysql_track = "9.9";

    cache_setup_defaults(&paths, &[DEFAULT_CADDY, DEFAULT_MYSQL, DEFAULT_REDIS])?;
    let tracks = [
        ("mysql", missing_mysql_track),
        setup_key(DEFAULT_REDIS),
        ("unsupported", unsupported_track),
    ];
    let database = desired_setup_tracks(&paths, &tracks)?;
    let result = reconcile_without_demand(&paths, &offline_catalog()?).await;
    let Err(DaemonError::ManagedResourceDefaultInstallFailures { failures }) = result else {
        bail!("expected multiple setup default install failures to be aggregated");
    };

    assert_debug_snapshot!(failures, @r###"
    [
        "unsupported 1: Managed Resource runtime `unsupported` is not supported yet",
        "mysql 9.9: Managed Resource command failed: artifact manifest resource `mysql` has no track `9.9`",
    ]
    "###);

    assert_setup_installs(
        &database,
        &[DEFAULT_CADDY, DEFAULT_REDIS],
        &[
            ("mysql", missing_mysql_track),
            ("unsupported", unsupported_track),
        ],
    )?;
    assert_no_default_runtimes(&database, &paths, &tracks)
}

#[tokio::test]
async fn demanded_resource_reassigns_persisted_port_when_non_pv_listener_occupies_it() -> Result<()>
{
    let (tempdir, paths, mut runtimes, project) = runtime_project(MAILPIT_ENV)?;
    let [stale_smtp_port, stale_dashboard_port] =
        seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    let _stale_smtp_guard = TcpListener::bind(("127.0.0.1", stale_smtp_port))?;
    let _stale_dashboard_guard = TcpListener::bind(("127.0.0.1", stale_dashboard_port))?;

    reconcile_with_mailpit(&paths, &project.id).await?;
    let database = Database::open(&paths)?;
    let ports = database.assigned_ports()?;
    for assignment in &ports {
        assert!(
            ![stale_smtp_port, stale_dashboard_port].contains(&assignment.port),
            "occupied port still assigned: {assignment:?}"
        );
    }
    let observed = (
        read_optional_dotenv(&project)?,
        &ports,
        database.runtime_observed_states()?,
    );
    runtime_settings(
        tempdir.path(),
        &[
            (ports[0].port, "<dashboard_port>"),
            (ports[1].port, "<smtp_port>"),
        ],
    )
    .bind(|| assert_debug_snapshot!(observed));
    runtimes.cleanup().await?;
    assert!(!state::fs::path_entry_exists(
        &paths.resource_runtime_metadata("mailpit", FAKE_MAILPIT_TRACK)
    )?);
    Ok(())
}

#[tokio::test]
async fn rustfs_repairs_the_bucket_and_refreshes_endpoints_after_port_reassignment() -> Result<()> {
    let (tempdir, paths, mut runtimes, project) = runtime_project(RUSTFS_BUCKET)?;
    seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
    let saved = reserve_available_rustfs_ports(&paths)?;
    let [api, console] = pv_fake::ports()?;
    let catalog =
        RuntimeCatalog::without_adapters()?.with_adapter(RustfsRuntimeAdapter::new(api, console));
    let database = Database::open(&paths)?;
    let ports = |[api, console]: [u16; 2]| [(api, "<api_port>"), (console, "<console_port>")];
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    let initial = database.resource_allocations(&project.id, "rustfs")?;
    let bucket = &initial[0].generated_name;
    let settings = runtime_settings(tempdir.path(), &ports(saved));
    let observed = (
        read_dotenv(&project)?,
        database.managed_resource_track("rustfs", RUSTFS_TRACK)?,
        rustfs_bucket_exists(&paths, bucket).await?,
        &initial,
        database.assigned_ports()?,
        database.runtime_observed_states()?,
    );
    settings.bind(|| {
        assert_debug_snapshot!(
            "rustfs_reconciliation_creates_bucket_and_renders_env",
            observed
        )
    });

    // Deleting the bucket directly also verifies that reconciliation left it empty.
    rustfs_client(&paths)?
        .delete_bucket()
        .bucket(bucket)
        .send()
        .await?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    let repaired = database.resource_allocations(&project.id, "rustfs")?;
    assert_eq!(repaired[0].env, initial[0].env);
    assert_eq!(&repaired[0].generated_name, bucket);
    let observed = (
        read_dotenv(&project)?,
        repaired,
        rustfs_bucket_exists(&paths, bucket).await?,
    );
    settings.bind(|| {
        assert_debug_snapshot!(
            "rustfs_ready_allocation_reconciliation_repairs_missing_bucket_and_preserves_env",
            observed
        )
    });

    stop_recorded_runtime(&paths, "rustfs", RUSTFS_TRACK).await?;
    let _occupied = occupy_ports(&saved).await?;
    reconcile_project_env(&paths, &project.id, &catalog).await?;
    let moved = database.resource_allocations(&project.id, "rustfs")?;
    assert_eq!(moved[0].env, initial[0].env);
    assert_eq!(&moved[0].generated_name, bucket);
    let observed = (
        read_dotenv(&project)?,
        database.managed_resource_track("rustfs", RUSTFS_TRACK)?,
        moved,
        database.assigned_ports()?,
        database.runtime_observed_states()?,
    );
    runtime_settings(tempdir.path(), &ports([api, console])).bind(|| {
        assert_debug_snapshot!(
            "rustfs_port_reassignment_renders_current_endpoint_for_ready_allocation",
            observed
        )
    });
    runtimes.cleanup().await
}

#[tokio::test]
async fn rustfs_allocation_failure_preserves_project_env_and_records_failed_runtime() -> Result<()>
{
    let (tempdir, paths, mut runtimes, project) = runtime_project(RUSTFS_BUCKET)?;
    write_fixture(&project.path.join(".env"), "EXISTING=value\n")?;
    seed_auth_rejecting_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
    reserve_available_rustfs_ports(&paths)?;

    let result = reconcile_with_rustfs(&paths, &project.id).await;
    let database = Database::open(&paths)?;
    let observed = (
        format!("{result:#?}"),
        read_dotenv(&project)?,
        database.resource_allocations(&project.id, "rustfs")?,
        database.runtime_observed_states()?,
        database.project_env_observed_state(&project.id)?,
    );
    runtime_settings(tempdir.path(), &[]).bind(|| assert_debug_snapshot!(observed));
    runtimes.cleanup().await
}

#[tokio::test]
async fn failed_ready_allocation_rechecks_block_unrelated_resource_env_refresh() -> Result<()> {
    let gateway_listeners = test_gateway_listeners()?;
    for mode in ["targeted", "project", "recording"] {
        let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
        let config = "serve: false\nenv:\n  REVISION: initial\nmailpit:\n  version: '1.0'\n  env:\n    MAIL_HOST: '${smtp_host}'\nrustfs:\n  version: '1.0'\n  allocations:\n    uploads:\n      env:\n        BUCKET: '${bucket}'\n";
        let link = |name: &str, yaml: &str| link_named_project(&paths, tempdir.path(), name, yaml);
        let broken = link("broken", config)?;
        let healthy = link(
            "healthy",
            "serve: false\nmailpit:\n  version: '1.0'\n  env:\n    MAIL_HOST: '${smtp_host}'\nrustfs:\n  version: '1.0'\n  env:\n    ENDPOINT: '${endpoint}'\n",
        )?;
        seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
        seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
        reserve_available_rustfs_ports(&paths)?;
        let catalog = RuntimeCatalog::without_adapters()?
            .with_adapter(RustfsRuntimeAdapter::DEFAULT)
            .with_adapter(MailpitRuntimeAdapter);
        let database = Database::open(&paths)?;
        let capture = |project: &ProjectRecord| allocation_state(&database, project, "rustfs");
        let check_allocations =
            |initial: &[ResourceAllocationRecord], actual: &[ResourceAllocationRecord], active| {
                let mut expected = initial.to_vec();
                for (old, new) in expected.iter_mut().zip(actual) {
                    assert!(!old.env.is_empty());
                    if old.allocation_name == "uploads" {
                        assert_eq!(old.status, ResourceAllocationStatus::Ready);
                        old.status = active;
                    } else {
                        assert_eq!(old.status, ResourceAllocationStatus::Inactive);
                    }
                    old.updated_at.clone_from(&new.updated_at);
                }
                assert_eq!(actual, expected);
            };
        let run = async |resource: &str, projects: &[&ProjectRecord]| -> Result<_> {
            let (job, result) = background_job(
                &paths,
                &gateway_listeners,
                ReconciliationScope::resource(resource, "1.0")?,
                &catalog,
            )
            .await?;
            let mut subjects = BTreeSet::new();
            if result.is_ok() {
                subjects.insert(("resource".to_owned(), format!("{resource}:1.0")));
                for project in projects {
                    subjects.insert(("project".to_owned(), project.id.clone()));
                }
            }
            assert_eq!(
                successful_subjects(&mut Database::open(&paths)?, &job.id)?,
                subjects
            );
            Ok(result)
        };

        write_project_config(&broken, &format!("{config}    retired: {{}}\n"))?;
        reconcile_project_env(&paths, &broken.id, &catalog).await?;
        write_project_config(&broken, config)?;
        reconcile_project_env(&paths, &broken.id, &catalog).await?;
        reconcile_project_env(&paths, &healthy.id, &catalog).await?;
        let earlier = if mode == "recording" {
            let project = link("already-failing", config)?;
            reconcile_project_env(&paths, &project.id, &catalog).await?;
            let initial = capture(&project)?;
            assert_eq!(initial.0.len(), 1);
            assert_eq!(initial.2.status, ProjectEnvObservedStatus::Rendered);
            Some((project, initial))
        } else {
            None
        };
        let healthy_initial = capture(&healthy)?;
        let (initial, dotenv, _) = capture(&broken)?;
        assert_eq!(initial.len(), 2);
        assert_eq!(initial[1].allocation_name, "uploads");
        let bucket = &initial[1].generated_name;
        let reason = |bucket: &str| {
            format!("RustFS admin error: failed to create bucket `{bucket}`; service error")
        };
        stop_recorded_runtime(&paths, "rustfs", RUSTFS_TRACK).await?;
        seed_auth_rejecting_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
        let execute = |sql: &str| execute_batch(&mut Database::open(&paths)?, sql);
        let mut message = format!("daemon protocol error: {}", reason(bucket));
        if mode == "project" {
            let error = reconcile_project_env(&paths, &broken.id, &catalog)
                .await
                .unwrap_err();
            assert!(
                matches!(error, DaemonError::UnexpectedProtocolResponse { reason: cause } if cause == reason(bucket))
            );
            assert_eq!(
                RuntimeSubject::resource("rustfs", RUSTFS_TRACK)
                    .status_in(&database.runtime_observed_states()?),
                Some(Failed)
            );
        } else if mode == "recording" {
            let rejected = "fixture rejected allocation readiness invalidation";
            execute(&format!(
                "CREATE TRIGGER reject_readiness_invalidation BEFORE UPDATE OF status ON resource_allocations
                 WHEN OLD.project_id = '{}' AND OLD.status = 'ready' AND NEW.status = 'desired'
                 BEGIN SELECT RAISE(FAIL, '{rejected}'); END;", broken.id
            ))?;
            let error = run("rustfs", &[]).await?.unwrap_err();
            message = format!(
                "Project `{}` Managed Resource allocation failed with `{message}`; additionally failed to record the Project failure: state error: SQLite error: {rejected}",
                broken.id
            );
            assert_eq!(error.to_string(), message);
            let DaemonError::ProjectAllocationFailureRecordingFailed {
                project_id,
                allocation,
                recording,
            } = error
            else {
                panic!("{error:?}")
            };
            assert_eq!(project_id, broken.id);
            assert!(
                matches!(*allocation, DaemonError::UnexpectedProtocolResponse { reason: cause } if cause == reason(bucket))
            );
            assert!(
                matches!(*recording, DaemonError::State(StateError::Sqlite(error)) if error.to_string() == rejected)
            );
        } else {
            run("rustfs", &[&healthy]).await??;
        }

        let (failed, env, observation) = capture(&broken)?;
        assert_eq!(env, dotenv);
        assert_eq!(observation.status, ProjectEnvObservedStatus::Failed);
        assert_eq!(observation.message, Some(message));
        if mode == "project" {
            reconcile_project_env(&paths, &healthy.id, &catalog).await?;
        }
        assert_eq!(
            RuntimeSubject::resource("rustfs", RUSTFS_TRACK)
                .status_in(&database.runtime_observed_states()?),
            Some(Running)
        );
        if let Some((project, (ready, saved_env, _))) = earlier {
            check_allocations(&initial, &failed, ResourceAllocationStatus::Ready);
            let (allocations, env, observation) = capture(&project)?;
            check_allocations(&ready, &allocations, ResourceAllocationStatus::Desired);
            assert_eq!(observation.status, ProjectEnvObservedStatus::Failed);
            assert_eq!(
                observation.message,
                Some(format!(
                    "daemon protocol error: {}",
                    reason(&ready[0].generated_name)
                ))
            );
            assert_eq!(env, saved_env);
            assert_eq!(capture(&healthy)?, healthy_initial);
            runtimes.cleanup().await?;
            continue;
        }

        check_allocations(&initial, &failed, ResourceAllocationStatus::Desired);
        assert_eq!(
            capture(&healthy)?.2.status,
            ProjectEnvObservedStatus::Rendered
        );
        let before_mailpit = capture(&broken)?;
        assert_eq!(before_mailpit.1, dotenv);
        // Even an upsert that writes the old values would be an unrelated change.
        for (action, row) in [("INSERT", "NEW"), ("UPDATE", "OLD")] {
            execute(&format!(
                "CREATE TRIGGER reject_allocation_{action} BEFORE {action} ON resource_allocations
                 WHEN {row}.project_id = '{id}' AND {row}.resource_name = 'rustfs'
                 BEGIN SELECT RAISE(FAIL, 'unrelated RustFS allocation write'); END;
                 CREATE TRIGGER reject_observation_{action} BEFORE {action} ON observed_states
                 WHEN {row}.subject_kind = 'project_env' AND {row}.subject_id = '{id}'
                 BEGIN SELECT RAISE(FAIL, 'unrelated Project observation write'); END;",
                id = broken.id,
            ))?;
        }
        write_project_config(
            &broken,
            &config.replace("REVISION: initial", "REVISION: changed"),
        )?;
        run("mailpit", &[&healthy]).await??;
        assert_eq!(capture(&broken)?, before_mailpit);
        execute(
            "DROP TRIGGER reject_allocation_insert;
                 DROP TRIGGER reject_allocation_update;
                 DROP TRIGGER reject_observation_insert;
                 DROP TRIGGER reject_observation_update;",
        )?;
        stop_recorded_runtime(&paths, "rustfs", RUSTFS_TRACK).await?;
        // The fake keeps buckets in memory, so the restarted runtime has lost the bucket and
        // this reconciliation must repair it.
        seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
        run("rustfs", &[&healthy, &broken]).await??;
        let (repaired, env, observation) = capture(&broken)?;
        check_allocations(&initial, &repaired, ResourceAllocationStatus::Ready);
        assert!(rustfs_bucket_exists(&paths, bucket).await?);
        assert_eq!(env, dotenv.replace("REVISION=initial", "REVISION=changed"));
        assert_eq!(observation.status, ProjectEnvObservedStatus::Rendered);
        runtimes.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn rustfs_runtime_receives_private_credentials_without_persisting_them() -> Result<()> {
    let (tempdir, paths, mut runtimes, project) = runtime_project(RUSTFS_BUCKET)?;
    seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
    let check = |[api, console]: [u16; 2]| -> Result<_> {
        let env = Database::open(&paths)?
            .managed_resource_track("rustfs", RUSTFS_TRACK)?
            .env;
        let path = paths.resource_runtime_metadata("rustfs", RUSTFS_TRACK);
        let source = state::fs::read_to_string(&path)?;
        let metadata: Value = serde_json::from_str(&source)?;
        let decoded = metadata.to_string();
        for key in [&env["access_key"], &env["secret_key"]] {
            assert!(
                !source.contains(key) && !decoded.contains(key),
                "RustFS keys leaked into runtime metadata"
            );
        }
        runtime_settings(
            tempdir.path(),
            &[(api, "<api_port>"), (console, "<console_port>")],
        )
        .bind(|| {
            assert_debug_snapshot!(
                "rustfs_runtime_receives_private_credentials_without_persisting_them",
                (&env, metadata)
            )
        });
        Ok([env["access_key"].clone(), env["secret_key"].clone()])
    };

    // The fake checks each request's signature against the keys it started with.
    let ports = reserve_available_rustfs_ports(&paths)?;
    reconcile_with_rustfs(&paths, &project.id).await?;
    let first = check(ports)?;
    write_project_config(&project, NO_RESOURCES)?;
    reconcile_with_rustfs(&paths, &project.id).await?;

    let ports = reserve_available_rustfs_ports(&paths)?;
    write_project_config(&project, RUSTFS_BUCKET)?;
    reconcile_with_rustfs(&paths, &project.id).await?;
    assert!(check(ports)? == first, "credentials changed across restart");
    runtimes.cleanup().await
}

#[tokio::test]
async fn adopted_resource_keeps_the_short_readiness_timeout() -> Result<()> {
    let (_tempdir, paths, mut runtimes, project) = runtime_project("mailpit:\n  version: '1.0'\n")?;
    seed_fake_mailpit_artifact_with(
        &paths,
        FAKE_MAILPIT_TRACK,
        Persona::Mailpit,
        FakeSettings {
            mailpit_after_response: MailpitAfterResponse::Unavailable,
            ..FakeSettings::default()
        },
    )?;
    reconcile_with_mailpit(&paths, &project.id).await?;

    // The same process answered the first probe but no longer serves the dashboard.
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(MailpitRuntimeAdapter);
    let clock = clock::install_fake_for_test();
    let (result, advanced) = tokio::join!(
        reconcile_project_env(&paths, &project.id, &catalog),
        clock.advance_when_waiting(&RESOURCE_READINESS_TIMEOUT),
    );
    advanced?;
    runtimes.cleanup().await?;
    assert!(matches!(
        result,
        Err(DaemonError::ReadinessTimedOut {
            timeout_ms: 15_000,
            ..
        })
    ));

    Ok(())
}

#[tokio::test]
async fn failed_mailpit_start_leaves_no_runtime_or_rendered_environment() -> Result<()> {
    enum Failure {
        NotReady,
        ExitAfterProbe,
        Removed,
    }
    for (name, failure) in [
        (
            "demanded_resource_records_failed_runtime_when_readiness_fails_before_env_rendering",
            Failure::NotReady,
        ),
        (
            "demanded_resource_cleans_runtime_files_when_process_exits_after_readiness",
            Failure::ExitAfterProbe,
        ),
        (
            "demanded_removed_track_fails_without_starting_runtime",
            Failure::Removed,
        ),
    ] {
        let (tempdir, paths, mut runtimes, project) = runtime_project(MAILPIT_ENV)?;
        let track = FAKE_MAILPIT_TRACK;
        let [smtp, dashboard] = match failure {
            Failure::NotReady => seed_unready_fake_mailpit_artifact(&paths, track)?,
            Failure::ExitAfterProbe => seed_fake_mailpit_artifact_with(
                &paths,
                track,
                Persona::Mailpit,
                FakeSettings {
                    mailpit_after_response: MailpitAfterResponse::Exit,
                    ..FakeSettings::default()
                },
            )?,
            Failure::Removed => {
                let ports = seed_fake_mailpit_artifact(&paths, track)?;
                Database::open(&paths)?.record_managed_resource_tracks_removal_intent(
                    &[ResourceTrack::new("mailpit", track)],
                    false,
                    true,
                )?;
                ports
            }
        };
        let result = if matches!(failure, Failure::NotReady) {
            reconcile_with_unready_mailpit(&paths, &project.id).await
        } else {
            reconcile_with_mailpit(&paths, &project.id).await
        };
        let database = Database::open(&paths)?;
        assert!(
            !state::fs::path_entry_exists(
                &paths.monitor_dir(&format!("resources/mailpit/{track}"))
            )?,
            "{name}"
        );
        assert_failed_mailpit_snapshot(
            tempdir.path(),
            &[(smtp, "<smtp_port>"), (dashboard, "<dashboard_port>")],
            name,
            (
                format!("{result:#?}"),
                read_optional_dotenv(&project)?,
                database.managed_resource_track("mailpit", track)?,
                database.assigned_ports()?,
                database.runtime_observed_states()?,
                runtime_files_exist(&paths, "mailpit", track)?,
                database.project_env_observed_state(&project.id)?,
            ),
        );
        runtimes.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn failed_demanded_resource_still_renews_existing_project_tls_before_returning_error()
-> Result<()> {
    let (_tempdir, paths, mut runtimes, project) = runtime_project(
        r#"env:
  TLS_CERT: "${tls.cert}"
  TLS_KEY: "${tls.key}"
mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    let dotenv_before = "USER_VALUE=preserved\n";
    write_fixture(&project.path.join(".env"), dotenv_before)?;
    let config_before = state::fs::read_to_string(&project.config_path)?;
    let local_ca = pv_fake::seed_local_ca(&paths)?;
    write_project_certificate(&paths, &project, &local_ca, 7)?;
    seed_unready_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;

    let result = reconcile_with_unready_mailpit(&paths, &project.id).await;
    let database = Database::open(&paths)?;
    let observed = database
        .project_env_observed_state(&project.id)?
        .context("expected failed Project env observation")?;

    let Err(DaemonError::ReadinessTimedOut { .. }) = result else {
        bail!("expected resource readiness timeout, got {result:#?}");
    };
    assert_eq!(observed.status, ProjectEnvObservedStatus::Failed);
    assert_eq!(read_dotenv(&project)?, dotenv_before);
    assert_eq!(
        state::fs::read_to_string(&project.config_path)?,
        config_before
    );
    assert!(crate::project_env::project_tls_files_are_current(
        &paths, &project, &local_ca,
    )?);
    runtimes.cleanup().await
}

#[tokio::test]
async fn system_reconciliation_preserves_removed_demanded_tracks() -> Result<()> {
    let track = |name| ResourceTrack::new(name, "1.0");
    let pair = ["php", "frankenphp"].map(track);
    for (removed, demanded, reported) in [
        (vec![track("mailpit")], vec![track("mailpit")], "mailpit"),
        (vec![track("php")], vec![track("frankenphp")], "php"),
        (vec![track("frankenphp")], vec![track("php")], "frankenphp"),
        (pair.to_vec(), pair.to_vec(), "frankenphp"),
    ] {
        let (_tempdir, paths) = test_home()?;
        cache_setup_defaults(&paths, &[DEFAULT_CADDY])?;
        let mut database = Database::open(&paths)?;
        let before =
            database.record_managed_resource_tracks_removal_intent(&removed, false, true)?;
        let catalog = RuntimeCatalog::without_adapters()?.with_adapter(MailpitRuntimeAdapter);
        let demands = BTreeSet::from_iter(demanded);

        let result =
            reconcile_system_resources(&paths, &catalog, &demands, download_progress(&paths)).await;

        assert!(matches!(
            result,
            Err(DaemonError::ManagedResourceTrackRemoved { resource, track })
                if resource == reported && track == "1.0"
        ));
        for record in before {
            assert_eq!(
                database.managed_resource_track(&record.resource_name, &record.track)?,
                record
            );
        }
        assert!(database.assigned_ports()?.is_empty());
        assert!(database.runtime_observed_states()?.is_empty());
        let caddy = database.managed_resource_track("caddy", "2")?;
        assert!(caddy.installed_version.is_some());
    }

    Ok(())
}

#[tokio::test]
async fn demand_change_stops_previous_runtime_when_new_runtime_readiness_fails() -> Result<()> {
    let (tempdir, paths, mut runtimes, project) = runtime_project(MAILPIT_ENV)?;
    let [old_smtp, old_dashboard] = seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;

    reconcile_with_mailpit(&paths, &project.id).await?;

    write_project_config(
        &project,
        &MAILPIT_ENV.replace(FAKE_MAILPIT_TRACK, FAKE_MAILPIT_NEXT_TRACK),
    )?;
    let [smtp, dashboard] = seed_unready_fake_mailpit_artifact(&paths, FAKE_MAILPIT_NEXT_TRACK)?;

    let result = reconcile_with_unready_mailpit(&paths, &project.id).await;
    let failure_snapshot = {
        let database = Database::open(&paths)?;
        let runtime_states = database.runtime_observed_states()?;

        (
            format!("{result:#?}"),
            read_dotenv(&project)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_NEXT_TRACK)?,
            database.assigned_ports()?,
            runtime_states,
        )
    };
    assert_failed_mailpit_snapshot(
        tempdir.path(),
        &[
            (old_smtp, "<previous_smtp>"),
            (old_dashboard, "<previous_dashboard>"),
            (smtp, "<smtp_port>"),
            (dashboard, "<dashboard_port>"),
        ],
        "demand_change_stops_previous_runtime_when_new_runtime_readiness_fails",
        failure_snapshot,
    );
    runtimes.cleanup().await
}

#[tokio::test]
async fn resource_readiness_slots_include_start_and_poll_during_preparation() -> Result<()> {
    let (_tempdir, paths, mut runtimes, project) = runtime_project(NO_RESOURCES)?;
    let tracks = ["8.0", "8.1", "8.2", "8.3", "8.4"];
    for track in tracks {
        seed_fake_mysql(&paths, track)?;
    }
    let gate = ReadinessWaveGate::new(&["8.0", "8.4"], tracks.len());
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(Arc::clone(&gate));
    let plan = tracks.map(|track| (ResourceTrack::new("mysql", track), BTreeMap::new()));
    let mut database = Database::open(&paths)?;
    let demand = BTreeSet::new();
    let reconciliation =
        reconcile_project_resources(&paths, &mut database, &catalog, &project, &plan, &demand);
    tokio::pin!(reconciliation);

    // The first track is still initializing its data directory. The other three can start.
    drive_until(&mut reconciliation, &gate.preparation.arrivals, 1).await?;
    drive_until(&mut reconciliation, &gate.probe.arrivals, 3).await?;
    gate.preparation.resume.add_permits(1);
    drive_until(&mut reconciliation, &gate.probe.arrivals, 1).await?;
    assert_eq!(gate.preparation.arrivals.available_permits(), 0);
    assert_eq!(gate.probe.arrivals.available_permits(), 0);
    gate.probe.resume.add_permits(1);
    gate.result.resume.add_permits(1);
    drive_until(&mut reconciliation, &gate.preparation.arrivals, 1).await?;
    assert_eq!(gate.probe.arrivals.available_permits(), 0);
    assert_eq!(gate.finished.available_permits(), 1);

    // While preparation of the fifth track is suspended, a sibling can still finish.
    gate.probe.resume.add_permits(1);
    gate.result.resume.add_permits(1);
    drive_until(&mut reconciliation, &gate.finished, 2).await?;
    gate.preparation.resume.add_permits(1);
    drive_until(&mut reconciliation, &gate.probe.arrivals, 1).await?;
    gate.probe.resume.add_permits(tracks.len() - 2);
    gate.result.resume.add_permits(tracks.len() - 2);
    real::timeout(Duration::from_secs(5), &mut reconciliation).await??;

    assert_eq!(gate.allocated_tracks(), tracks);
    runtimes.cleanup().await
}

#[tokio::test]
async fn resource_readiness_wave_recovers_after_cancellation_and_stays_db_free() -> Result<()> {
    let (_tempdir, paths, mut runtimes, project) = runtime_project(NO_RESOURCES)?;
    let ready_tracks = ["8.0", "8.1"];
    for track in ready_tracks {
        seed_fake_mysql(&paths, track)?;
    }
    let cancelled_gate = ReadinessWaveGate::new(&[], 1);
    let cancelled_catalog =
        RuntimeCatalog::without_adapters()?.with_adapter(Arc::clone(&cancelled_gate));
    let plan = [
        ResourceTrack::new("unsupported", "1"),
        ResourceTrack::new("mysql", ready_tracks[0]),
        ResourceTrack::new("mysql", ready_tracks[1]),
    ]
    .map(|resource| (resource, BTreeMap::new()));
    let mut database = Database::open(&paths)?;
    let demand = BTreeSet::new();
    {
        let reconciliation = reconcile_project_resources(
            &paths,
            &mut database,
            &cancelled_catalog,
            &project,
            &plan,
            &demand,
        );
        tokio::pin!(reconciliation);

        drive_until(&mut reconciliation, &cancelled_gate.probe.arrivals, 2).await?;
        cancelled_gate.probe.resume.add_permits(1);
        cancelled_gate.result.resume.add_permits(1);
        drive_until(&mut reconciliation, &cancelled_gate.allocation.arrivals, 1).await?;
    }
    let [committed]: [String; 1] = cancelled_gate
        .allocated_tracks()
        .try_into()
        .expect("one allocation before cancellation");
    let cancelled_runtime_states = database.runtime_observed_states()?;
    let mut cancelled_pids = BTreeMap::new();
    for track in ready_tracks {
        let metadata = paths.resource_runtime_metadata("mysql", track);
        assert_eq!(
            RuntimeSubject::resource("mysql", track).status_in(&cancelled_runtime_states)
                == Some(Running),
            committed == track
        );
        let pid = runtime_pid(&metadata)?;
        let adopted = supervisor::adopt_recorded(&paths, &metadata)?
            .with_context(|| format!("cancelled mysql {track} runtime was not live"))?;
        assert_eq!(adopted.pid(), pid);
        cancelled_pids.insert(track, pid);
    }

    let gate = ReadinessWaveGate::new(&[], 0);
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(Arc::clone(&gate));
    let result = {
        let reconciliation =
            reconcile_project_resources(&paths, &mut database, &catalog, &project, &plan, &demand);
        tokio::pin!(reconciliation);

        drive_until(&mut reconciliation, &gate.probe.arrivals, 2).await?;
        assert_eq!(gate.probe.arrivals.available_permits(), 0);

        let mut lock_connection = Connection::open(paths.db())?;
        let write_lock =
            lock_connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        gate.probe.resume.add_permits(ready_tracks.len());
        drive_until(&mut reconciliation, &gate.result.arrivals, 2).await?;
        assert!(gate.allocated_tracks().is_empty());
        drop(write_lock);

        gate.result.resume.add_permits(1);
        drive_until(&mut reconciliation, &gate.allocation.arrivals, 1).await?;
        assert_eq!(gate.allocated_tracks().len(), 1);
        assert_eq!(gate.finished.available_permits(), 1);
        gate.result.resume.add_permits(1);
        drive_until(&mut reconciliation, &gate.finished, 2)
            .await
            .context("sibling readiness stopped during allocation")?;
        gate.allocation.resume.add_permits(ready_tracks.len());
        real::timeout(Duration::from_secs(5), &mut reconciliation).await?
    };
    let runtime_states = database.runtime_observed_states()?;
    assert_eq!(gate.allocated_tracks(), ready_tracks);
    assert_eq!(cancelled_gate.allocated_tracks(), [committed]);

    for track in ready_tracks {
        assert_eq!(
            runtime_pid(&paths.resource_runtime_metadata("mysql", track))?,
            cancelled_pids[track]
        );
        assert_eq!(
            RuntimeSubject::resource("mysql", track).status_in(&runtime_states),
            Some(Running)
        );
    }
    assert!(matches!(
        result,
        Err(DaemonError::UnsupportedManagedResourceRuntime { resource })
            if resource == "unsupported"
    ));
    runtimes.cleanup().await
}

#[tokio::test]
async fn redis_reuses_ready_prefix_and_refreshes_env_on_port_reassignment() -> Result<()> {
    let (tempdir, paths, mut runtimes, project) = runtime_project(REDIS_PROJECT)?;
    seed_redis_fixture_artifact(&paths, REDIS_TRACK)?;
    let initial_port = seed_redis_runtime_port(&paths)?;
    let production = RuntimeCatalog::production()?;
    reconcile_project_env(&paths, &project.id, &production).await?;
    let database = Database::open(&paths)?;
    let config = paths.resource_runtime_config("redis", REDIS_TRACK);
    let original_file = state::fs::file_identity(&config)?.context("missing Redis config")?;
    let observed = (
        runtime_arguments(&paths, "redis", REDIS_TRACK)?,
        state::fs::read_to_string(&config)?,
    );
    runtime_settings(tempdir.path(), &[(initial_port, "<redis_port>")]).bind(|| {
        assert_debug_snapshot!(
            "redis_process_spec_disables_rdb_enables_aof_and_preserves_process_title",
            observed
        )
    });
    let check_ready = |port| -> Result<_> {
        let allocations = database.resource_allocations(&project.id, "redis")?;
        let track = database.managed_resource_track("redis", REDIS_TRACK)?;
        let context = database.project_env_context(&project.id)?;
        let redis = &context.resources["redis"];
        assert_eq!(redis.values, track.env);
        assert_eq!(
            redis.allocations["cache"].generated_name,
            allocations[0].generated_name
        );
        assert_eq!(redis.allocations["cache"].values, allocations[0].env);
        let observed = (
            read_dotenv(&project)?,
            track,
            &allocations,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        );
        runtime_settings(tempdir.path(), &[(port, "<redis_port>")])
            .bind(|| assert_debug_snapshot!("redis_ready_prefix_and_env", observed));
        Ok((allocations, context))
    };
    let (original, context) = check_ready(initial_port)?;
    assert_eq!(
        database.project_managed_resources(&project.id)?,
        [ResourceTrack::new("redis", REDIS_TRACK)]
    );

    // Reconciliation updates the timestamp, but must reuse the ready prefix and its env.
    reconcile_project_env(&paths, &project.id, &production).await?;
    assert_eq!(state::fs::file_identity(&config)?, Some(original_file));
    let (repeated, refreshed) = check_ready(initial_port)?;
    assert_eq!(repeated[0].id, original[0].id);
    assert_eq!(refreshed, context);

    let replacement_port = pv_fake::port()?;
    let catalog = RuntimeCatalog::without_adapters()?
        .with_adapter(RedisRuntimeAdapter::new(replacement_port));
    stop_recorded_runtime(&paths, "redis", REDIS_TRACK).await?;
    let redis_port_guard = occupy_ports(&[initial_port]).await?;

    reconcile_project_env(&paths, &project.id, &catalog).await?;
    assert_ne!(initial_port, replacement_port);
    assert_ne!(state::fs::read_to_string(&config)?, observed.1);
    check_ready(replacement_port)?;
    drop(redis_port_guard);
    write_project_config(&project, NO_RESOURCES)?;
    reconcile_project_env(&paths, &project.id, &production).await?;
    runtimes.cleanup().await
}

async fn reconcile_track(
    paths: &PvPaths,
    name: &str,
    track: &str,
    catalog: &RuntimeCatalog,
) -> Result<()> {
    let mut database = Database::open(paths)?;
    let projects = database.projects_demanding_managed_resource_track(name, track)?;
    let (_, failures) = reconcile_persisted_resource_track(
        paths,
        &mut database,
        &ResourceTrack::new(name, track),
        catalog,
        &projects,
        download_progress(paths),
    )
    .await?;
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

fn runtime_project(config: &str) -> Result<(Utf8TempDir, PvPaths, RuntimeGuard, ProjectRecord)> {
    let (tempdir, paths, runtimes) = RuntimeGuard::home()?;
    let project = link_project(&paths, &tempdir.path().join("project"), "acme.test", config)?;
    Ok((tempdir, paths, runtimes, project))
}

async fn reconcile_with_mailpit(paths: &PvPaths, project_id: &str) -> crate::Result<()> {
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(MailpitRuntimeAdapter);
    reconcile_project_env(paths, project_id, &catalog).await?;
    Ok(())
}

async fn reconcile_with_rustfs(paths: &PvPaths, project_id: &str) -> Result<()> {
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(RustfsRuntimeAdapter::DEFAULT);
    reconcile_project_env(paths, project_id, &catalog).await?;
    Ok(())
}

async fn reconcile_with_unready_mailpit(paths: &PvPaths, project_id: &str) -> crate::Result<()> {
    clock::install_fake_for_test().advance_when_waiting_in_background(&RESOURCE_STARTUP_TIMEOUT);
    reconcile_with_mailpit(paths, project_id).await
}

fn postgres_lifecycle(fake: &InstalledFake) -> Result<Vec<&'static str>> {
    Ok(fake
        .events()?
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Started { .. } => Some("started"),
            EventKind::Exit { code: 0 } => Some("clean exit"),
            EventKind::Exit { .. } => Some("failed"),
            _ => None,
        })
        .collect())
}

fn postgres_pid(paths: &PvPaths) -> Result<u32> {
    runtime_pid(&paths.resource_runtime_metadata("postgres", POSTGRES_TRACK))
}

fn postgres_fixture(
    paths: &PvPaths,
    root: &Utf8Path,
) -> Result<(ProjectRecord, InstalledFake, u16)> {
    Ok((
        link_postgres_project(paths, root, POSTGRES_TRACK)?,
        seed_postgres_fixture_artifact(paths, POSTGRES_TRACK)?,
        reserve_postgres_port(paths)?,
    ))
}

fn link_postgres_project(paths: &PvPaths, root: &Utf8Path, track: &str) -> Result<ProjectRecord> {
    let config = format!(
        r#"postgres:
  version: "{track}"
  env:
    PGHOST: "${{host}}"
    PGPASSWORD: "${{password}}"
    PGPORT: "${{port}}"
    PGUSER: "${{username}}"
  allocations:
    app-db:
      env:
        DATABASE_URL: "${{url}}"
        DB_DATABASE: "${{database}}"
        DB_HOST: "${{host}}"
        DB_PASSWORD: "${{password}}"
        DB_PORT: "${{port}}"
        DB_USERNAME: "${{username}}"
"#
    );

    link_project(paths, &root.join("project"), "acme.test", &config)
}

fn reserve_available_rustfs_ports(paths: &PvPaths) -> Result<[u16; 2]> {
    let mut database = Database::open(paths)?;
    Ok([
        pv_fake::seed_resource_port(&mut database, "rustfs", RUSTFS_TRACK, "api")?,
        pv_fake::seed_resource_port(&mut database, "rustfs", RUSTFS_TRACK, "console")?,
    ])
}

fn reserve_postgres_port(paths: &PvPaths) -> Result<u16> {
    pv_fake::seed_resource_port(
        &mut Database::open(paths)?,
        "postgres",
        POSTGRES_TRACK,
        "postgres",
    )
}

async fn connect_postgres_admin(port: u16) -> Result<PgPool> {
    Ok(PgPool::connect_with(super::sql::postgres_options(port)).await?)
}

async fn occupy_ports(ports: &[u16]) -> Result<Vec<TcpListener>> {
    let deadline = real::now() + Duration::from_secs(3);
    loop {
        let listeners = ports
            .iter()
            .map(|&port| TcpListener::bind(("127.0.0.1", port)))
            .collect::<std::io::Result<Vec<_>>>();
        match listeners {
            Ok(listeners) => return Ok(listeners),
            Err(error) if real::now() >= deadline => {
                bail!("timed out waiting for ports {ports:?}: {error}")
            }
            Err(_) => clock::poll(Duration::from_millis(10)).await,
        }
    }
}

/// An S3 client signed with the keys PV recorded for the RustFS track.
fn rustfs_client(paths: &PvPaths) -> Result<aws_sdk_s3::Client> {
    let track = Database::open(paths)?.managed_resource_track("rustfs", RUSTFS_TRACK)?;

    Ok(super::rustfs::s3_client(&track.env)?)
}

async fn stop_recorded_runtime(paths: &PvPaths, resource: &str, track: &str) -> Result<()> {
    if let Some(process) =
        supervisor::adopt_recorded(paths, &paths.resource_runtime_metadata(resource, track))?
    {
        process.stop(Duration::from_secs(1)).await?;
    }
    Ok(())
}

async fn rustfs_bucket_exists(paths: &PvPaths, bucket: &str) -> Result<bool> {
    match rustfs_client(paths)?
        .head_bucket()
        .bucket(bucket)
        .send()
        .await
    {
        Ok(_output) => Ok(true),
        Err(error)
            if error
                .as_service_error()
                .is_some_and(HeadBucketError::is_not_found) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

const REDIS_PROJECT: &str = r#"redis:
  version: "7.2"
  env:
    REDIS_HOST: "${host}"
    REDIS_PORT: "${port}"
    REDIS_URL: "${url}"
  allocations:
    cache:
      env:
        CACHE_REDIS_HOST: "${host}"
        CACHE_REDIS_PORT: "${port}"
        CACHE_REDIS_PREFIX: "${prefix}"
        CACHE_REDIS_URL: "${url}"
"#;

fn seed_fake_mailpit_artifact(paths: &PvPaths, track: &str) -> Result<[u16; 2]> {
    seed_fake_mailpit_artifact_with(paths, track, Persona::Mailpit, FakeSettings::default())
}

async fn reconcile_without_demand(paths: &PvPaths, catalog: &RuntimeCatalog) -> crate::Result<()> {
    reconcile_system_resources(paths, catalog, &BTreeSet::new(), download_progress(paths)).await
}

fn desired_setup_tracks(paths: &PvPaths, tracks: &[(&str, &str)]) -> Result<Database> {
    let mut database = Database::open(paths)?;
    for (resource_name, track) in tracks {
        database.request_managed_resource_install(resource_name, track)?;
    }

    Ok(database)
}

fn setup_plan(paths: &PvPaths, tracks: &[(&str, &str)]) -> Result<(RuntimeCatalog, InstallPlan)> {
    let database = desired_setup_tracks(paths, tracks)?;
    let mut catalog = RuntimeCatalog::production()?;
    catalog.manifest_url = Some(MANIFEST_URL.to_owned());
    let installs = InstallScope::System.plan(&database, &catalog, BTreeSet::new())?;
    Ok((catalog, installs))
}

pub(crate) fn offline_catalog() -> Result<RuntimeCatalog> {
    let mut catalog = RuntimeCatalog::production()?;
    catalog.manifest_url = Some(super::OFFLINE_MANIFEST_URL.to_owned());
    Ok(catalog)
}

fn assert_setup_installs(
    database: &Database,
    installed: &[SetupDefault],
    pending: &[(&str, &str)],
) -> Result<()> {
    let tracks = database.managed_resource_tracks()?;
    assert_eq!(tracks.len(), installed.len() + pending.len(), "{tracks:?}");
    for track in tracks {
        let key = track.key();
        assert_eq!(
            track.desired_state,
            ManagedResourceDesiredState::Installed,
            "{key:?}"
        );
        if let Some(&(_, _, version)) = installed.iter().find(|&&fixture| setup_key(fixture) == key)
        {
            assert_eq!(track.installed_version.as_deref(), Some(version), "{key:?}");
            let path = track
                .current_artifact_path
                .context("missing setup release")?
                .join(fixture_executable(&track.resource_name));
            assert!(state::fs::path_is_file(&path)?, "missing {path}");
        } else {
            assert!(pending.contains(&key), "unexpected track {track:?}");
            assert!(
                track.installed_version.is_none() && track.current_artifact_path.is_none(),
                "{track:?}"
            );
        }
    }
    Ok(())
}

fn assert_no_default_runtimes(
    database: &Database,
    paths: &PvPaths,
    tracks: &[(&str, &str)],
) -> Result<()> {
    assert!(database.assigned_ports()?.is_empty());
    for state in database.runtime_observed_states()? {
        assert_eq!(state.status, Stopped, "{state:?}");
    }
    for (resource, track) in tracks {
        assert_eq!(
            runtime_files_exist(paths, resource, track)?,
            RuntimeFilePresence::default(),
            "{resource} {track}"
        );
    }
    Ok(())
}

fn cache_setup_defaults(paths: &PvPaths, fixtures: &[SetupDefault]) -> Result<()> {
    pv_fake::install_monitor(paths)?;
    let mut resources = Vec::new();
    for &(name, track, version) in fixtures {
        let artifact = TestArtifact::stub(name, track, version)?;
        artifact.cache(paths)?;
        resources.push(artifact.resource);
    }
    write_fixture(
        &paths.downloads().join("manifest.json"),
        &manifest(&resources),
    )
}

fn remote_setup_defaults(fixtures: &[SetupDefault]) -> Result<(String, BTreeMap<String, Vec<u8>>)> {
    let mut resources = Vec::new();
    let mut archives = BTreeMap::new();
    for &(name, track, version) in fixtures {
        let artifact = TestArtifact::stub(name, track, version)?;
        resources.push(artifact.resource);
        archives.insert(artifact.url, artifact.archive);
    }
    Ok((manifest(&resources), archives))
}

fn seed_fake_mailpit_artifact_with(
    paths: &PvPaths,
    track: &str,
    persona: Persona,
    settings: FakeSettings,
) -> Result<[u16; 2]> {
    seed_release(
        paths,
        "mailpit",
        track,
        FAKE_MAILPIT_ARTIFACT_VERSION,
        |release| pv_fake::install_with_settings(&release.join("bin/mailpit"), persona, settings),
    )?;
    seed_mailpit_ports(&mut Database::open(paths)?, track)
}

/// A runtime that stays alive and never serves its dashboard.
fn seed_unready_fake_mailpit_artifact(paths: &PvPaths, track: &str) -> Result<[u16; 2]> {
    seed_fake_mailpit_artifact_with(paths, track, Persona::LongRunning, FakeSettings::default())
}

fn seed_fake_mysql(paths: &PvPaths, track: &str) -> Result<u16> {
    seed_release(
        paths,
        "mysql",
        track,
        FAKE_SQL_ARTIFACT_VERSION,
        |release| pv_fake::install(&release.join("bin/mysqld"), Persona::LongRunning),
    )?;
    pv_fake::seed_resource_port(&mut Database::open(paths)?, "mysql", track, "mysql")
}

fn seed_postgres_fixture_artifact(paths: &PvPaths, track: &str) -> Result<InstalledFake> {
    seed_postgres_fixture_artifact_with(paths, track, Persona::Postgres)
}

fn seed_postgres_fixture_artifact_with(
    paths: &PvPaths,
    track: &str,
    postgres: Persona,
) -> Result<InstalledFake> {
    seed_release(
        paths,
        "postgres",
        track,
        &format!("{track}.0-pv1"),
        |release| install_postgres_fakes(release, postgres),
    )
}

fn seed_redis_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_release(paths, "redis", track, REDIS_ARTIFACT_VERSION, |release| {
        pv_fake::install(&release.join("bin/redis-server"), Persona::RedisServer)
    })?;
    Ok(())
}

fn seed_rustfs_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_rustfs_fixture_artifact_with(paths, track, FakeSettings::default())
}

/// A RustFS that refuses PV's keys, as a real one started with other keys does.
fn seed_auth_rejecting_rustfs_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_rustfs_fixture_artifact_with(
        paths,
        track,
        FakeSettings {
            rustfs_reject_credentials: true,
            ..FakeSettings::default()
        },
    )
}

fn seed_rustfs_fixture_artifact_with(
    paths: &PvPaths,
    track: &str,
    settings: FakeSettings,
) -> Result<()> {
    seed_release(paths, "rustfs", track, RUSTFS_ARTIFACT_VERSION, |release| {
        pv_fake::install_with_settings(&release.join("bin/rustfs"), Persona::Rustfs, settings)
    })?;
    Ok(())
}

fn seed_redis_runtime_port(paths: &PvPaths) -> Result<u16> {
    pv_fake::seed_resource_port(&mut Database::open(paths)?, "redis", REDIS_TRACK, "redis")
}

/// Polls the reconciliation in the test task so dropping the future exercises cancellation.
async fn drive_until<T: Debug>(
    reconciliation: &mut (impl Future<Output = T> + Unpin),
    arrivals: &Semaphore,
    count: u32,
) -> Result<()> {
    tokio::select! {
        result = reconciliation => bail!("reconciliation finished early: {result:#?}"),
        permits = real::timeout(Duration::from_secs(5), arrivals.acquire_many(count)) => {
            permits??.forget();
            Ok(())
        }
    }
}

#[async_trait]
impl ManagedResourceRuntimeAdapter for Arc<ReadinessWaveGate> {
    fn resource_name(&self) -> &'static str {
        "mysql"
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        &[("mysql", 3306)]
    }

    async fn prepare_runtime(
        &self,
        _paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> crate::Result<()> {
        if self.preparation_tracks.contains(&context.track.as_str()) {
            self.preparation.pause().await;
        }
        Ok(())
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> crate::Result<ProcessSpec> {
        let track = Database::open(paths)?
            .managed_resource_track(&context.resource_name, &context.track)?;
        assert!(track.env.contains_key("host"));
        assert_eq!(track.env, context.env);
        assert_eq!(self.record_phase(&context.track, "built"), None);
        let config_path = paths.resource_runtime_config(&context.resource_name, &context.track);
        state::fs::write_sensitive_file(&config_path, "{}")?;
        context.process_spec(paths, config_path, Vec::new())
    }

    fn readiness(&self, context: &ManagedResourceRuntimeContext) -> crate::Result<ReadinessCheck> {
        let track = context.track.clone();
        let gate = Arc::clone(self);
        Ok(ReadinessCheck::admin(format!("mysql:{track}"), move || {
            let gate = Arc::clone(&gate);
            let track = track.clone();
            Box::pin(async move {
                gate.probe.pause().await;
                gate.result.pause().await;
                assert_eq!(gate.record_phase(&track, "ready"), Some("built"));
                gate.finished.add_permits(1);
                Ok(())
            })
        }))
    }

    fn resource_env(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> crate::Result<EnvContextValues> {
        Ok(sql_env(
            SqlEngine::Mysql,
            context.required_port("mysql")?,
            None,
        ))
    }

    async fn reconcile_allocations(
        &self,
        _paths: &PvPaths,
        _database: &mut Database,
        context: &ManagedResourceRuntimeContext,
        _allocations: &[ResourceAllocationRecord],
    ) -> crate::Result<()> {
        assert_eq!(
            self.record_phase(&context.track, "allocated"),
            Some("ready")
        );
        self.allocation.pause().await;
        Ok(())
    }
}

struct Checkpoint {
    arrivals: Semaphore,
    resume: Semaphore,
}

impl Checkpoint {
    fn new(permits: usize) -> Self {
        Self {
            arrivals: Semaphore::new(0),
            resume: Semaphore::new(permits),
        }
    }

    async fn pause(&self) {
        self.arrivals.add_permits(1);
        self.resume.acquire().await.unwrap().forget();
    }
}

struct ReadinessWaveGate {
    phases: Mutex<BTreeMap<String, &'static str>>,
    preparation_tracks: &'static [&'static str],
    preparation: Checkpoint,
    probe: Checkpoint,
    result: Checkpoint,
    finished: Semaphore,
    allocation: Checkpoint,
}

impl ReadinessWaveGate {
    fn new(preparation_tracks: &'static [&'static str], allocations: usize) -> Arc<Self> {
        Arc::new(Self {
            phases: Mutex::default(),
            preparation_tracks,
            preparation: Checkpoint::new(0),
            probe: Checkpoint::new(0),
            result: Checkpoint::new(0),
            finished: Semaphore::new(0),
            allocation: Checkpoint::new(allocations),
        })
    }

    fn record_phase(&self, track: &str, phase: &'static str) -> Option<&'static str> {
        self.phases.lock().unwrap().insert(track.to_owned(), phase)
    }

    fn allocated_tracks(&self) -> Vec<String> {
        self.phases
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, phase)| **phase == "allocated")
            .map(|(track, _)| track.clone())
            .collect()
    }
}

pub(super) fn runtime_settings(tempdir: &Utf8Path, ports: &[(u16, &str)]) -> Settings {
    let mut settings = timestamp_settings();
    settings.add_filter(&escape(tempdir.as_str()), "<tempdir>");
    settings.add_filter(
        r#"project_id: "[a-z0-9]{10}""#,
        r#"project_id: "<project_id>""#,
    );
    settings.add_filter(
        r#"((?:S3_SECRET_KEY|AWS_SECRET_ACCESS_KEY)=|"(?:RUSTFS_SECRET_KEY|secret_key)": ")[0-9a-f]{32}"#,
        "$1<secret_key>",
    );
    settings.add_filter(r#""pid": Number\(\d+\)"#, r#""pid": Number(<pid>)"#);
    settings.add_filter(
        r#""monitor_instance": String\("[0-9a-f]{32}"\)"#,
        r#""monitor_instance": String("<monitor-instance>")"#,
    );
    settings.add_filter(r"sha256:v1:[0-9a-f]{64}", "sha256:v1:<fingerprint>");
    for (port, label) in ports {
        settings.add_filter(&format!(r"\b{port}\b"), *label);
    }
    settings
}

fn assert_failed_mailpit_snapshot(
    tempdir: &Utf8Path,
    ports: &[(u16, &str)],
    name: &'static str,
    snapshot: impl Debug,
) {
    let mut settings = runtime_settings(tempdir, ports);
    // The last probe can lose the race to the test clock.
    settings.add_filter(
        r"I/O error: (Connection refused|Connection reset by peer) \(os error \d+\)|I/O error: HTTP readiness returned non-success status|deadline has elapsed",
        "I/O error: readiness unavailable",
    );
    settings.bind(|| assert_debug_snapshot!(name, snapshot));
}

fn runtime_files_exist(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
) -> Result<RuntimeFilePresence> {
    Ok(RuntimeFilePresence {
        metadata: state::fs::path_entry_exists(
            &paths.resource_runtime_metadata(resource_name, track),
        )?,
        config: state::fs::path_entry_exists(&paths.resource_runtime_config(resource_name, track))?,
    })
}

fn make_fifo(path: &Utf8Path) -> Result<()> {
    let status = Command::new("/usr/bin/mkfifo").arg(path).status()?;
    if !status.success() {
        bail!("mkfifo failed for {path}: {status}");
    }
    Ok(())
}
