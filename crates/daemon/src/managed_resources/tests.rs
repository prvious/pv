use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Debug;
use std::io::Write as _;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use crate::{
    DaemonError, ProcessSupervisor,
    jobs::{DaemonDownloadProgress, enqueue_reconciliation_job},
    managed_resources::{
        ManagedResourceRuntimeAdapter, ManagedResourceRuntimeCatalog,
        ManagedResourceRuntimeContext, RESOURCE_READINESS_TIMEOUT,
        mysql::{RecordingMysqlAdmin, mysql_runtime_catalog_with_recording_admin},
        reconcile_persisted_resource_track_for_projects_with_progress,
    },
    project_env::{DemandedResourceTrack, reconcile_project_env_with_runtime_catalog},
    reconciliation::{EnqueueResult, ReconciliationQueue, ReconciliationScope},
};
use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::operation::head_bucket::HeadBucketError;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use futures_util::StreamExt;
use insta::{Settings, assert_debug_snapshot};
use platform::clock::{self, real};
use platform::loopback_tcp_port_available;
use protocol::{DaemonResponse, ResponseStatus};
use pv_fake::{EventKind, FakeSettings, Pause, Persona};
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256,
};
use resources::{
    ManagedResourceCommandError, ResourceAdapter, ResourceName, ResourcesError,
    RuntimeArtifactAdapter, TargetPlatform,
};
use rusqlite::{Connection, TransactionBehavior};
use rustix::process::{Pid, test_kill_process, test_kill_process_group};
use serde::Deserialize;

use sqlx::postgres::PgPool;
use state::{
    Database, EnvContextValues, JobDiagnosticSubject, JobStatus, LinkProjectInput,
    ManagedResourceDesiredState, PortOwner, PortRequest, PostgresPreloadLibrary,
    ProjectEnvObservedStatus, ProjectManagedResourceInput, ProjectRecord, PvPaths,
    ResourceAllocationInput, ResourceAllocationRecord, ResourceAllocationStatus,
    RuntimeObservedStatus, RuntimeSubject, StateError,
};
use time::{Duration as CertificateDuration, OffsetDateTime};
use tokio::net::UnixStream;
use tokio::sync::Semaphore;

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
const SETUP_DEFAULT_PHP_TRACK: &str = "8.5";
const SETUP_DEFAULT_PHP_ARTIFACT_VERSION: &str = "8.5.0-pv1";
const SETUP_DEFAULT_CADDY_TRACK: &str = "2";
const SETUP_DEFAULT_CADDY_ARTIFACT_VERSION: &str = "2.11.4-pv1";
const SETUP_DEFAULT_COMPOSER_TRACK: &str = "2";
const SETUP_DEFAULT_COMPOSER_ARTIFACT_VERSION: &str = "2.8.0-pv1";
const SETUP_DEFAULT_MYSQL_TRACK: &str = "8.4";
const SETUP_DEFAULT_MYSQL_ARTIFACT_VERSION: &str = "8.4.0-pv1";
const SETUP_DEFAULT_POSTGRES_TRACK: &str = "18";
const SETUP_DEFAULT_POSTGRES_ARTIFACT_VERSION: &str = "18.0-pv1";
const SETUP_DEFAULT_REDIS_TRACK: &str = "8.8";
const SETUP_DEFAULT_REDIS_ARTIFACT_VERSION: &str = "8.8.0-pv1";
const SETUP_DEFAULT_MAILPIT_TRACK: &str = "1";
const SETUP_DEFAULT_MAILPIT_ARTIFACT_VERSION: &str = "1.27.0-pv1";
const SETUP_DEFAULT_RUSTFS_TRACK: &str = "1";
const SETUP_DEFAULT_RUSTFS_ARTIFACT_VERSION: &str = "1.0.0-pv1";
const OFFLINE_TEST_MANIFEST_URL: &str = "https://127.0.0.1:9/manifest.json";
const TEST_ARTIFACT_MANIFEST_URL: &str = "https://artifacts.example.test/manifest.json";
const EMPTY_ARTIFACT_MANIFEST: &str = r#"
{
  "schema_version": 1,
  "minimum_pv_version": "0.1.0",
  "resources": []
}
"#;

/// Installs the test monitor PV starts runtimes through, then stops every runtime the test's PV
/// home still runs, as `pv daemon:disable` does. A test that dies first leaves them to the test
/// process's lifeline.
pub(super) struct ManagedResourceFixtureGuard {
    paths: PvPaths,
    cleaned: bool,
}

impl ManagedResourceFixtureGuard {
    pub(super) fn new(paths: &PvPaths) -> Result<Self> {
        pv_fake::install_monitor(paths)?;

        Ok(Self {
            paths: paths.clone(),
            cleaned: false,
        })
    }

    pub(super) async fn cleanup(&mut self) -> Result<()> {
        crate::stop_recorded_runtimes(self.paths.clone()).await?;
        self.cleaned = true;

        Ok(())
    }
}

impl Drop for ManagedResourceFixtureGuard {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }

        let paths = &self.paths;
        let cleanup_result = std::thread::scope(|scope| {
            let cleanup_thread = std::thread::Builder::new()
                .name("pv-resource-fixture-cleanup".to_owned())
                .spawn_scoped(scope, || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| anyhow!("cleanup runtime construction failed: {error}"))?;
                    runtime
                        .block_on(crate::stop_recorded_runtimes(paths.clone()))
                        .map_err(anyhow::Error::from)
                });
            match cleanup_thread {
                Ok(cleanup_thread) => match cleanup_thread.join() {
                    Ok(result) => result.map_err(|error| format!("{error:#}")),
                    Err(_panic) => Err("cleanup thread panicked".to_owned()),
                },
                Err(error) => Err(format!("cleanup thread construction failed: {error}")),
            }
        });

        if let Err(failure) = cleanup_result {
            let mut standard_error = std::io::stderr().lock();
            let _write_result = writeln!(
                standard_error,
                "managed resource fixture cleanup failed: {failure}"
            );
        }
    }
}

fn fixture_identity_is_absent(pid: u64) -> Result<bool> {
    let raw_pid =
        i32::try_from(pid).with_context(|| format!("fixture pid `{pid}` is too large"))?;
    let process_pid =
        Pid::from_raw(raw_pid).ok_or_else(|| anyhow!("invalid fixture pid `{pid}`"))?;

    let leader_absent = match test_kill_process(process_pid) {
        // A zombie has exited; its parent, the test process, reaps it.
        Ok(()) => platform::process_is_zombie(u32::try_from(pid)?)?,
        Err(rustix::io::Errno::SRCH) => true,
        Err(rustix::io::Errno::PERM) => false,
        Err(error) => bail!("failed to inspect fixture pid {pid}: {error}"),
    };
    let group_absent = match test_kill_process_group(process_pid) {
        Ok(()) => false,
        // Fixture runtimes run as this user. A group we cannot signal is not
        // the owned group, even if its numeric PGID has been reused.
        Err(rustix::io::Errno::SRCH | rustix::io::Errno::PERM) => true,
        Err(error) => bail!("failed to inspect fixture process group {pid}: {error}"),
    };

    Ok(leader_absent && group_absent)
}

const SETUP_DEFAULT_POSTGRES_SUPPORT_FILES: &[(&str, &str)] =
    &[("bin/initdb", "#!/bin/sh\nexit 0\n")];
const SETUP_DEFAULT_FIXTURES: &[SetupDefaultFixture] = &[
    SetupDefaultFixture {
        resource_name: "caddy",
        track: SETUP_DEFAULT_CADDY_TRACK,
        artifact_version: SETUP_DEFAULT_CADDY_ARTIFACT_VERSION,
        archive_file_name: "caddy-2.11.4-pv1-any.tar.gz",
        executable_relative_path: "bin/caddy",
        support_files: &[],
    },
    SetupDefaultFixture {
        resource_name: "composer",
        track: SETUP_DEFAULT_COMPOSER_TRACK,
        artifact_version: SETUP_DEFAULT_COMPOSER_ARTIFACT_VERSION,
        archive_file_name: "composer-2.8.0-pv1-any.tar.gz",
        executable_relative_path: "composer.phar",
        support_files: &[],
    },
    SetupDefaultFixture {
        resource_name: "frankenphp",
        track: SETUP_DEFAULT_PHP_TRACK,
        artifact_version: SETUP_DEFAULT_PHP_ARTIFACT_VERSION,
        archive_file_name: "frankenphp-8.5.0-pv1-any.tar.gz",
        executable_relative_path: "bin/frankenphp",
        support_files: &[],
    },
    SetupDefaultFixture {
        resource_name: "mailpit",
        track: SETUP_DEFAULT_MAILPIT_TRACK,
        artifact_version: SETUP_DEFAULT_MAILPIT_ARTIFACT_VERSION,
        archive_file_name: "mailpit-1.27.0-pv1-any.tar.gz",
        executable_relative_path: "bin/mailpit",
        support_files: &[],
    },
    SetupDefaultFixture {
        resource_name: "mysql",
        track: SETUP_DEFAULT_MYSQL_TRACK,
        artifact_version: SETUP_DEFAULT_MYSQL_ARTIFACT_VERSION,
        archive_file_name: "mysql-8.4.0-pv1-any.tar.gz",
        executable_relative_path: "bin/mysqld",
        support_files: &[],
    },
    SetupDefaultFixture {
        resource_name: "php",
        track: SETUP_DEFAULT_PHP_TRACK,
        artifact_version: SETUP_DEFAULT_PHP_ARTIFACT_VERSION,
        archive_file_name: "php-8.5.0-pv1-any.tar.gz",
        executable_relative_path: "bin/php",
        support_files: &[],
    },
    SetupDefaultFixture {
        resource_name: "postgres",
        track: SETUP_DEFAULT_POSTGRES_TRACK,
        artifact_version: SETUP_DEFAULT_POSTGRES_ARTIFACT_VERSION,
        archive_file_name: "postgres-18.0-pv1-any.tar.gz",
        executable_relative_path: "bin/postgres",
        support_files: SETUP_DEFAULT_POSTGRES_SUPPORT_FILES,
    },
    SetupDefaultFixture {
        resource_name: "redis",
        track: SETUP_DEFAULT_REDIS_TRACK,
        artifact_version: SETUP_DEFAULT_REDIS_ARTIFACT_VERSION,
        archive_file_name: "redis-8.8.0-pv1-any.tar.gz",
        executable_relative_path: "bin/redis-server",
        support_files: &[],
    },
    SetupDefaultFixture {
        resource_name: "rustfs",
        track: SETUP_DEFAULT_RUSTFS_TRACK,
        artifact_version: SETUP_DEFAULT_RUSTFS_ARTIFACT_VERSION,
        archive_file_name: "rustfs-1.0.0-pv1-any.tar.gz",
        executable_relative_path: "bin/rustfs",
        support_files: &[],
    },
];
#[derive(Clone, Copy, Debug)]
struct SetupDefaultFixture {
    resource_name: &'static str,
    track: &'static str,
    artifact_version: &'static str,
    archive_file_name: &'static str,
    executable_relative_path: &'static str,
    support_files: &'static [(&'static str, &'static str)],
}

#[test]
fn caddy_updates_after_other_managed_resources() -> Result<()> {
    let catalog = super::fake_runtime_catalog(OFFLINE_TEST_MANIFEST_URL)?;
    let resource_names = super::update_artifact_adapters(&catalog)?
        .into_iter()
        .map(|adapter| adapter.resource_name().as_str().to_owned())
        .collect::<Vec<_>>();

    assert_eq!(resource_names, ["mailpit", "caddy"]);

    Ok(())
}

#[test]
fn update_check_refreshes_manifest_when_no_resources_are_installed() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let manifest_requests = Arc::new(Mutex::new(Vec::new()));
    let catalog = super::ManagedResourceRuntimeCatalog {
        adapters: BTreeMap::new(),
        install_options: super::ManagedResourceInstallOptions {
            manifest_url: TEST_ARTIFACT_MANIFEST_URL.to_string(),
            target_platform: resources::TargetPlatform::current()?,
        },
        http_client: Some(Arc::new(RecordingManifestClient {
            body: EMPTY_ARTIFACT_MANIFEST,
            requests: Arc::clone(&manifest_requests),
        })),
    };

    let update_check = super::update_check(paths, Some(&catalog))?;
    let manifest_requests = manifest_requests
        .lock()
        .map_err(|_poison| anyhow::anyhow!("manifest request log lock poisoned"))?;

    assert!(update_check.managed_resources.is_empty());
    assert_eq!(manifest_requests.len(), 1);
    assert_eq!(manifest_requests[0], TEST_ARTIFACT_MANIFEST_URL);

    Ok(())
}

#[derive(Debug)]
struct RecordingManifestClient {
    body: &'static str,
    requests: Arc<Mutex<Vec<String>>>,
}

impl resources::ResourceHttpClient for RecordingManifestClient {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        let mut requests = self.requests.lock().map_err(|_poison| {
            resources::ResourcesError::HttpRequestFailed {
                url: url.to_string(),
                reason: "manifest request log lock poisoned".to_string(),
            }
        })?;
        requests.push(url.to_string());

        Ok(self.body.to_string())
    }

    fn download(&self, url: &str, _writer: &mut dyn std::io::Write) -> resources::Result<()> {
        Err(resources::ResourcesError::HttpRequestFailed {
            url: url.to_string(),
            reason: "downloads are not used by update checks".to_string(),
        })
    }
}

#[derive(Debug)]
struct GatedArtifactClient {
    manifest: String,
    archives: BTreeMap<String, Vec<u8>>,
    manifest_requests: Arc<AtomicUsize>,
    active_downloads: Arc<AtomicUsize>,
    maximum_active_downloads: Arc<AtomicUsize>,
    download_started_sender: mpsc::Sender<()>,
    release_downloads: Arc<(Mutex<bool>, Condvar)>,
    download_failure: Option<String>,
}

impl resources::ResourceHttpClient for GatedArtifactClient {
    fn get_text(&self, _url: &str) -> resources::Result<String> {
        self.manifest_requests.fetch_add(1, Ordering::SeqCst);

        Ok(self.manifest.clone())
    }

    fn download(&self, url: &str, writer: &mut dyn std::io::Write) -> resources::Result<()> {
        let archive =
            self.archives
                .get(url)
                .ok_or_else(|| resources::ResourcesError::HttpRequestFailed {
                    url: url.to_owned(),
                    reason: "missing scripted archive".to_owned(),
                })?;
        let active_downloads = self.active_downloads.fetch_add(1, Ordering::SeqCst) + 1;
        self.maximum_active_downloads
            .fetch_max(active_downloads, Ordering::SeqCst);
        if self.download_started_sender.send(()).is_err() {
            self.active_downloads.fetch_sub(1, Ordering::SeqCst);

            return Err(resources::ResourcesError::HttpRequestFailed {
                url: url.to_owned(),
                reason: "download gate receiver closed".to_owned(),
            });
        }
        let released = self.release_downloads.0.lock().map_err(|_poison| {
            resources::ResourcesError::HttpRequestFailed {
                url: url.to_owned(),
                reason: "download release gate lock poisoned".to_owned(),
            }
        });
        let released = released.and_then(|released| {
            self.release_downloads
                .1
                .wait_while(released, |released| !*released)
                .map_err(|_poison| resources::ResourcesError::HttpRequestFailed {
                    url: url.to_owned(),
                    reason: "download release gate lock poisoned".to_owned(),
                })
        });
        let result = released.and_then(|_released| {
            if let Some(reason) = &self.download_failure {
                return Err(resources::ResourcesError::HttpRequestFailed {
                    url: url.to_owned(),
                    reason: reason.clone(),
                });
            }
            std::io::Write::write_all(writer, archive).map_err(|error| {
                resources::ResourcesError::DownloadWriteFailed {
                    url: url.to_owned(),
                    reason: error.to_string(),
                }
            })
        });
        self.active_downloads.fetch_sub(1, Ordering::SeqCst);

        result
    }
}

#[derive(Debug)]
struct SequencedManifestArtifactClient {
    manifests: Mutex<VecDeque<String>>,
    archives: BTreeMap<String, Vec<u8>>,
    manifest_requests: Arc<AtomicUsize>,
}

impl resources::ResourceHttpClient for SequencedManifestArtifactClient {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        self.manifest_requests.fetch_add(1, Ordering::SeqCst);
        self.manifests
            .lock()
            .map_err(|_poison| resources::ResourcesError::HttpRequestFailed {
                url: url.to_owned(),
                reason: "manifest response lock poisoned".to_owned(),
            })?
            .pop_front()
            .ok_or_else(|| resources::ResourcesError::HttpRequestFailed {
                url: url.to_owned(),
                reason: "no scripted manifest response".to_owned(),
            })
    }

    fn download(&self, url: &str, writer: &mut dyn std::io::Write) -> resources::Result<()> {
        let archive =
            self.archives
                .get(url)
                .ok_or_else(|| resources::ResourcesError::HttpStatusFailed {
                    url: url.to_owned(),
                    status_code: 404,
                })?;
        std::io::Write::write_all(writer, archive).map_err(|error| {
            resources::ResourcesError::DownloadWriteFailed {
                url: url.to_owned(),
                reason: error.to_string(),
            }
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RuntimeFilePresence {
    metadata: bool,
    config: bool,
}

#[derive(Debug, PartialEq)]
struct RustfsRuntimeCredentialSnapshot {
    recorded_access_key: String,
    recorded_secret_key: String,
    runtime_metadata: RustfsRuntimeMetadataSnapshot,
}

#[derive(Debug, Deserialize, PartialEq)]
struct RustfsRuntimeMetadataSnapshot {
    name: String,
    command: String,
    arguments: Vec<String>,
    config_path: String,
    resource_name: String,
    track: String,
    log_path: String,
}

#[derive(Debug, PartialEq)]
struct PostgresPreloadReconciliationSnapshot {
    track: String,
    default_config: String,
    default_arguments: Vec<String>,
    default_data_config_matches_runtime_config: bool,
    configured_libraries: Vec<PostgresPreloadLibrary>,
    enabled_config: String,
    enabled_arguments: Vec<String>,
    restarted_after_change: bool,
    stable_after_reconciliation: bool,
    enabled_data_config_matches_runtime_config: bool,
    cleared_config: String,
    restarted_after_clear: bool,
    stable_after_clear_reconciliation: bool,
    cleared_data_config_matches_runtime_config: bool,
}

#[tokio::test]
async fn postgres_reconciliation_creates_database_allocation_and_renders_env() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    reserve_postgres_port(&paths)?;

    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let snapshot = {
        let database = Database::open(&paths)?;

        (
            read_dotenv(&project)?,
            database.managed_resource_track("postgres", POSTGRES_TRACK)?,
            database.assigned_ports()?,
            database.resource_allocations(&project.id, "postgres")?,
            database.runtime_observed_states()?,
        )
    };

    assert_with_normalized_postgres_runtime(
        tempdir.path(),
        "postgres_reconciliation_creates_database_allocation_and_renders_env",
        snapshot,
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn cleanup_starts_a_stopped_track_to_drop_listed_databases_then_stops_it() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    reserve_postgres_port(&paths)?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    // The fake keeps one file per database, so it survives the stop below as a real one would.
    let database_file = paths
        .resource_data_dir("postgres", POSTGRES_TRACK)
        .join("databases/project_app_db");
    let created = state::fs::path_entry_exists(&database_file)?;

    // Git dropped the worktree, and the run stopped the Postgres no Project uses anymore.
    Database::open(&paths)?.remove_discovered_project(&project.id)?;
    super::stop_undemanded_system_resource_runtimes(&paths, None).await?;
    super::clean_up_removed_allocations(&paths, None).await?;
    let database = Database::open(&paths)?;
    let postgres_status = database
        .runtime_observed_states()?
        .into_iter()
        .find(|state| {
            state.subject
                == RuntimeSubject::Resource {
                    name: "postgres".to_owned(),
                    track: POSTGRES_TRACK.to_owned(),
                }
        })
        .map(|state| state.status);

    assert!(created);
    assert!(!state::fs::path_entry_exists(&database_file)?);
    assert_eq!(database.pending_cleanups()?, []);
    assert_eq!(postgres_status, Some(RuntimeObservedStatus::Stopped));
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn cleanup_waits_for_an_uninstalled_track_unless_its_data_is_gone() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    // Postgres 17 was never installed here, as after `pv postgres:uninstall`.
    let project = link_project_with_postgres_track(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "17",
    )?;
    let mut database = Database::open(&paths)?;
    database.replace_project_resource_allocations(
        &project.id,
        "postgres",
        "17",
        &[ResourceAllocationInput {
            allocation_name: "app-db".to_owned(),
            generated_name: "project_app_db".to_owned(),
        }],
    )?;
    database.remove_discovered_project(&project.id)?;
    let data_dir = paths.resource_data_dir("postgres", "17");
    state::fs::ensure_user_dir(&data_dir)?;

    super::clean_up_removed_allocations(&paths, None).await?;
    let waiting = Database::open(&paths)?.pending_cleanups()?;
    // `--prune` deletes the data directory, and the database with it.
    state::fs::delete_dir_all(&data_dir)?;
    super::clean_up_removed_allocations(&paths, None).await?;

    assert_debug_snapshot!(waiting);
    assert_eq!(Database::open(&paths)?.pending_cleanups()?, []);

    Ok(())
}

#[tokio::test]
async fn postgres_reconciliation_writes_tcp_only_runtime_config() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    reserve_postgres_port(&paths)?;

    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let data_config = state::fs::read_to_string(
        &paths
            .resource_data_dir("postgres", POSTGRES_TRACK)
            .join("postgresql.conf"),
    )?;
    let runtime_config =
        state::fs::read_to_string(&paths.resource_runtime_config("postgres", POSTGRES_TRACK))?;
    let arguments = postgres_runtime_arguments(&paths, POSTGRES_TRACK)?;

    runtimes.cleanup().await?;

    assert_eq!(data_config, runtime_config);
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["-c", "unix_socket_directories="])
    );

    Ok(())
}

#[tokio::test]
async fn postgres_restart_checks_edits_and_replaces_only_the_running_track() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    seed_postgres_preload_modules(
        &paths,
        POSTGRES_TRACK,
        &[PostgresPreloadLibrary::PgStatStatements],
    )?;
    let mut database = Database::open(&paths)?;
    database.replace_postgres_track_preload_libraries(
        POSTGRES_TRACK,
        &["pg_stat_statements".to_owned()],
    )?;
    seed_postgres_fixture_artifact(&paths, "17")?;
    let port = reserve_postgres_port(&paths)?;
    let config = resources::postgres_user_config(&paths, POSTGRES_TRACK);
    let auto_config = paths
        .resource_data_dir("postgres", POSTGRES_TRACK)
        .join("postgresql.auto.conf");
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let original_pid = resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?;
    let seeded = state::fs::read_to_string(&config)?;
    database.record_managed_resource_track_desired(
        "postgres",
        "18",
        ManagedResourceDesiredState::Installed,
    )?;
    let queue = ReconciliationQueue::new();
    let not_running = postgres_job_events(&paths, &queue, "restart", "17").await?;
    let not_installed = postgres_job_events(&paths, &queue, "restart", "18").await?;
    let unknown = postgres_job_events(&paths, &queue, "restart", "19").await?;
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
    );
    state::fs::write_sensitive_file(&config, edits)?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    assert_eq!(state::fs::read_to_string(&config)?, edits);
    assert_eq!(
        resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?,
        original_pid
    );
    state::fs::write_sensitive_file(&auto_config, "max_locks_per_transaction = '9000'\n")?;
    let interrupted =
        database.start_job("restart", &format!("resource:postgres:{POSTGRES_TRACK}"))?;
    database.fail_running_jobs("daemon was interrupted before job completed")?;
    let unresolved = database.unresolved_job_failures()?;
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].job.id, interrupted.id);

    let completed = postgres_job_events(&paths, &queue, "restart", POSTGRES_TRACK).await?;
    assert!(database.unresolved_job_failures()?.is_empty());
    let replacement_pid = resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?;
    assert_ne!(original_pid, replacement_pid);
    connect_postgres_admin(&paths, port).await?.close().await;
    assert_eq!(state::fs::read_to_string(&config)?, edits);

    state::fs::write_sensitive_file(&auto_config, "")?;
    let invalid_config = "max_locks_per_transaction = 3\n";
    state::fs::write_sensitive_file(&config, invalid_config)?;
    let failed = postgres_job_events(&paths, &queue, "restart", POSTGRES_TRACK).await?;
    assert_eq!(database.unresolved_job_failures()?.len(), 1);
    let reconciled = postgres_job_events(&paths, &queue, "reconcile", POSTGRES_TRACK).await?;
    assert_eq!(
        reconciled.last().and_then(|event| event["type"].as_str()),
        Some("job_completed"),
        "{reconciled:?}",
    );
    assert!(database.unresolved_job_failures()?.is_empty());
    assert_eq!(state::fs::read_to_string(&config)?, invalid_config);
    assert_eq!(
        resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?,
        replacement_pid
    );
    connect_postgres_admin(&paths, port).await?.close().await;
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
    assert_with_normalized_postgres_runtime(
        tempdir.path(),
        "postgres_restart_checks_edits_and_replaces_only_the_running_track",
        (
            seeded,
            succeeded[0].summary.as_deref(),
            completed,
            failed,
            not_running,
            not_installed,
            unknown,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn postgres_restart_skips_a_track_stopped_while_queued() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    reserve_postgres_port(&paths)?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;

    let queue = ReconciliationQueue::new();
    let EnqueueResult::Queued(blocker) =
        enqueue_reconciliation_job(&paths, &queue, ReconciliationScope::System)?
    else {
        bail!("system reconciliation did not take the first queue slot");
    };
    let blocker = blocker.wait_for_turn().await;
    let mut database = Database::open(&paths)?;
    let (events, ()) = tokio::try_join!(
        postgres_job_events(&paths, &queue, "restart", POSTGRES_TRACK),
        async {
            real::timeout(Duration::from_secs(5), async {
                while !database
                    .recent_jobs()?
                    .iter()
                    .any(|job| job.kind == "restart")
                {
                    clock::poll(Duration::from_millis(10)).await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            database.unlink_project(&project.id)?;
            super::stop_undemanded_system_resource_runtimes(&paths, None).await?;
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
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    let database = Database::open(&paths)?;
    let artifact = database
        .managed_resource_track("postgres", POSTGRES_TRACK)?
        .current_artifact_path
        .context("missing PostgreSQL fixture artifact")?;
    let fake = pv_fake::install_with_settings(
        &artifact.join("bin/postgres"),
        Persona::Postgres,
        FakeSettings {
            postgres_reject_file_settings_lookup: true,
            postgres_ignore_sigint: true,
            ..FakeSettings::default()
        },
    )?;
    let monitor_clock = paths.home().join("pv-monitor-clock");
    state::fs::ensure_user_dir(&monitor_clock)?;
    let port = reserve_postgres_port(&paths)?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let original_pid = resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?;
    let queue = ReconciliationQueue::new();

    let (completed, duplicate) = tokio::join!(
        postgres_job_events(&paths, &queue, "restart", POSTGRES_TRACK),
        async {
            let duplicate = real::timeout(Duration::from_secs(5), async {
                while !fake.events()?.iter().any(|event| {
                    matches!(&event.kind, EventKind::Signal { signal } if signal == "SIGINT")
                }) {
                    clock::poll(Duration::from_millis(10)).await;
                }
                postgres_job_events(&paths, &queue, "restart", POSTGRES_TRACK).await
            })
            .await;
            state::fs::write_sensitive_file(&monitor_clock.join("stop-grace"), "")?;
            duplicate?
        },
    );
    let (completed, duplicate) = (completed?, duplicate?);
    assert_ne!(
        resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?,
        original_pid
    );
    connect_postgres_admin(&paths, port).await?.close().await;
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
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    let port = reserve_postgres_port(&paths)?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let original_pid = resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?;
    // Reading a named pipe nobody writes to never finishes.
    let config = resources::postgres_user_config(&paths, POSTGRES_TRACK);
    state::fs::delete_file(&config)?;
    run_fixture_command("/usr/bin/mkfifo", &[config.as_str()])?;
    let clock = clock::install_fake_for_test();
    let queue = ReconciliationQueue::new();

    let (failed, advanced) = tokio::join!(
        postgres_job_events(&paths, &queue, "restart", POSTGRES_TRACK),
        clock.advance_when_waiting(&RESOURCE_READINESS_TIMEOUT),
    );
    let (failed, ()) = (failed?, advanced?);
    assert_eq!(
        resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?,
        original_pid
    );
    connect_postgres_admin(&paths, port).await?.close().await;
    runtimes.cleanup().await?;

    assert_with_normalized_postgres_runtime(
        tempdir.path(),
        "postgres_restart_refuses_a_config_check_that_does_not_finish",
        failed,
    )?;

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
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
        let catalog = if name == "mysql" {
            mysql_runtime_catalog_with_recording_admin(
                OFFLINE_TEST_MANIFEST_URL,
                RecordingMysqlAdmin::default(),
            )?
        } else {
            ManagedResourceRuntimeCatalog::production()?
        };
        let scope = format!("resource:{name}:{track}");
        let queue = ReconciliationQueue::new();
        let mut database = Database::open(&paths)?;
        let uninstalled = job_events(&paths, &queue, "restart", &scope, Some(&catalog)).await?;

        let release = paths
            .resources()
            .join(name)
            .join(track)
            .join("releases/1.0.0-pv1");
        let gate = tempdir.path().join("start");
        state::fs::write_sensitive_file(&gate, "")?;
        let fake = pv_fake::install_with_settings(
            &release.join(executable),
            persona,
            FakeSettings {
                start_pause: Some(Pause {
                    until: gate.clone(),
                }),
                ..FakeSettings::default()
            },
        )?;
        database.record_managed_resource_track_installed(name, track, "1.0.0-pv1", &release)?;
        let stopped = job_events(&paths, &queue, "restart", &scope, Some(&catalog)).await?;
        assert!(database.recent_jobs()?.is_empty());

        let project = link_project(&paths, &tempdir.path().join("project"), "acme.test", "")?;
        for port_spec in catalog
            .adapter(name)
            .context("missing fixture adapter")?
            .port_specs()
        {
            let port = pv_fake::port()?;
            database.assign_port(
                PortRequest::resource_port(name, track, port_spec.name, port, port, port),
                |candidate| candidate == port,
            )?;
        }
        let (_, failures) = reconcile_persisted_resource_track_for_projects_with_progress(
            &paths,
            name,
            track,
            Some(&catalog),
            &[project],
            DaemonDownloadProgress::disabled(),
        )
        .await?;
        assert!(failures.is_empty());
        let original_pid = resource_runtime_metadata_pid(&paths, name, track)?;
        let held_events = fake
            .events()?
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Held { .. }))
            .count();
        state::fs::remove_file(&gate)?;

        let (completed, duplicate) = tokio::join!(
            job_events(&paths, &queue, "restart", &scope, Some(&catalog)),
            async {
                let duplicate = real::timeout(Duration::from_secs(10), async {
                    while fake
                        .events()?
                        .iter()
                        .filter(|event| matches!(event.kind, EventKind::Held { .. }))
                        .count()
                        == held_events
                    {
                        clock::poll(Duration::from_millis(10)).await;
                    }
                    job_events(&paths, &queue, "restart", &scope, Some(&catalog)).await
                })
                .await;
                state::fs::write_sensitive_file(&gate, "")?;
                duplicate?
            },
        );
        let replacement_pid = resource_runtime_metadata_pid(&paths, name, track)?;
        assert_ne!(replacement_pid, original_pid, "{name}");
        let jobs = database.recent_jobs()?;
        assert_eq!(jobs.len(), 1, "{name}");
        assert_eq!(jobs[0].status, JobStatus::Succeeded, "{name}");
        assert!(database.unresolved_job_failures()?.is_empty());
        runtimes.cleanup().await?;

        outputs.push((name, uninstalled, stopped, completed?, duplicate?));
    }
    assert_debug_snapshot!(outputs);
    Ok(())
}

#[tokio::test]
async fn restart_rejects_unsupported_scopes_without_recording_jobs() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let queue = ReconciliationQueue::new();
    let mut responses = Vec::new();
    for scope in [
        "system",
        "project:acme",
        "resource:unknown:1",
        "resource:caddy:2",
        "resource:frankenphp:8.4",
    ] {
        responses.push(job_events(&paths, &queue, "restart", scope, None).await?);
    }
    assert!(Database::open(&paths)?.recent_jobs()?.is_empty());
    assert_debug_snapshot!(responses);
    Ok(())
}

async fn postgres_job_events(
    paths: &PvPaths,
    queue: &ReconciliationQueue,
    kind: &str,
    track: &str,
) -> Result<Vec<serde_json::Value>> {
    job_events(
        paths,
        queue,
        kind,
        &format!("resource:postgres:{track}"),
        None,
    )
    .await
}

async fn job_events(
    paths: &PvPaths,
    queue: &ReconciliationQueue,
    kind: &str,
    scope: &str,
    catalog: Option<&ManagedResourceRuntimeCatalog>,
) -> Result<Vec<serde_json::Value>> {
    let (client, server) = UnixStream::pair()?;
    let gateway_listeners = test_gateway_listeners()?;
    let mut transport = protocol::transport(client);
    let request = crate::jobs::run_job(
        paths.clone(),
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
        if response.status() == ResponseStatus::Error {
            assert_eq!(response.job_id(), None);
            return Ok(vec![serde_json::to_value(response)?]);
        }
        assert_eq!(response.status(), ResponseStatus::Accepted);
        let mut events = Vec::new();
        while let Some(line) = transport.next().await {
            let mut event: serde_json::Value = serde_json::from_str(&line?)?;
            assert_eq!(event["job_id"].as_str(), response.job_id());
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

#[tokio::test]
async fn postgres_track_removal_preserves_user_config_except_when_pruning() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    let config = resources::postgres_user_config(&paths, POSTGRES_TRACK);
    let mut database = Database::open(&paths)?;
    let catalog = super::postgres_runtime_catalog(OFFLINE_TEST_MANIFEST_URL)?;
    super::stop_undemanded_system_resource_runtimes(&paths, Some(&catalog)).await?;
    assert!(state::fs::path_is_file(&config)?);

    for prune in [false, true] {
        database.record_managed_resource_track_removal_intent(
            "postgres",
            POSTGRES_TRACK,
            prune,
            true,
        )?;
        super::stop_undemanded_system_resource_runtimes(&paths, Some(&catalog)).await?;
        assert_eq!(state::fs::path_is_file(&config)?, !prune);
    }
    Ok(())
}

/// PostgreSQL's SIGTERM is its smart shutdown, which waits until every client disconnects, so PV
/// stops it with SIGINT. Replacing it after a config change and stopping it once no Project needs
/// it both finish without waiting out the grace period for an open client (#391).
#[tokio::test]
async fn postgres_replacement_and_stop_do_not_wait_for_an_open_client() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    seed_postgres_preload_modules(
        &paths,
        POSTGRES_TRACK,
        &[PostgresPreloadLibrary::PgStatStatements],
    )?;
    let postgres_port = reserve_postgres_port(&paths)?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let original_pid = resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?;

    let first_client = connect_postgres_admin(&paths, postgres_port).await?;
    Database::open(&paths)?.replace_postgres_track_preload_libraries(
        POSTGRES_TRACK,
        &["pg_stat_statements".to_owned()],
    )?;
    let replacement_started = real::now();
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let replaced_within = real::elapsed(replacement_started);
    let replacement_pid = resource_runtime_metadata_pid(&paths, "postgres", POSTGRES_TRACK)?;

    let second_client = connect_postgres_admin(&paths, postgres_port).await?;
    Database::open(&paths)?.replace_project_managed_resources(&project.id, &[])?;
    let stop_started = real::now();
    super::reconcile_persisted_resource_track_with_progress(
        &paths,
        "postgres",
        POSTGRES_TRACK,
        Some(&super::postgres_runtime_catalog(OFFLINE_TEST_MANIFEST_URL)?),
        DaemonDownloadProgress::disabled(),
    )
    .await?;
    let stopped_within = real::elapsed(stop_started);
    drop((first_client, second_client));
    let runtime_files = runtime_files_exist_for_resource(&paths, "postgres", POSTGRES_TRACK)?;
    runtimes.cleanup().await?;

    assert_ne!(
        replacement_pid, original_pid,
        "expected the config change to replace Postgres"
    );
    assert!(
        replaced_within < super::RESOURCE_STOP_GRACE_PERIOD,
        "replacing Postgres waited {replaced_within:?} for an open client"
    );
    assert_eq!(
        runtime_files,
        RuntimeFilePresence {
            metadata: false,
            config: false,
        },
        "expected the final stop to remove the Postgres runtime records"
    );
    assert!(
        stopped_within < super::RESOURCE_STOP_GRACE_PERIOD,
        "stopping Postgres waited {stopped_within:?} for an open client"
    );

    Ok(())
}

#[tokio::test]
async fn postgres_preload_configuration_reconciles_tracks_17_and_18() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    let mut snapshots = Vec::new();
    let mut runtime_pids = Vec::new();

    let [track_17_port, track_18_port] = pv_fake::ports()?;
    for (track, port, requested) in [
        (
            "17",
            track_17_port,
            vec!["timescaledb", "pg_cron", "pg_stat_statements", "pg_cron"],
        ),
        (
            "18",
            track_18_port,
            vec!["pg_duckdb", "pg_stat_statements", "pg_duckdb"],
        ),
    ] {
        let primary_hostname = format!("postgres-{track}.test");
        let project = link_project_with_postgres_track(
            &paths,
            &tempdir.path().join(format!("project-{track}")),
            &primary_hostname,
            track,
        )?;
        seed_postgres_fixture_artifact_for_track(&paths, track)?;
        seed_postgres_preload_modules(
            &paths,
            track,
            &[
                PostgresPreloadLibrary::PgStatStatements,
                PostgresPreloadLibrary::PgCron,
                PostgresPreloadLibrary::TimescaleDb,
                PostgresPreloadLibrary::PgDuckDb,
            ],
        )?;
        reserve_postgres_track_port(&paths, track, port)?;

        let data_config_path = paths
            .resource_data_dir("postgres", track)
            .join("postgresql.conf");
        crate::project_env::reconcile_project_env(&paths, &project.id).await?;
        let default_config = postgres_runtime_config(&paths, track)?;
        let default_arguments = postgres_runtime_arguments(&paths, track)?;
        let default_data_config = state::fs::read_to_string(&data_config_path)?;
        let default_pid = resource_runtime_metadata_pid(&paths, "postgres", track)?;
        let requested = requested
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let configured_libraries = {
            let mut database = Database::open(&paths)?;
            database.replace_postgres_track_preload_libraries(track, &requested)?
        };

        crate::project_env::reconcile_project_env(&paths, &project.id).await?;
        let enabled_config = postgres_runtime_config(&paths, track)?;
        let enabled_arguments = postgres_runtime_arguments(&paths, track)?;
        let enabled_data_config = state::fs::read_to_string(&data_config_path)?;
        let enabled_pid = resource_runtime_metadata_pid(&paths, "postgres", track)?;
        let reversed = requested.into_iter().rev().collect::<Vec<_>>();
        {
            let mut database = Database::open(&paths)?;
            database.replace_postgres_track_preload_libraries(track, &reversed)?;
        }
        crate::project_env::reconcile_project_env(&paths, &project.id).await?;
        let reconciled_config = postgres_runtime_config(&paths, track)?;
        let reconciled_pid = resource_runtime_metadata_pid(&paths, "postgres", track)?;
        {
            let mut database = Database::open(&paths)?;
            database.replace_postgres_track_preload_libraries(track, &[])?;
        }
        crate::project_env::reconcile_project_env(&paths, &project.id).await?;
        let cleared_config = postgres_runtime_config(&paths, track)?;
        let cleared_pid = resource_runtime_metadata_pid(&paths, "postgres", track)?;
        let cleared_arguments = postgres_runtime_arguments(&paths, track)?;
        for arguments in [&default_arguments, &enabled_arguments, &cleared_arguments] {
            assert!(arguments.contains(&format!("port={port}")));
        }
        assert_eq!(cleared_arguments, default_arguments);
        crate::project_env::reconcile_project_env(&paths, &project.id).await?;
        let stable_cleared_config = postgres_runtime_config(&paths, track)?;
        let stable_cleared_pid = resource_runtime_metadata_pid(&paths, "postgres", track)?;
        let data_config = state::fs::read_to_string(&data_config_path)?;

        snapshots.push(PostgresPreloadReconciliationSnapshot {
            track: track.to_string(),
            default_data_config_matches_runtime_config: default_data_config == default_config,
            default_config,
            default_arguments,
            configured_libraries,
            enabled_config: enabled_config.clone(),
            enabled_arguments,
            restarted_after_change: default_pid != enabled_pid,
            stable_after_reconciliation: enabled_pid == reconciled_pid
                && enabled_config == reconciled_config,
            enabled_data_config_matches_runtime_config: enabled_data_config == enabled_config,
            cleared_config: cleared_config.clone(),
            restarted_after_clear: reconciled_pid != cleared_pid,
            stable_after_clear_reconciliation: cleared_pid == stable_cleared_pid
                && cleared_config == stable_cleared_config,
            cleared_data_config_matches_runtime_config: data_config == stable_cleared_config,
        });
        runtime_pids.push((track, port, stable_cleared_pid));
    }

    for (track, port, pid) in &runtime_pids {
        assert!(
            !fixture_identity_is_absent(*pid)?,
            "expected PostgreSQL {track} process group to remain live before shared cleanup"
        );
        assert!(
            TcpListener::bind(("127.0.0.1", *port)).is_err(),
            "expected PostgreSQL {track} listener to remain live before shared cleanup"
        );
    }

    runtimes.cleanup().await?;

    for (track, port, _pid) in runtime_pids {
        // The cleanup stops runtimes as `pv daemon:disable` does, which keeps their configs.
        assert_eq!(
            runtime_files_exist_for_resource(&paths, "postgres", track)?,
            RuntimeFilePresence {
                metadata: false,
                config: true,
            },
            "expected PostgreSQL {track} runtime records to be removed",
        );
        let _listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| {
            format!("expected PostgreSQL {track} listener port {port} to be released")
        })?;
    }

    assert_with_normalized_postgres_runtime(
        tempdir.path(),
        "postgres_preload_configuration_reconciles_tracks_17_and_18",
        snapshots,
    )?;

    Ok(())
}

#[tokio::test]
async fn postgres_preload_configuration_rejects_missing_library() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    let project = link_project_with_postgres_track(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "17",
    )?;
    seed_postgres_fixture_artifact_for_track(&paths, "17")?;
    reserve_postgres_track_port(&paths, "17", pv_fake::port()?)?;
    {
        let mut database = Database::open(&paths)?;
        database.replace_postgres_track_preload_libraries("17", &["pg_cron".to_string()])?;
    }

    let result = crate::project_env::reconcile_project_env(&paths, &project.id).await;
    let diagnostic = match &result {
        Ok(_summary) => bail!("expected missing PostgreSQL preload library diagnostic"),
        Err(error) => error.to_string(),
    };
    let Err(DaemonError::PostgresPreloadLibraryMissing {
        track,
        library,
        path,
    }) = result
    else {
        bail!("expected missing PostgreSQL preload library diagnostic");
    };

    assert_eq!(track, "17");
    assert_eq!(library, "pg_cron");
    assert_with_normalized_postgres_runtime(
        tempdir.path(),
        if cfg!(target_os = "linux") {
            "postgres_preload_configuration_rejects_missing_library_linux"
        } else {
            "postgres_preload_configuration_rejects_missing_library"
        },
        (
            track,
            library,
            path,
            diagnostic,
            runtime_files_exist_for_resource(&paths, "postgres", "17")?,
            state::fs::path_exists(
                &paths
                    .resource_data_dir("postgres", "17")
                    .join("postgresql.conf"),
            ),
        ),
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn postgres_preload_configuration_rejects_unsafe_combination() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    let project = link_project_with_postgres_track(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "18",
    )?;
    seed_postgres_fixture_artifact_for_track(&paths, "18")?;
    seed_postgres_preload_modules(
        &paths,
        "18",
        &[
            PostgresPreloadLibrary::TimescaleDb,
            PostgresPreloadLibrary::PgDuckDb,
        ],
    )?;
    reserve_postgres_track_port(&paths, "18", pv_fake::port()?)?;
    {
        let mut database = Database::open(&paths)?;
        database.replace_postgres_track_preload_libraries(
            "18",
            &["pg_duckdb".to_string(), "timescaledb".to_string()],
        )?;
    }

    let result = crate::project_env::reconcile_project_env(&paths, &project.id).await;
    let diagnostic = match &result {
        Ok(_summary) => bail!("expected unsafe PostgreSQL preload combination diagnostic"),
        Err(error) => error.to_string(),
    };
    let Err(DaemonError::UnsafePostgresPreloadCombination { track }) = result else {
        bail!("expected unsafe PostgreSQL preload combination diagnostic");
    };

    assert_eq!(track, "18");
    assert_with_normalized_postgres_runtime(
        tempdir.path(),
        "postgres_preload_configuration_rejects_unsafe_combination",
        (
            track,
            diagnostic,
            runtime_files_exist_for_resource(&paths, "postgres", "18")?,
            state::fs::path_exists(
                &paths
                    .resource_data_dir("postgres", "18")
                    .join("postgresql.conf"),
            ),
        ),
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn postgres_reconciliation_replaces_stale_admin_username_from_track_env() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    reserve_postgres_port(&paths)?;
    {
        let mut database = Database::open(&paths)?;
        database.record_managed_resource_track_env_context(
            "postgres",
            POSTGRES_TRACK,
            &BTreeMap::from([
                ("host".to_string(), "127.0.0.1".to_string()),
                (
                    "password".to_string(),
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                ),
                ("port".to_string(), "19032".to_string()),
                (
                    "url".to_string(),
                    "postgres://pv_postgres:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa@127.0.0.1:19032"
                        .to_string(),
                ),
                ("username".to_string(), "pv_postgres".to_string()),
            ]),
        )?;
    }

    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let snapshot = {
        let database = Database::open(&paths)?;

        (
            read_dotenv(&project)?,
            database.managed_resource_track("postgres", POSTGRES_TRACK)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.runtime_observed_states()?,
        )
    };
    runtimes.cleanup().await?;

    assert_eq!(
        snapshot.1.env.get("username").map(String::as_str),
        Some("pv_root"),
        "expected reconciliation to replace stale Postgres admin username"
    );
    assert_with_normalized_postgres_runtime(
        tempdir.path(),
        "postgres_reconciliation_replaces_stale_admin_username_from_track_env",
        snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn postgres_reconciliation_retries_with_initialized_password_after_config_write_failure()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    reserve_postgres_port(&paths)?;
    let config_parent_blocker = paths.config().join("resources");
    state::fs::write_sensitive_file(&config_parent_blocker, "not a directory")?;

    let failed_result = crate::project_env::reconcile_project_env(&paths, &project.id).await;
    let initdb_password = state::fs::read_to_string(
        &paths
            .resource_data_dir("postgres", POSTGRES_TRACK)
            .join("initdb.password"),
    )?;
    let failed_track_env = {
        let database = Database::open(&paths)?;
        database
            .managed_resource_track("postgres", POSTGRES_TRACK)?
            .env
    };

    assert!(
        failed_result.is_err(),
        "expected config write failure after initdb, got {failed_result:#?}"
    );
    assert_eq!(
        read_optional_dotenv(&project)?,
        None,
        "expected failed retry setup to leave Project env withheld"
    );
    assert_eq!(
        failed_track_env.get("password").map(String::as_str),
        Some(initdb_password.as_str()),
        "expected initdb password to be persisted before config writes can fail"
    );

    state::fs::delete_file(&config_parent_blocker)?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let recovered_dotenv = read_dotenv(&project)?;
    let (recovered_track, recovered_allocations, runtime_states) = {
        let database = Database::open(&paths)?;
        (
            database.managed_resource_track("postgres", POSTGRES_TRACK)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.runtime_observed_states()?,
        )
    };
    runtimes.cleanup().await?;

    assert!(
        recovered_dotenv.contains(&format!("DB_PASSWORD={initdb_password}\n")),
        "expected retry to render Project env with the password from initialized PGDATA"
    );
    assert_eq!(
        recovered_track.env.get("password").map(String::as_str),
        Some(initdb_password.as_str()),
        "expected retry to reuse the password from initialized PGDATA"
    );
    let recovered_database_password = recovered_allocations
        .iter()
        .find(|allocation| allocation.allocation_name == "app-db")
        .and_then(|allocation| allocation.env.get("password"))
        .map(String::as_str);
    assert_eq!(
        recovered_database_password,
        Some(initdb_password.as_str()),
        "expected retry to render database allocation env with the persisted password"
    );
    assert_runtime_status_for_resource(
        &runtime_states,
        "postgres",
        POSTGRES_TRACK,
        RuntimeObservedStatus::Running,
    );

    Ok(())
}

#[tokio::test]
async fn postgres_reconciliation_records_generated_env_when_readiness_fails_after_initdb()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_postgres_database_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_unready_postgres_fixture_artifact(&paths, POSTGRES_TRACK)?;
    reserve_postgres_port(&paths)?;

    let result =
        reconcile_project_env_with_unready_postgres_runtime_catalog(&paths, &project.id).await;
    let initdb_password = state::fs::read_to_string(
        &paths
            .resource_data_dir("postgres", POSTGRES_TRACK)
            .join("initdb.password"),
    )?;
    let snapshot = {
        let database = Database::open(&paths)?;

        (
            format!("{result:#?}"),
            read_optional_dotenv(&project)?,
            database.managed_resource_track("postgres", POSTGRES_TRACK)?,
            database.runtime_observed_states()?,
            runtime_files_exist_for_resource(&paths, "postgres", POSTGRES_TRACK)?,
        )
    };

    assert!(
        result.is_err(),
        "expected readiness failure, got {result:#?}"
    );
    assert_eq!(
        snapshot.2.env.get("username").map(String::as_str),
        Some("pv_root"),
        "expected readiness failure to preserve generated Postgres admin username"
    );
    assert_eq!(
        snapshot.2.env.get("password").map(String::as_str),
        Some(initdb_password.as_str()),
        "expected readiness failure to persist the initdb password for retry"
    );
    assert_runtime_status_for_resource(
        &snapshot.3,
        "postgres",
        POSTGRES_TRACK,
        RuntimeObservedStatus::Failed,
    );
    assert_eq!(
        snapshot.4,
        RuntimeFilePresence {
            metadata: false,
            config: false,
        },
        "expected readiness failure cleanup to remove runtime files"
    );
    assert_with_normalized_postgres_runtime(
        tempdir.path(),
        "postgres_reconciliation_records_generated_env_when_readiness_fails_after_initdb",
        snapshot,
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn mailpit_reconciliation_records_smtp_and_dashboard_env() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_mailpit_fixture_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    seed_mailpit_runtime_ports(&paths, FAKE_MAILPIT_TRACK)?;

    mailpit_fixture_result(
        &paths,
        crate::project_env::reconcile_project_env(&paths, &project.id).await,
    )?;
    let snapshot = {
        let database = Database::open(&paths)?;
        let runtime_states = database.runtime_observed_states()?;

        assert_runtime_status(
            &runtime_states,
            FAKE_MAILPIT_TRACK,
            RuntimeObservedStatus::Running,
        );

        (
            read_dotenv(&project)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.assigned_ports()?,
            runtime_states,
        )
    };

    assert_with_normalized_runtime(
        tempdir.path(),
        "mailpit_reconciliation_records_smtp_and_dashboard_env",
        snapshot,
    )?;

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    runtimes.cleanup().await?;

    Ok(())
}

#[test]
fn mailpit_process_spec_uses_persistent_database_and_disables_version_check() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let data_dir = paths.resource_data_dir("mailpit", FAKE_MAILPIT_TRACK);
    let database_path = data_dir.join("mailpit.db");
    let context = ManagedResourceRuntimeContext {
        resource_name: "mailpit".to_string(),
        track: FAKE_MAILPIT_TRACK.to_string(),
        artifact_path: paths
            .resources()
            .join("mailpit")
            .join(FAKE_MAILPIT_TRACK)
            .join(format!("releases/{FAKE_MAILPIT_ARTIFACT_VERSION}")),
        data_dir,
        ports: BTreeMap::from([("smtp".to_string(), 1025), ("dashboard".to_string(), 8025)]),
        env: BTreeMap::new(),
        postgres_preload_libraries: Vec::new(),
    };
    let adapter = super::mailpit::MailpitRuntimeAdapter::new();

    let spec = adapter.build_process_spec(&paths, &context)?;

    assert_eq!(
        spec.arguments,
        vec![
            "--smtp".to_string(),
            "127.0.0.1:1025".to_string(),
            "--listen".to_string(),
            "127.0.0.1:8025".to_string(),
            "--database".to_string(),
            database_path.to_string(),
            "--disable-version-check".to_string(),
        ],
    );
    assert!(
        path_exists(&context.data_dir)?,
        "expected Mailpit data directory to be created before process start"
    );

    assert_with_normalized_runtime(
        tempdir.path(),
        "mailpit_process_spec_uses_persistent_database_and_disables_version_check",
        (spec.arguments, path_exists(&context.data_dir)?),
    )?;

    Ok(())
}

#[tokio::test]
async fn demanded_resource_starts_fake_multi_port_runtime_before_env_rendering() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    seed_mailpit_runtime_ports(&paths, FAKE_MAILPIT_TRACK)?;

    reconcile_project_env_with_fake_runtime_catalog(&paths, &project.id).await?;
    let started_snapshot = {
        let database = Database::open(&paths)?;

        (
            read_dotenv(&project)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        )
    };

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    reconcile_project_env_with_fake_runtime_catalog(&paths, &project.id).await?;
    let stopped_snapshot = {
        let database = Database::open(&paths)?;

        (
            read_dotenv(&project)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        )
    };
    runtimes.cleanup().await?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "demanded_resource_starts_fake_multi_port_runtime_before_env_rendering",
        started_snapshot,
    )?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "fake_multi_port_runtime_stops_when_project_demand_is_removed",
        stopped_snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn targeted_resource_reconciliation_preserves_other_tracks_and_stops_final_consumer()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    let first = link_project(
        &paths,
        &tempdir.path().join("first"),
        "first.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
"#,
    )?;
    let second = link_project(
        &paths,
        &tempdir.path().join("second"),
        "second.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
"#,
    )?;
    let other_track = link_project(
        &paths,
        &tempdir.path().join("other-track"),
        "other.test",
        r#"mailpit:
  version: "1.1"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
"#,
    )?;
    seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_NEXT_TRACK)?;
    seed_mailpit_runtime_ports(&paths, FAKE_MAILPIT_TRACK)?;
    seed_mailpit_runtime_ports(&paths, FAKE_MAILPIT_NEXT_TRACK)?;

    reconcile_project_env_with_fake_runtime_catalog(&paths, &first.id).await?;
    reconcile_project_env_with_fake_runtime_catalog(&paths, &second.id).await?;
    reconcile_project_env_with_fake_runtime_catalog(&paths, &other_track.id).await?;
    let original_current_pid =
        resource_runtime_metadata_pid(&paths, "mailpit", FAKE_MAILPIT_TRACK)?;
    let original_other_pid =
        resource_runtime_metadata_pid(&paths, "mailpit", FAKE_MAILPIT_NEXT_TRACK)?;
    let catalog = super::fake_runtime_catalog(OFFLINE_TEST_MANIFEST_URL)?;

    super::reconcile_persisted_resource_track_with_progress(
        &paths,
        "mailpit",
        FAKE_MAILPIT_TRACK,
        Some(&catalog),
        crate::jobs::DaemonDownloadProgress::disabled(),
    )
    .await?;
    assert_eq!(
        resource_runtime_metadata_pid(&paths, "mailpit", FAKE_MAILPIT_TRACK)?,
        original_current_pid
    );
    assert_eq!(
        resource_runtime_metadata_pid(&paths, "mailpit", FAKE_MAILPIT_NEXT_TRACK)?,
        original_other_pid
    );

    {
        let mut database = Database::open(&paths)?;
        database.replace_project_managed_resources(&first.id, &[])?;
    }
    super::reconcile_persisted_resource_track_with_progress(
        &paths,
        "mailpit",
        FAKE_MAILPIT_TRACK,
        Some(&catalog),
        crate::jobs::DaemonDownloadProgress::disabled(),
    )
    .await?;
    assert_eq!(
        resource_runtime_metadata_pid(&paths, "mailpit", FAKE_MAILPIT_TRACK)?,
        original_current_pid
    );

    {
        let mut database = Database::open(&paths)?;
        database.replace_project_managed_resources(&second.id, &[])?;
    }
    super::reconcile_persisted_resource_track_with_progress(
        &paths,
        "mailpit",
        FAKE_MAILPIT_TRACK,
        Some(&catalog),
        crate::jobs::DaemonDownloadProgress::disabled(),
    )
    .await?;
    assert_eq!(
        runtime_files_exist(&paths, FAKE_MAILPIT_TRACK)?,
        RuntimeFilePresence {
            metadata: false,
            config: false,
        }
    );
    assert_eq!(
        resource_runtime_metadata_pid(&paths, "mailpit", FAKE_MAILPIT_NEXT_TRACK)?,
        original_other_pid
    );

    {
        let mut database = Database::open(&paths)?;
        database.replace_project_managed_resources(&other_track.id, &[])?;
    }
    super::reconcile_persisted_resource_track_with_progress(
        &paths,
        "mailpit",
        FAKE_MAILPIT_NEXT_TRACK,
        Some(&catalog),
        crate::jobs::DaemonDownloadProgress::disabled(),
    )
    .await?;

    let database = Database::open(&paths)?;
    assert_runtime_status(
        &database.runtime_observed_states()?,
        FAKE_MAILPIT_TRACK,
        RuntimeObservedStatus::Stopped,
    );
    assert!(database.assigned_ports()?.into_iter().all(|assignment| {
        !matches!(
            assignment.owner,
            PortOwner::Resource { name, track, .. }
                if name == "mailpit" && track == FAKE_MAILPIT_TRACK
        )
    }));
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn targeted_resource_reconciliation_isolates_project_allocation_failures() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    let broken = link_project(
        &paths,
        &tempdir.path().join("broken"),
        "broken.test",
        r#"mysql:
  version: "8.0"
  allocations:
    broken:
      env:
        DATABASE_URL: "${url}"
"#,
    )?;
    let healthy = link_project(
        &paths,
        &tempdir.path().join("healthy"),
        "healthy.test",
        r#"mysql:
  version: "8.0"
  allocations:
    healthy:
      env:
        DATABASE_URL: "${url}"
"#,
    )?;
    state::fs::write_sensitive_file(&broken.path.join(".env"), "EXISTING=broken\n")?;
    state::fs::write_sensitive_file(&healthy.path.join(".env"), "EXISTING=healthy\n")?;
    let desired_resource = ProjectManagedResourceInput {
        resource_name: "mysql".to_owned(),
        track: FAKE_SQL_TRACK.to_owned(),
    };
    let mut database = Database::open(&paths)?;
    for (project, allocation_name) in [(&broken, "broken"), (&healthy, "healthy")] {
        database.replace_project_managed_resources(
            &project.id,
            std::slice::from_ref(&desired_resource),
        )?;
        let generated =
            resources::generated_allocation_name("mysql", &project.slug, allocation_name)?;
        database.replace_project_resource_allocations(
            &project.id,
            "mysql",
            FAKE_SQL_TRACK,
            &[ResourceAllocationInput {
                allocation_name: allocation_name.to_owned(),
                generated_name: generated.generated_name().to_owned(),
            }],
        )?;
    }
    let healthy_name = resources::generated_allocation_name("mysql", &healthy.slug, "healthy")?;
    let removed_name = resources::generated_allocation_name("mysql", &healthy.slug, "broken")?;
    let desired_healthy = ResourceAllocationInput {
        allocation_name: "healthy".to_owned(),
        generated_name: healthy_name.generated_name().to_owned(),
    };
    database.replace_project_resource_allocations(
        &healthy.id,
        "mysql",
        FAKE_SQL_TRACK,
        &[
            ResourceAllocationInput {
                allocation_name: "broken".to_owned(),
                generated_name: removed_name.generated_name().to_owned(),
            },
            desired_healthy.clone(),
        ],
    )?;
    database.replace_project_resource_allocations(
        &healthy.id,
        "mysql",
        FAKE_SQL_TRACK,
        &[desired_healthy],
    )?;
    drop(database);
    seed_fake_sql_artifact(&paths, "mysql", FAKE_SQL_TRACK)?;
    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let catalog = super::ManagedResourceRuntimeCatalog::with_adapter(
        super::ManagedResourceInstallOptions {
            manifest_url: OFFLINE_TEST_MANIFEST_URL.to_owned(),
            target_platform: resources::TargetPlatform::current()?,
        },
        AsyncSqlHookRuntimeAdapter::failing_allocation(Arc::clone(&hook_events), "broken")?,
    );

    let (projects, failures) = super::reconcile_persisted_resource_track_with_progress(
        &paths,
        "mysql",
        FAKE_SQL_TRACK,
        Some(&catalog),
        crate::jobs::DaemonDownloadProgress::disabled(),
    )
    .await?;
    for project in &projects {
        if !failures.contains_key(&project.id) {
            crate::project_env::reconcile_project_env_from_persisted_state(
                &paths,
                &mut Database::open(&paths)?,
                &project.id,
            )?;
        }
    }
    let database = Database::open(&paths)?;
    let broken_allocation = database.resource_allocations(&broken.id, "mysql")?;
    let healthy_allocation = database.resource_allocations(&healthy.id, "mysql")?;
    let [broken_allocation] = broken_allocation.as_slice() else {
        bail!("expected one broken Project allocation, got {broken_allocation:#?}");
    };
    let [removed_allocation, healthy_allocation] = healthy_allocation.as_slice() else {
        bail!(
            "expected removed and active healthy Project allocations, got {healthy_allocation:#?}"
        );
    };
    let broken_env = read_dotenv(&broken)?;
    let healthy_env = read_dotenv(&healthy)?;
    let broken_status = broken_allocation.status;
    let healthy_status = healthy_allocation.status;
    let removed_status = removed_allocation.status;
    drop(database);

    {
        let mut database = Database::open(&paths)?;
        database.replace_project_managed_resources(&broken.id, &[])?;
        database.replace_project_managed_resources(&healthy.id, &[])?;
    }
    super::reconcile_persisted_resource_track_with_progress(
        &paths,
        "mysql",
        FAKE_SQL_TRACK,
        Some(&catalog),
        crate::jobs::DaemonDownloadProgress::disabled(),
    )
    .await?;

    assert_eq!(projects.len(), 2);
    assert_eq!(failures.len(), 1);
    assert!(failures.contains_key(&broken.id));
    assert_eq!(broken_status, ResourceAllocationStatus::Desired);
    assert_eq!(removed_status, ResourceAllocationStatus::Inactive);
    assert_eq!(healthy_status, ResourceAllocationStatus::Ready);
    assert_eq!(broken_env, "EXISTING=broken\n");
    assert!(healthy_env.contains("DATABASE_URL=mysql://"));
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn system_resource_reconciliation_stops_unlinked_project_runtime() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    seed_mailpit_runtime_ports(&paths, FAKE_MAILPIT_TRACK)?;

    reconcile_project_env_with_fake_runtime_catalog(&paths, &project.id).await?;
    let first_project = link_project(
        &paths,
        &tempdir.path().join("first-project"),
        "first.test",
        "serve: false\n",
    )?;
    let demanded_tracks =
        BTreeSet::from([DemandedResourceTrack::new("mailpit", FAKE_MAILPIT_TRACK)]);
    let mut database = Database::open(&paths)?;
    database.replace_project_managed_resources(&project.id, &[])?;
    drop(database);
    let catalog = super::fake_runtime_catalog(OFFLINE_TEST_MANIFEST_URL)?;
    let pid_before_apply =
        state::fs::read_to_string(&paths.resource_runtime_metadata("mailpit", FAKE_MAILPIT_TRACK))?;

    reconcile_project_env_with_runtime_catalog(
        &paths,
        &first_project.id,
        Some(&catalog),
        None,
        &demanded_tracks,
        crate::project_env::ProjectApplyOptions::new(
            crate::project_env::ProjectApplyStage::CompleteStagedApply,
        ),
    )
    .await?;

    assert_eq!(
        state::fs::read_to_string(&paths.resource_runtime_metadata("mailpit", FAKE_MAILPIT_TRACK))?,
        pid_before_apply,
        "applying an earlier Project should preserve a later Project's discovered runtime"
    );
    seed_mailpit_runtime_port(&paths, FAKE_MAILPIT_TRACK, "obsolete")?;
    let caddy_fixture = setup_default_fixture("caddy")?;
    seed_setup_default_cached_fixture(&paths, tempdir.path(), &[caddy_fixture])?;

    let cleanup_snapshot = {
        let mut database = Database::open(&paths)?;
        database.unlink_project(&project.id)?;

        super::reconcile_system_resources_with_catalog_and_progress(
            &paths,
            &mut database,
            &catalog,
            &demanded_tracks,
            DaemonDownloadProgress::disabled(),
        )
        .await?;
        assert_eq!(
            runtime_files_exist(&paths, FAKE_MAILPIT_TRACK)?,
            RuntimeFilePresence {
                metadata: true,
                config: true,
            },
            "discovered demand should preserve the running runtime"
        );

        super::reconcile_system_resources_with_catalog(&paths, &mut database, &catalog).await?;

        (
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
            runtime_files_exist(&paths, FAKE_MAILPIT_TRACK)?,
        )
    };

    assert_runtime_status(
        &cleanup_snapshot.2,
        FAKE_MAILPIT_TRACK,
        RuntimeObservedStatus::Stopped,
    );
    assert_eq!(
        cleanup_snapshot.3,
        RuntimeFilePresence {
            metadata: false,
            config: false,
        },
        "expected system cleanup to remove runtime files"
    );
    assert_with_normalized_runtime(
        tempdir.path(),
        "system_resource_reconciliation_stops_unlinked_project_runtime",
        cleanup_snapshot,
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn system_reconciliation_installs_desired_setup_defaults_without_starting_runtimes()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));

    seed_setup_default_cached_fixture(&paths, tempdir.path(), SETUP_DEFAULT_FIXTURES)?;
    let mut database = Database::open(&paths)?;
    let setup_default_tracks = setup_default_tracks();
    record_desired_setup_tracks(&mut database, &setup_default_tracks)?;
    let mut catalog = super::ManagedResourceRuntimeCatalog::production()?;
    catalog.install_options.manifest_url = OFFLINE_TEST_MANIFEST_URL.to_string();

    super::reconcile_system_resources_with_catalog(&paths, &mut database, &catalog).await?;

    let tracks = database.managed_resource_tracks()?;
    for (resource_name, track) in setup_default_tracks {
        let record = find_managed_resource_track(&tracks, resource_name, track)?;

        assert_eq!(
            record.desired_state,
            state::ManagedResourceDesiredState::Installed
        );
        assert!(
            record.installed_version.is_some(),
            "expected {resource_name} {track} to record an installed artifact version"
        );
        let Some(current_artifact_path) = &record.current_artifact_path else {
            bail!("expected {resource_name} {track} to record a current artifact path");
        };
        assert!(
            path_exists(current_artifact_path)?,
            "expected installed artifact path `{current_artifact_path}` to exist"
        );
    }

    assert!(
        database.assigned_ports()?.is_empty(),
        "setup default installs must not assign runtime ports"
    );
    let runtime_states = database.runtime_observed_states()?;
    for (resource_name, track) in [
        ("mailpit", SETUP_DEFAULT_MAILPIT_TRACK),
        ("mysql", SETUP_DEFAULT_MYSQL_TRACK),
        ("postgres", SETUP_DEFAULT_POSTGRES_TRACK),
        ("redis", SETUP_DEFAULT_REDIS_TRACK),
        ("rustfs", SETUP_DEFAULT_RUSTFS_TRACK),
    ] {
        assert!(
            !runtime_has_status_for_resource(
                &runtime_states,
                resource_name,
                track,
                RuntimeObservedStatus::Running,
            ),
            "setup default install unexpectedly started {resource_name}"
        );
        assert!(
            !runtime_has_status_for_resource(
                &runtime_states,
                resource_name,
                track,
                RuntimeObservedStatus::Failed,
            ),
            "setup default install unexpectedly failed runtime state for {resource_name}"
        );
        assert_eq!(
            runtime_files_exist_for_resource(&paths, resource_name, track)?,
            RuntimeFilePresence {
                metadata: false,
                config: false,
            },
            "setup default install unexpectedly wrote runtime files for {resource_name}"
        );
    }

    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test runs the blocking install plan on a thread so downloads can be gate-controlled"
)]
fn system_setup_default_downloads_are_parallel_and_bounded_at_four() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let (manifest, archives) =
        remote_setup_default_fixtures(tempdir.path(), SETUP_DEFAULT_FIXTURES)?;
    let mut database = Database::open(&paths)?;
    record_desired_setup_tracks(&mut database, &setup_default_tracks())?;
    let catalog = super::ManagedResourceRuntimeCatalog::production()?;
    let installs = super::missing_desired_resource_installs(&database, &catalog)?;
    let install_options = catalog.install_options.clone();
    drop(database);

    let manifest_requests = Arc::new(AtomicUsize::new(0));
    let active_downloads = Arc::new(AtomicUsize::new(0));
    let maximum_active_downloads = Arc::new(AtomicUsize::new(0));
    let release_downloads = Arc::new((Mutex::new(false), Condvar::new()));
    let (download_started_sender, download_started_receiver) = mpsc::channel();
    let client = Arc::new(GatedArtifactClient {
        manifest,
        archives,
        manifest_requests: Arc::clone(&manifest_requests),
        active_downloads: Arc::clone(&active_downloads),
        maximum_active_downloads: Arc::clone(&maximum_active_downloads),
        download_started_sender,
        release_downloads: Arc::clone(&release_downloads),
        download_failure: None,
    });
    let http_client: Arc<dyn resources::ResourceHttpClient + Send + Sync> = client;
    let install_paths = paths.clone();
    let install_thread = std::thread::spawn(move || {
        super::install_missing_desired_resource_tracks_blocking(
            install_paths,
            install_options,
            Some(http_client),
            installs,
            crate::jobs::DaemonDownloadProgress::disabled(),
        )
    });

    for _download in 0..resources::MAX_PARALLEL_ARTIFACT_DOWNLOADS {
        download_started_receiver.recv_timeout(Duration::from_secs(5))?;
    }
    assert_eq!(
        active_downloads.load(Ordering::SeqCst),
        resources::MAX_PARALLEL_ARTIFACT_DOWNLOADS
    );
    assert_eq!(
        download_started_receiver.recv_timeout(Duration::from_millis(250)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "a fifth download started before the first four were released"
    );
    let database = Database::open(&paths)?;
    assert!(
        database
            .managed_resource_tracks()?
            .iter()
            .all(|track| track.installed_version.is_none()),
        "artifact state was committed before all downloads completed"
    );
    drop(database);
    {
        let mut released = release_downloads
            .0
            .lock()
            .map_err(|_poison| anyhow!("download release gate lock poisoned"))?;
        *released = true;
        release_downloads.1.notify_all();
    }
    let install_result = install_thread
        .join()
        .map_err(|_panic| anyhow!("setup default install thread panicked"))?;
    install_result?;

    let maximum_active_downloads = maximum_active_downloads.load(Ordering::SeqCst);
    assert!(maximum_active_downloads > 1);
    assert!(maximum_active_downloads <= resources::MAX_PARALLEL_ARTIFACT_DOWNLOADS);
    assert_eq!(manifest_requests.load(Ordering::SeqCst), 1);

    Ok(())
}

#[test]
fn setup_default_download_failures_follow_original_plan_order() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let fixtures = [
        setup_default_fixture("caddy")?,
        setup_default_fixture("php")?,
        setup_default_fixture("frankenphp")?,
        setup_default_fixture("mysql")?,
        setup_default_fixture("redis")?,
    ];
    let (manifest, _archives) = remote_setup_default_fixtures(tempdir.path(), &fixtures)?;
    let mut database = Database::open(&paths)?;
    record_desired_setup_tracks(
        &mut database,
        &[
            ("caddy", SETUP_DEFAULT_CADDY_TRACK),
            ("php", SETUP_DEFAULT_PHP_TRACK),
            ("frankenphp", SETUP_DEFAULT_PHP_TRACK),
            ("mysql", SETUP_DEFAULT_MYSQL_TRACK),
            ("redis", SETUP_DEFAULT_REDIS_TRACK),
        ],
    )?;
    let mut catalog = super::ManagedResourceRuntimeCatalog::production()?;
    catalog.install_options.manifest_url = TEST_ARTIFACT_MANIFEST_URL.to_owned();
    let installs = super::missing_desired_resource_installs(&database, &catalog)?;
    drop(database);
    let client: Arc<dyn resources::ResourceHttpClient + Send + Sync> =
        Arc::new(SequencedManifestArtifactClient {
            manifests: Mutex::new(VecDeque::from([manifest])),
            archives: BTreeMap::new(),
            manifest_requests: Arc::new(AtomicUsize::new(0)),
        });

    let progress = DaemonDownloadProgress::disabled();
    let result = super::install_missing_desired_resource_tracks_blocking(
        paths.clone(),
        catalog.install_options.clone(),
        Some(client),
        installs,
        progress.clone(),
    );
    let Err(DaemonError::ManagedResourceDefaultInstallFailures { failures }) = result else {
        bail!("expected setup default download failures");
    };

    assert_debug_snapshot!(failures, @r###"
    [
        "caddy 2: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/caddy-2.11.4-pv1-any.tar.gz`",
        "php 8.5: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/php-8.5.0-pv1-any.tar.gz`",
        "frankenphp 8.5: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/frankenphp-8.5.0-pv1-any.tar.gz`",
        "mysql 8.4: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/mysql-8.4.0-pv1-any.tar.gz`",
        "redis 8.8: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/redis-8.8.0-pv1-any.tar.gz`",
    ]
    "###);

    let verification = super::verify_system_resource_installations(
        &paths,
        Some(&catalog),
        BTreeSet::new(),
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
        "redis 8.8: Managed Resource command failed: HTTP status 404 for `https://artifacts.example.test/redis-8.8.0-pv1-any.tar.gz`",
    ]
    "#);
    Ok(())
}

#[test]
fn failure_only_setup_plan_does_not_fetch_manifest() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut database = Database::open(&paths)?;
    record_desired_setup_tracks(&mut database, &[("unsupported", "1")])?;
    let catalog = super::ManagedResourceRuntimeCatalog::production()?;
    let installs = super::missing_desired_resource_installs(&database, &catalog)?;
    drop(database);
    let manifest_requests = Arc::new(AtomicUsize::new(0));
    let client: Arc<dyn resources::ResourceHttpClient + Send + Sync> =
        Arc::new(SequencedManifestArtifactClient {
            manifests: Mutex::new(VecDeque::new()),
            archives: BTreeMap::new(),
            manifest_requests: Arc::clone(&manifest_requests),
        });

    let result = super::install_missing_desired_resource_tracks_blocking(
        paths,
        catalog.install_options,
        Some(client),
        installs,
        crate::jobs::DaemonDownloadProgress::disabled(),
    );

    assert!(matches!(
        result,
        Err(DaemonError::UnsupportedManagedResourceRuntime { resource })
            if resource == "unsupported"
    ));
    assert_eq!(manifest_requests.load(Ordering::SeqCst), 0);

    Ok(())
}

#[test]
fn manifest_failure_does_not_hide_existing_setup_plan_failure() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut database = Database::open(&paths)?;
    record_desired_setup_tracks(
        &mut database,
        &[("unsupported", "1"), ("redis", SETUP_DEFAULT_REDIS_TRACK)],
    )?;
    let catalog = super::ManagedResourceRuntimeCatalog::production()?;
    let installs = super::missing_desired_resource_installs(&database, &catalog)?;
    drop(database);
    let client: Arc<dyn resources::ResourceHttpClient + Send + Sync> =
        Arc::new(SequencedManifestArtifactClient {
            manifests: Mutex::new(VecDeque::new()),
            archives: BTreeMap::new(),
            manifest_requests: Arc::new(AtomicUsize::new(0)),
        });

    let result = super::install_missing_desired_resource_tracks_blocking(
        paths,
        catalog.install_options,
        Some(client),
        installs,
        crate::jobs::DaemonDownloadProgress::disabled(),
    );
    let Err(DaemonError::ManagedResourceDefaultInstallFailures { failures }) = result else {
        bail!("expected existing and manifest failures to be aggregated");
    };
    let failure_labels = failures
        .iter()
        .map(|failure| {
            failure
                .split_once(':')
                .map_or(failure.as_str(), |(label, _message)| label)
        })
        .collect::<Vec<_>>();

    assert_debug_snapshot!(failure_labels, @r###"
    [
        "unsupported 1",
        "artifact manifest",
    ]
    "###);

    Ok(())
}

#[tokio::test]
async fn system_reconciliation_upserts_and_installs_caddy_for_existing_state() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let caddy_fixture = setup_default_fixture("caddy")?;

    seed_setup_default_cached_fixture(&paths, tempdir.path(), &[caddy_fixture])?;
    let mut database = Database::open(&paths)?;
    let mut catalog = super::ManagedResourceRuntimeCatalog::production()?;
    catalog.install_options.manifest_url = OFFLINE_TEST_MANIFEST_URL.to_string();

    super::reconcile_system_resources_with_catalog(&paths, &mut database, &catalog).await?;

    let record = database.managed_resource_track("caddy", SETUP_DEFAULT_CADDY_TRACK)?;
    assert_eq!(
        record.desired_state,
        state::ManagedResourceDesiredState::Installed
    );
    assert_eq!(
        record.installed_version.as_deref(),
        Some(SETUP_DEFAULT_CADDY_ARTIFACT_VERSION)
    );
    let Some(current_artifact_path) = record.current_artifact_path else {
        bail!("expected Caddy to record a current artifact path");
    };
    assert!(path_exists(&current_artifact_path)?);
    assert!(database.assigned_ports()?.is_empty());

    Ok(())
}

#[tokio::test]
async fn system_reconciliation_job_records_missing_gateway_when_caddy_install_fails() -> Result<()>
{
    let gateway_listeners = test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));

    seed_setup_default_cached_fixture(&paths, tempdir.path(), &[])?;

    let mut catalog = super::ManagedResourceRuntimeCatalog::production()?;
    catalog.install_options.manifest_url = OFFLINE_TEST_MANIFEST_URL.to_string();
    let result = crate::jobs::run_background_reconciliation_job(
        paths.clone(),
        &gateway_listeners,
        ReconciliationQueue::new(),
        ReconciliationScope::System,
        Some(&catalog),
    )
    .await;
    let Err(DaemonError::ManagedResourceDefaultInstallFailures { failures }) = result else {
        bail!("expected missing Caddy installation to fail system reconciliation job: {result:#?}");
    };
    assert_debug_snapshot!(failures, @r#"
    [
        "caddy 2: Managed Resource command failed: artifact manifest does not include Managed Resource `caddy`",
    ]
    "#);
    let error_message = DaemonError::ManagedResourceDefaultInstallFailures { failures }.to_string();

    let database = Database::open(&paths)?;
    let job = database
        .recent_jobs()?
        .into_iter()
        .find(|job| job.scope == "system")
        .ok_or_else(|| anyhow::anyhow!("missing system reconciliation job"))?;
    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(job.error.as_deref(), Some(error_message.as_str()));

    let caddy_record = database.managed_resource_track("caddy", SETUP_DEFAULT_CADDY_TRACK)?;
    assert_eq!(
        caddy_record.desired_state,
        state::ManagedResourceDesiredState::Installed
    );
    assert!(caddy_record.installed_version.is_none());
    assert!(caddy_record.current_artifact_path.is_none());
    let states = database.runtime_observed_states()?;
    assert!(
        states
            .iter()
            .any(|state| state.subject == RuntimeSubject::Gateway
                && state.status == RuntimeObservedStatus::Stopped)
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
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let php_fixture = setup_default_fixture("php")?;

    let caddy_fixture = setup_default_fixture("caddy")?;
    seed_setup_default_cached_fixture(&paths, tempdir.path(), &[caddy_fixture, php_fixture])?;
    let mut database = Database::open(&paths)?;
    record_desired_setup_tracks(
        &mut database,
        &[
            ("frankenphp", SETUP_DEFAULT_PHP_TRACK),
            ("php", SETUP_DEFAULT_PHP_TRACK),
        ],
    )?;
    let mut catalog = super::ManagedResourceRuntimeCatalog::production()?;
    catalog.install_options.manifest_url = OFFLINE_TEST_MANIFEST_URL.to_string();

    let result =
        super::reconcile_system_resources_with_catalog(&paths, &mut database, &catalog).await;
    let Err(DaemonError::ManagedResourceCommand(ManagedResourceCommandError::Resources(
        ResourcesError::ResourceNotInManifest { resource },
    ))) = result
    else {
        bail!("expected missing frankenphp manifest entry to fail setup default install");
    };

    assert_eq!(resource, "frankenphp");
    let tracks = database.managed_resource_tracks()?;
    for resource_name in ["frankenphp", "php"] {
        let record = find_managed_resource_track(&tracks, resource_name, SETUP_DEFAULT_PHP_TRACK)?;

        assert_eq!(
            record.desired_state,
            state::ManagedResourceDesiredState::Installed
        );
        assert!(
            record.installed_version.is_none(),
            "failed PHP pair install must not record {resource_name} as installed"
        );
        assert!(
            record.current_artifact_path.is_none(),
            "failed PHP pair install must not record a current path for {resource_name}"
        );
    }
    assert!(
        database.assigned_ports()?.is_empty(),
        "failed setup default install must not assign runtime ports"
    );
    assert!(
        database.runtime_observed_states()?.is_empty(),
        "failed setup default install must not start or observe runtime processes"
    );

    Ok(())
}

#[tokio::test]
async fn system_reconciliation_job_fails_unsupported_manifest_track_without_partial_install()
-> Result<()> {
    let gateway_listeners = test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mysql_fixture = setup_default_fixture("mysql")?;
    let unsupported_track = "9.9";

    let caddy_fixture = setup_default_fixture("caddy")?;
    seed_setup_default_cached_fixture(&paths, tempdir.path(), &[caddy_fixture, mysql_fixture])?;
    let mut database = Database::open(&paths)?;
    record_desired_setup_tracks(&mut database, &[("mysql", unsupported_track)])?;
    drop(database);

    let mut catalog = super::ManagedResourceRuntimeCatalog::production()?;
    catalog.install_options.manifest_url = OFFLINE_TEST_MANIFEST_URL.to_string();
    let result = crate::jobs::run_background_reconciliation_job(
        paths.clone(),
        &gateway_listeners,
        ReconciliationQueue::new(),
        ReconciliationScope::System,
        Some(&catalog),
    )
    .await;
    let Err(DaemonError::SystemReconciliationFailures { failures }) = result else {
        bail!("expected install and Gateway fixture failures: {result:#?}");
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
    let error_message = DaemonError::SystemReconciliationFailures { failures }.to_string();

    let database = Database::open(&paths)?;
    let job = database
        .recent_jobs()?
        .into_iter()
        .find(|job| job.scope == "system")
        .ok_or_else(|| anyhow::anyhow!("missing system reconciliation job"))?;

    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(job.error.as_deref(), Some(error_message.as_str()));
    let tracks = database.managed_resource_tracks()?;
    let record = find_managed_resource_track(&tracks, "mysql", unsupported_track)?;

    assert_eq!(
        record.desired_state,
        state::ManagedResourceDesiredState::Installed
    );
    assert!(
        record.installed_version.is_none(),
        "failed mysql install must not record an installed artifact version"
    );
    assert!(
        record.current_artifact_path.is_none(),
        "failed mysql install must not record a current artifact path"
    );

    Ok(())
}

#[tokio::test]
async fn system_reconciliation_continues_independent_setup_defaults_after_failures() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mysql_fixture = setup_default_fixture("mysql")?;
    let redis_fixture = setup_default_fixture("redis")?;
    let unsupported_track = "1";
    let missing_mysql_track = "9.9";

    let caddy_fixture = setup_default_fixture("caddy")?;
    seed_setup_default_cached_fixture(
        &paths,
        tempdir.path(),
        &[caddy_fixture, mysql_fixture, redis_fixture],
    )?;
    let mut database = Database::open(&paths)?;
    record_desired_setup_tracks(
        &mut database,
        &[
            ("mysql", missing_mysql_track),
            ("redis", SETUP_DEFAULT_REDIS_TRACK),
            ("unsupported", unsupported_track),
        ],
    )?;
    let mut catalog = super::ManagedResourceRuntimeCatalog::production()?;
    catalog.install_options.manifest_url = OFFLINE_TEST_MANIFEST_URL.to_string();

    let result =
        super::reconcile_system_resources_with_catalog(&paths, &mut database, &catalog).await;
    let Err(DaemonError::ManagedResourceDefaultInstallFailures { failures }) = result else {
        bail!("expected multiple setup default install failures to be aggregated");
    };

    assert_debug_snapshot!(failures, @r###"
    [
        "unsupported 1: Managed Resource runtime `unsupported` is not supported yet",
        "mysql 9.9: Managed Resource command failed: artifact manifest resource `mysql` has no track `9.9`",
    ]
    "###);

    let tracks = database.managed_resource_tracks()?;
    let redis_record = find_managed_resource_track(&tracks, "redis", SETUP_DEFAULT_REDIS_TRACK)?;
    assert!(
        redis_record.installed_version.is_some(),
        "successful independent setup default must still record an installed artifact version"
    );
    let Some(redis_artifact_path) = &redis_record.current_artifact_path else {
        bail!("successful independent setup default must record a current artifact path");
    };
    assert!(
        path_exists(redis_artifact_path)?,
        "expected installed redis artifact path `{redis_artifact_path}` to exist"
    );

    for (resource_name, track) in [
        ("mysql", missing_mysql_track),
        ("unsupported", unsupported_track),
    ] {
        let record = find_managed_resource_track(&tracks, resource_name, track)?;

        assert!(
            record.installed_version.is_none(),
            "failed setup default must not record {resource_name} as installed"
        );
        assert!(
            record.current_artifact_path.is_none(),
            "failed setup default must not record a current path for {resource_name}"
        );
    }

    assert!(
        database.assigned_ports()?.is_empty(),
        "setup default installs must not assign runtime ports"
    );
    let runtime_states = database.runtime_observed_states()?;
    for (resource_name, track) in [
        ("mysql", missing_mysql_track),
        ("redis", SETUP_DEFAULT_REDIS_TRACK),
    ] {
        assert!(
            !runtime_has_status_for_resource(
                &runtime_states,
                resource_name,
                track,
                RuntimeObservedStatus::Running,
            ),
            "setup default install unexpectedly started {resource_name}"
        );
        assert!(
            !runtime_has_status_for_resource(
                &runtime_states,
                resource_name,
                track,
                RuntimeObservedStatus::Failed,
            ),
            "setup default install unexpectedly failed runtime state for {resource_name}"
        );
        assert_eq!(
            runtime_files_exist_for_resource(&paths, resource_name, track)?,
            RuntimeFilePresence {
                metadata: false,
                config: false,
            },
            "setup default install unexpectedly wrote runtime files for {resource_name}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn demanded_resource_reassigns_persisted_port_when_non_pv_listener_occupies_it() -> Result<()>
{
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    let stale_smtp_port = seed_mailpit_runtime_port(&paths, FAKE_MAILPIT_TRACK, "smtp")?;
    let _stale_smtp_guard = TcpListener::bind(("127.0.0.1", stale_smtp_port))?;
    let stale_dashboard_port = seed_mailpit_runtime_port(&paths, FAKE_MAILPIT_TRACK, "dashboard")?;
    let _stale_dashboard_guard = TcpListener::bind(("127.0.0.1", stale_dashboard_port))?;

    let result = reconcile_project_env_with_fake_runtime_catalog(&paths, &project.id).await;
    let reassign_snapshot = {
        let database = Database::open(&paths)?;

        (
            format!("{result:#?}"),
            read_optional_dotenv(&project)?,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        )
    };
    let stale_port_still_assigned = reassign_snapshot.2.iter().any(|assignment| {
        matches!(
            &assignment.owner,
            state::PortOwner::Resource { name, track, port }
                if name == "mailpit"
                    && track == FAKE_MAILPIT_TRACK
                    && ((port == "smtp" && assignment.port == stale_smtp_port)
                        || (port == "dashboard" && assignment.port == stale_dashboard_port))
        )
    });

    let cleanup_result = runtimes.cleanup().await;
    match (result.as_ref(), cleanup_result) {
        (Err(operation_error), Err(cleanup_error)) => {
            bail!(
                "operation failed: {operation_error:#}; fixture cleanup failed: {cleanup_error:#}"
            )
        }
        (_, Err(cleanup_error)) => return Err(cleanup_error),
        _ => {}
    }

    assert!(
        result.is_ok(),
        "expected occupied stale port to be reassigned, got {result:#?}"
    );
    assert!(
        !stale_port_still_assigned,
        "expected stale non-PV listener ports {stale_smtp_port} and {stale_dashboard_port} to be released"
    );
    assert_runtime_status(
        &reassign_snapshot.3,
        FAKE_MAILPIT_TRACK,
        RuntimeObservedStatus::Running,
    );
    assert_with_normalized_runtime(
        tempdir.path(),
        "demanded_resource_reassigns_persisted_port_when_non_pv_listener_occupies_it",
        reassign_snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn rustfs_reconciliation_creates_bucket_and_renders_env() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_rustfs_bucket_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
    reserve_available_rustfs_ports(&paths)?;

    reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await?;
    let snapshot = {
        let database = Database::open(&paths)?;
        let allocations = database.resource_allocations(&project.id, "rustfs")?;
        let Some(allocation) = allocations.first() else {
            bail!("RustFS reconciliation did not record an allocation");
        };

        (
            read_dotenv(&project)?,
            database.managed_resource_track("rustfs", RUSTFS_TRACK)?,
            read_optional_rustfs_probe(&paths, &allocation.generated_name).await?,
            allocations,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        )
    };

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    runtimes.cleanup().await?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "rustfs_reconciliation_creates_bucket_and_renders_env",
        snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn rustfs_ready_allocation_reconciliation_repairs_missing_bucket_and_preserves_env()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_rustfs_bucket_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
    reserve_available_rustfs_ports(&paths)?;

    reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await?;
    let (bucket, allocation_env_before) = {
        let database = Database::open(&paths)?;
        let allocations = database.resource_allocations(&project.id, "rustfs")?;
        let Some(allocation) = allocations.first() else {
            bail!("RustFS reconciliation did not record an allocation");
        };

        (allocation.generated_name.clone(), allocation.env.clone())
    };
    delete_rustfs_bucket(&paths, &bucket).await?;

    reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await?;
    let repaired_probe = read_optional_rustfs_probe(&paths, &bucket).await?;
    let snapshot = {
        let database = Database::open(&paths)?;
        let allocations = database.resource_allocations(&project.id, "rustfs")?;
        let Some(allocation) = allocations.first() else {
            bail!("RustFS reconciliation did not preserve an allocation");
        };

        assert_eq!(
            allocation.env, allocation_env_before,
            "Ready RustFS allocation env should not change during drift repair"
        );
        assert_eq!(
            repaired_probe,
            Some("pv rustfs probe".to_string()),
            "Ready RustFS allocation reconciliation should verify object access"
        );

        (
            read_dotenv(&project)?,
            allocations,
            rustfs_bucket_exists(&paths, &bucket).await?,
            repaired_probe,
        )
    };

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    runtimes.cleanup().await?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "rustfs_ready_allocation_reconciliation_repairs_missing_bucket_and_preserves_env",
        snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn rustfs_port_reassignment_renders_current_endpoint_for_ready_allocation() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_rustfs_bucket_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
    let rustfs_ports = reserve_available_rustfs_ports(&paths)?;

    reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await?;
    let (bucket, initial_endpoint) = {
        let database = Database::open(&paths)?;
        let track = database.managed_resource_track("rustfs", RUSTFS_TRACK)?;
        let allocations = database.resource_allocations(&project.id, "rustfs")?;
        let Some(allocation) = allocations.first() else {
            bail!("RustFS reconciliation did not record an allocation");
        };

        (
            allocation.generated_name.clone(),
            required_env_value(&track.env, "endpoint")?,
        )
    };
    stop_recorded_rustfs_runtime(&paths).await?;
    let _port_guards = bind_loopback_ports_when_available(rustfs_ports).await?;

    reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await?;
    let snapshot = {
        let database = Database::open(&paths)?;
        let track = database.managed_resource_track("rustfs", RUSTFS_TRACK)?;
        let current_endpoint = required_env_value(&track.env, "endpoint")?;
        let allocations = database.resource_allocations(&project.id, "rustfs")?;
        let Some(allocation) = allocations.first() else {
            bail!("RustFS reconciliation did not preserve an allocation");
        };
        let dotenv = read_dotenv(&project)?;

        assert_eq!(allocation.generated_name, bucket);
        assert_ne!(
            initial_endpoint, current_endpoint,
            "test setup should force RustFS onto a new API endpoint"
        );
        assert!(
            !allocation.env.contains_key("endpoint"),
            "Ready allocation env should not persist resource-level endpoint values"
        );
        assert!(
            dotenv.contains(&format!("S3_ENDPOINT={current_endpoint}")),
            "resource-level endpoint should render from current RustFS resource env"
        );
        assert!(
            dotenv.contains(&format!("AWS_ENDPOINT={current_endpoint}")),
            "allocation endpoint should render from current RustFS resource env"
        );
        assert!(
            dotenv.contains(&format!("AWS_URL={current_endpoint}")),
            "allocation URL should render from current RustFS resource env"
        );

        (
            dotenv,
            track,
            allocations,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        )
    };

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    runtimes.cleanup().await?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "rustfs_port_reassignment_renders_current_endpoint_for_ready_allocation",
        snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn rustfs_allocation_failure_preserves_project_env_and_records_failed_runtime() -> Result<()>
{
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_rustfs_bucket_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    state::fs::write_sensitive_file(&project.path.join(".env"), "EXISTING=value\n")?;
    seed_auth_rejecting_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
    reserve_available_rustfs_ports(&paths)?;

    let result = reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await;
    let snapshot = {
        let database = Database::open(&paths)?;

        (
            format!("{result:#?}"),
            read_dotenv(&project)?,
            database.resource_allocations(&project.id, "rustfs")?,
            database.runtime_observed_states()?,
            database.project_env_observed_state(&project.id)?,
        )
    };
    assert!(
        result.is_err(),
        "expected RustFS allocation failure, got {result:#?}"
    );
    assert!(
        snapshot
            .2
            .iter()
            .all(|allocation| allocation.status != ResourceAllocationStatus::Ready),
        "allocation failure should not mark RustFS allocations Ready"
    );
    assert!(
        snapshot
            .3
            .iter()
            .any(|state| state.status == RuntimeObservedStatus::Failed),
        "allocation failure should record a failed RustFS runtime"
    );
    assert_with_normalized_runtime(
        tempdir.path(),
        "rustfs_allocation_failure_preserves_project_env_and_records_failed_runtime",
        snapshot,
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn failed_ready_allocation_rechecks_block_unrelated_resource_env_refresh() -> Result<()> {
    let gateway_listeners = test_gateway_listeners()?;
    let mut checks = Vec::new();
    for mode in ["targeted", "project", "recording"] {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
        let config = "serve: false\nenv:\n  REVISION: initial\nmailpit:\n  version: '1.0'\n  env:\n    MAIL_HOST: '${smtp_host}'\nrustfs:\n  version: '1.0'\n  allocations:\n    uploads:\n      env:\n        BUCKET: '${bucket}'\n";
        let broken = link_project(
            &paths,
            &tempdir.path().join("broken"),
            "broken.test",
            config,
        )?;
        let healthy = link_project(
            &paths,
            &tempdir.path().join("healthy"),
            "healthy.test",
            "serve: false\nmailpit:\n  version: '1.0'\n  env:\n    MAIL_HOST: '${smtp_host}'\nrustfs:\n  version: '1.0'\n  env:\n    ENDPOINT: '${endpoint}'\n",
        )?;
        let already_failing = if mode == "recording" {
            Some(link_project(
                &paths,
                &tempdir.path().join("already-failing"),
                "already-failing.test",
                config,
            )?)
        } else {
            None
        };
        seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
        seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
        reserve_available_rustfs_ports(&paths)?;
        let mut catalog = super::rustfs_runtime_catalog(OFFLINE_TEST_MANIFEST_URL)?;
        catalog.adapters.insert(
            "mailpit",
            Box::new(super::fake::FakeMailpitRuntimeAdapter::new()?),
        );
        let mut database = Database::open(&paths)?;
        let capture = || -> Result<_> {
            let database = Database::open(&paths)?;
            Ok((
                database.resource_allocations(&broken.id, "rustfs")?,
                read_dotenv(&broken)?,
                database.project_env_observed_state(&broken.id)?,
                database.project_env_observed_state(&healthy.id)?,
                database
                    .runtime_observed_states()?
                    .into_iter()
                    .find(|state| {
                        state.subject
                            == RuntimeSubject::Resource {
                                name: "rustfs".to_owned(),
                                track: RUSTFS_TRACK.to_owned(),
                            }
                    }),
            ))
        };
        let capture_job = |previous_ids: &BTreeSet<String>, scope: &str| -> Result<_> {
            let mut database = Database::open(&paths)?;
            let jobs = database
                .recent_jobs()?
                .into_iter()
                .filter(|job| !previous_ids.contains(&job.id))
                .collect::<Vec<_>>();
            let [job] = jobs.as_slice() else {
                bail!("expected one new {scope} job: {jobs:#?}");
            };
            if job.scope != scope {
                bail!("expected {scope} job, got {}", job.scope);
            }
            let coverage = state::testing::transaction(&mut database, |transaction| {
                let mut statement = transaction.prepare("SELECT subject_kind, subject_id FROM job_diagnostic_outcomes WHERE job_id = ?1 AND outcome = 'success' ORDER BY subject_kind, subject_id")?;
                statement
                    .query_map([&job.id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()
            })?;
            Ok((job.status, job.error.clone(), coverage))
        };
        let verification: Result<_> = async {
            write_project_config(&broken, &format!("{config}    retired: {{}}\n"))?;
            crate::project_env::reconcile_project_env_with_catalog(&paths, &broken.id, &catalog).await?;
            write_project_config(&broken, config)?;
            crate::project_env::reconcile_project_env_with_catalog(&paths, &broken.id, &catalog).await?;
            crate::project_env::reconcile_project_env_with_catalog(&paths, &healthy.id, &catalog).await?;
            if let Some(project) = &already_failing {
                crate::project_env::reconcile_project_env_with_catalog(&paths, &project.id, &catalog).await?;
            }
            let already_failing_initial = already_failing.as_ref().map(|project| -> Result<_> {
                Ok((database.resource_allocations(&project.id, "rustfs")?, read_dotenv(project)?, database.project_env_observed_state(&project.id)?))
            }).transpose()?;
            let healthy_env = read_dotenv(&healthy)?;
            let initial = capture()?;
            let bucket = initial.0.iter().find(|allocation| allocation.allocation_name == "uploads")
                .ok_or_else(|| anyhow!("missing uploads allocation"))?.generated_name.clone();
            stop_recorded_rustfs_runtime(&paths).await?;
            seed_auth_rejecting_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
            if mode == "recording" {
                state::testing::transaction(&mut database, |transaction| transaction.execute_batch(&format!(
                    "CREATE TRIGGER reject_readiness_invalidation BEFORE UPDATE OF status ON resource_allocations
                     WHEN OLD.project_id = '{}' AND OLD.status = 'ready' AND NEW.status = 'desired'
                     BEGIN SELECT RAISE(FAIL, 'fixture rejected allocation readiness invalidation'); END;", broken.id
                )))?;
            }
            let before_ids = database.recent_jobs()?.into_iter().map(|job| job.id).collect();
            let result = if mode == "project" {
                crate::project_env::reconcile_project_env_with_catalog(&paths, &broken.id, &catalog)
                    .await.map(|_| ())
            } else {
                crate::jobs::run_background_reconciliation_job(paths.clone(), &gateway_listeners, ReconciliationQueue::new(),
                    ReconciliationScope::resource("rustfs", RUSTFS_TRACK)?, Some(&catalog)).await
            };
            let failure = capture()?;
            let failure_job = if mode == "project" { None } else {
                Some(capture_job(&before_ids, "resource:rustfs:1.0")?)
            };
            let failure_display = result.as_ref().err().map(ToString::to_string);
            let original_reason = format!("RustFS admin error: failed to create bucket `{bucket}`; service error");
            let exact_error = match &result {
                Err(DaemonError::ProjectAllocationFailureRecordingFailed { project_id, allocation, recording }) if mode == "recording" => {
                    project_id == &broken.id
                        && matches!(allocation.as_ref(), DaemonError::UnexpectedProtocolResponse { reason } if reason == &original_reason)
                        && matches!(recording.as_ref(), DaemonError::State(StateError::Sqlite(error)) if error.to_string() == "fixture rejected allocation readiness invalidation")
                        && failure_display.as_deref() == Some(format!("Project `{}` Managed Resource allocation failed with `daemon protocol error: {original_reason}`; additionally failed to record the Project failure: state error: SQLite error: fixture rejected allocation readiness invalidation", broken.id).as_str())
                }
                Err(DaemonError::UnexpectedProtocolResponse { reason }) if mode == "project" => reason == &original_reason,
                Ok(()) if mode == "targeted" => true,
                _ => false,
            };
            let expected_message = if mode == "recording" { failure_display.clone() } else {
                Some(format!("daemon protocol error: {original_reason}"))
            };
            let mut phase_checks = vec![
                ("original typed error", exact_error),
                ("initial verified allocation and inactive history", initial.0.len() == 2 && initial.0.iter().all(|allocation| !allocation.env.is_empty() && allocation.status == if allocation.allocation_name == "uploads" { ResourceAllocationStatus::Ready } else { ResourceAllocationStatus::Inactive })),
                ("failed check preserves env", failure.1 == initial.1),
                ("failed check records original Project failure", failure.2.as_ref().is_some_and(|state| state.status == ProjectEnvObservedStatus::Failed && state.message == expected_message)),
                ("truthful runtime status", failure.4.as_ref().is_some_and(|state| state.status == if mode == "project" { RuntimeObservedStatus::Failed } else { RuntimeObservedStatus::Running })),
            ];
            let mut expected_allocations = initial.0.clone();
            for (expected, actual) in expected_allocations.iter_mut().zip(&failure.0) {
                if expected.status == ResourceAllocationStatus::Ready && mode != "recording" {
                    expected.status = ResourceAllocationStatus::Desired;
                }
                expected.updated_at.clone_from(&actual.updated_at);
            }
            phase_checks.push(("failed check invalidates only active readiness", failure.0 == expected_allocations));
            if let Some((status, error, coverage)) = failure_job {
                if mode == "recording" {
                    phase_checks.push(("recording failure is fatal without success coverage", status == JobStatus::Failed && error == failure_display && coverage.is_empty()));
                } else {
                    phase_checks.push(("partial allocation failure has exact healthy coverage", status == JobStatus::Succeeded && coverage == BTreeSet::from([
                        ("resource".to_owned(), "rustfs:1.0".to_owned()), ("project".to_owned(), healthy.id.clone()),
                    ])));
                }
            }
            if mode == "recording" {
                let (Some(project), Some((initial_allocations, initial_env, initial_observed))) = (&already_failing, &already_failing_initial) else {
                    bail!("expected earlier allocation failure fixture");
                };
                let [initial_allocation] = initial_allocations.as_slice() else {
                    bail!("expected one earlier Ready allocation");
                };
                let allocations = database.resource_allocations(&project.id, "rustfs")?;
                let observed = database.project_env_observed_state(&project.id)?;
                let mut expected_allocations = initial_allocations.clone();
                for (expected, actual) in expected_allocations.iter_mut().zip(&allocations) {
                    expected.status = ResourceAllocationStatus::Desired;
                    expected.updated_at.clone_from(&actual.updated_at);
                }
                phase_checks.extend([
                    ("earlier Project initially verified its allocation", initial_allocation.status == ResourceAllocationStatus::Ready && !initial_allocation.env.is_empty() && initial_observed.as_ref().is_some_and(|state| state.status == ProjectEnvObservedStatus::Rendered)),
                    ("earlier ordinary failure invalidates its own readiness", allocations == expected_allocations),
                    ("earlier ordinary failure retains its own cause", observed.as_ref().is_some_and(|state| state.status == ProjectEnvObservedStatus::Failed && state.message == Some(format!("daemon protocol error: RustFS admin error: failed to create bucket `{}`; service error", initial_allocation.generated_name)))),
                    ("earlier ordinary failure preserves its env", read_dotenv(project)? == *initial_env),
                    ("scoped fatal preserves healthy observation and env", failure.3 == initial.3 && read_dotenv(&healthy)? == healthy_env),
                ]);
                return Ok(phase_checks);
            }
            if mode == "project" {
                crate::project_env::reconcile_project_env_with_catalog(&paths, &healthy.id, &catalog).await?;
            }
            let before_mailpit = capture()?;
            phase_checks.push(("healthy same-track verification restores runtime only", before_mailpit.4.as_ref().is_some_and(|state| state.status == RuntimeObservedStatus::Running)
                && before_mailpit.3.as_ref().is_some_and(|state| state.status == ProjectEnvObservedStatus::Rendered)));
            state::testing::transaction(&mut database, |transaction| {
                transaction.execute_batch(&format!(
                    "CREATE TRIGGER reject_unrelated_allocation_insert
                     BEFORE INSERT ON resource_allocations
                     WHEN NEW.project_id = '{broken_id}' AND NEW.resource_name = 'rustfs'
                     BEGIN SELECT RAISE(FAIL, 'fixture rejected unrelated RustFS allocation write'); END;
                     CREATE TRIGGER reject_unrelated_allocation_update
                     BEFORE UPDATE ON resource_allocations
                     WHEN OLD.project_id = '{broken_id}' AND OLD.resource_name = 'rustfs'
                     BEGIN SELECT RAISE(FAIL, 'fixture rejected unrelated RustFS allocation write'); END;
                     CREATE TRIGGER reject_unrelated_observation_insert
                     BEFORE INSERT ON observed_states
                     WHEN NEW.subject_kind = 'project_env' AND NEW.subject_id = '{broken_id}'
                     BEGIN SELECT RAISE(FAIL, 'fixture rejected unrelated Project observation write'); END;
                     CREATE TRIGGER reject_unrelated_observation_update
                     BEFORE UPDATE ON observed_states
                     WHEN OLD.subject_kind = 'project_env' AND OLD.subject_id = '{broken_id}'
                     BEGIN SELECT RAISE(FAIL, 'fixture rejected unrelated Project observation write'); END;",
                    broken_id = broken.id,
                ))
            })?;
            write_project_config(&broken, &config.replace("REVISION: initial", "REVISION: changed"))?;
            let before_ids = database.recent_jobs()?.into_iter().map(|job| job.id).collect();
            crate::jobs::run_background_reconciliation_job(paths.clone(), &gateway_listeners, ReconciliationQueue::new(),
                ReconciliationScope::resource("mailpit", FAKE_MAILPIT_TRACK)?, Some(&catalog)).await?;
            let mailpit = capture()?;
            let mailpit_job = capture_job(&before_ids, "resource:mailpit:1.0")?;
            phase_checks.extend([
                ("unrelated refresh preserves failed Project and last valid env", mailpit.1 == initial.1 && mailpit.2 == before_mailpit.2),
                ("unrelated refresh leaves allocations untouched", mailpit.0 == before_mailpit.0),
                ("unrelated refresh covers only verified subjects", mailpit_job.0 == JobStatus::Succeeded && mailpit_job.2 == BTreeSet::from([
                    ("resource".to_owned(), "mailpit:1.0".to_owned()), ("project".to_owned(), healthy.id.clone()),
                ])),
            ]);
            state::testing::transaction(&mut database, |transaction| {
                transaction.execute_batch(
                    "DROP TRIGGER reject_unrelated_allocation_insert;
                     DROP TRIGGER reject_unrelated_allocation_update;
                     DROP TRIGGER reject_unrelated_observation_insert;
                     DROP TRIGGER reject_unrelated_observation_update;",
                )
            })?;
            stop_recorded_rustfs_runtime(&paths).await?;
            // The fake keeps buckets in memory, so the restarted runtime has lost the bucket and
            // this reconciliation must repair it.
            seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
            let before_ids = database.recent_jobs()?.into_iter().map(|job| job.id).collect();
            crate::jobs::run_background_reconciliation_job(paths.clone(), &gateway_listeners, ReconciliationQueue::new(),
                ReconciliationScope::resource("rustfs", RUSTFS_TRACK)?, Some(&catalog)).await?;
            let repaired = capture()?;
            let repaired_job = capture_job(&before_ids, "resource:rustfs:1.0")?;
            let mut repaired_allocations = initial.0.clone();
            for (expected, actual) in repaired_allocations.iter_mut().zip(&repaired.0) {
                expected.updated_at.clone_from(&actual.updated_at);
            }
            phase_checks.extend([
                ("real repair preserves allocation identity and env", repaired.0 == repaired_allocations && read_optional_rustfs_probe(&paths, &bucket).await? == Some("pv rustfs probe".to_owned())),
                ("real repair renders pending env change", repaired.1 == initial.1.replace("REVISION=initial", "REVISION=changed") && repaired.2.as_ref().is_some_and(|state| state.status == ProjectEnvObservedStatus::Rendered)),
                ("real repair covers both verified Projects", repaired_job.0 == JobStatus::Succeeded && repaired_job.2 == BTreeSet::from([
                    ("resource".to_owned(), "rustfs:1.0".to_owned()), ("project".to_owned(), healthy.id.clone()), ("project".to_owned(), broken.id.clone()),
                ])),
            ]);
            Ok(phase_checks)
        }.await;
        let cleanup_result = runtimes.cleanup().await;
        let phase_checks = match (verification, cleanup_result) {
            (Ok(phase_checks), Ok(())) => phase_checks,
            (Err(operation_error), Ok(())) => return Err(operation_error),
            (Ok(_), Err(cleanup_error)) => return Err(cleanup_error),
            (Err(operation_error), Err(cleanup_error)) => {
                bail!(
                    "operation failed: {operation_error:#}; fixture cleanup failed: {cleanup_error:#}"
                )
            }
        };
        checks.extend(
            phase_checks
                .into_iter()
                .map(|(check, passed)| (mode, check, passed)),
        );
    }
    assert!(checks.iter().all(|(_, _, passed)| *passed), "{checks:#?}");
    Ok(())
}

#[tokio::test]
async fn rustfs_runtime_receives_private_credentials_without_persisting_them() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project_with_rustfs_bucket_env(&paths, &tempdir.path().join("project"))?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_rustfs_fixture_artifact(&paths, RUSTFS_TRACK)?;
    reserve_available_rustfs_ports(&paths)?;

    reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await?;
    // The fake checks every request's signature against the keys it was started with, so the
    // allocation succeeding proves PV passed the runtime its recorded keys.
    let first_snapshot = rustfs_runtime_credential_snapshot(&paths, &project.id)?;
    assert_runtime_metadata_omits_credentials(&first_snapshot)?;
    assert_rustfs_runtime_uses_supported_arguments(&first_snapshot);

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await?;
    reserve_available_rustfs_ports(&paths)?;

    write_project_config(
        &project,
        r#"rustfs:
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
"#,
    )?;
    reconcile_project_env_with_rustfs_runtime_catalog(&paths, &project.id).await?;
    let restarted_snapshot = rustfs_runtime_credential_snapshot(&paths, &project.id)?;
    assert_runtime_metadata_omits_credentials(&restarted_snapshot)?;
    assert_rustfs_runtime_uses_supported_arguments(&restarted_snapshot);
    assert_eq!(
        first_snapshot.recorded_access_key, restarted_snapshot.recorded_access_key,
        "RustFS access key should remain stable from recorded context"
    );
    assert_eq!(
        first_snapshot.recorded_secret_key, restarted_snapshot.recorded_secret_key,
        "RustFS secret key should remain stable from recorded context"
    );

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    runtimes.cleanup().await?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "rustfs_runtime_receives_private_credentials_without_persisting_them",
        (first_snapshot, restarted_snapshot),
    )?;

    Ok(())
}

#[tokio::test]
async fn demanded_resource_records_failed_runtime_when_readiness_fails_before_env_rendering()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_unready_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;

    let result = reconcile_project_env_with_unready_fake_runtime_catalog(&paths, &project.id).await;
    let failure_snapshot = {
        let database = Database::open(&paths)?;
        let runtime_states = database.runtime_observed_states()?;
        let runtime_files = runtime_files_exist(&paths, FAKE_MAILPIT_TRACK)?;

        (
            format!("{result:#?}"),
            read_optional_dotenv(&project)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.assigned_ports()?,
            runtime_states.clone(),
            runtime_files.clone(),
            database.project_env_observed_state(&project.id)?,
        )
    };

    assert!(
        result.is_err(),
        "expected readiness failure, got {result:#?}"
    );
    assert_eq!(
        failure_snapshot.5,
        RuntimeFilePresence {
            metadata: false,
            config: false,
        },
        "expected readiness failure cleanup to remove runtime files"
    );
    assert_with_normalized_runtime(
        tempdir.path(),
        "demanded_resource_records_failed_runtime_when_readiness_fails_before_env_rendering",
        failure_snapshot,
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn failed_demanded_resource_still_renews_existing_project_tls_before_returning_error()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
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
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    let dotenv_before = "USER_VALUE=preserved\n";
    state::fs::write_sensitive_file(&project.path.join(".env"), dotenv_before)?;
    let config_before = state::fs::read_to_string(&project.config_path)?;
    let local_ca = platform::generate_local_ca()?;
    state::fs::write_sensitive_file(&paths.ca_certificate(), &local_ca.certificate_pem)?;
    state::fs::write_sensitive_file(&paths.ca_private_key(), &local_ca.private_key_pem)?;
    write_expiring_project_certificate(&paths, &project, &local_ca)?;
    seed_unready_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;

    let result = reconcile_project_env_with_unready_fake_runtime_catalog(&paths, &project.id).await;
    let database = Database::open(&paths)?;
    let observed = database
        .project_env_observed_state(&project.id)?
        .ok_or_else(|| anyhow::anyhow!("expected failed Project env observation"))?;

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
        &paths,
        &project,
        &local_ca.certificate_pem,
    )?);
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn demanded_resource_cleans_runtime_files_when_process_exits_after_readiness() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_fast_exit_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    seed_mailpit_runtime_ports(&paths, FAKE_MAILPIT_TRACK)?;

    let result =
        reconcile_project_env_with_fast_exit_fake_runtime_catalog(&paths, &project.id).await;
    if let Err(error) = &result
        && !matches!(
            error.downcast_ref::<DaemonError>(),
            Some(DaemonError::UnexpectedProtocolResponse { .. })
        )
    {
        return Err(mailpit_fixture_error(&paths, error));
    }
    let failure_snapshot = {
        let database = Database::open(&paths)?;
        let runtime_states = database.runtime_observed_states()?;

        (
            format!("{result:#?}"),
            read_optional_dotenv(&project)?,
            database.assigned_ports()?,
            runtime_states.clone(),
            runtime_files_exist(&paths, FAKE_MAILPIT_TRACK)?,
            database.project_env_observed_state(&project.id)?,
        )
    };

    assert!(
        result.is_err(),
        "expected fast-exit runtime failure, got {result:#?}"
    );
    assert_failed_mailpit_runtime(&failure_snapshot.3);
    assert_eq!(
        failure_snapshot.4,
        RuntimeFilePresence {
            metadata: false,
            config: false,
        },
        "expected fast-exit failure cleanup to remove runtime files"
    );
    assert!(
        !state::fs::path_exists(
            &paths.monitor_dir(&format!("resources/mailpit/{FAKE_MAILPIT_TRACK}"))
        ),
        "expected fast-exit failure cleanup to release the runtime's monitor"
    );
    assert_with_normalized_runtime(
        tempdir.path(),
        "demanded_resource_cleans_runtime_files_when_process_exits_after_readiness",
        failure_snapshot,
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn system_reconciliation_preserves_removed_demanded_tracks() -> Result<()> {
    for (resource_name, demanded_resource) in [
        ("mailpit", "mailpit"),
        ("php", "frankenphp"),
        ("frankenphp", "php"),
    ] {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let caddy_fixture = setup_default_fixture("caddy")?;
        seed_setup_default_cached_fixture(&paths, tempdir.path(), &[caddy_fixture])?;
        let mut database = Database::open(&paths)?;
        let before = database.record_managed_resource_track_removal_intent(
            resource_name,
            "1.0",
            false,
            true,
        )?;
        let catalog = super::fake_runtime_catalog(OFFLINE_TEST_MANIFEST_URL)?;
        let demands = BTreeSet::from([DemandedResourceTrack::new(demanded_resource, "1.0")]);

        let result = super::reconcile_system_resources_with_catalog_and_progress(
            &paths,
            &mut database,
            &catalog,
            &demands,
            DaemonDownloadProgress::disabled(),
        )
        .await;

        assert!(matches!(
            result,
            Err(DaemonError::ManagedResourceTrackRemoved { resource, track })
                if resource == resource_name && track == "1.0"
        ));
        assert_eq!(
            database.managed_resource_track(resource_name, "1.0")?,
            before
        );
        assert!(database.assigned_ports()?.is_empty());
        assert!(database.runtime_observed_states()?.is_empty());
        let caddy = database.managed_resource_track("caddy", "2")?;
        assert!(caddy.installed_version.is_some());
    }

    Ok(())
}

#[tokio::test]
async fn demanded_removed_track_fails_without_starting_runtime() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    {
        let mut database = Database::open(&paths)?;
        database.record_managed_resource_track_removal_intent(
            "mailpit",
            FAKE_MAILPIT_TRACK,
            false,
            true,
        )?;
    }
    seed_mailpit_runtime_ports(&paths, FAKE_MAILPIT_TRACK)?;

    let result = reconcile_project_env_with_fake_runtime_catalog(&paths, &project.id).await;
    let failure_snapshot = {
        let database = Database::open(&paths)?;
        let runtime_states = database.runtime_observed_states()?;

        (
            format!("{result:#?}"),
            read_optional_dotenv(&project)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.assigned_ports()?,
            runtime_states.clone(),
            database.project_env_observed_state(&project.id)?,
        )
    };

    if result.is_ok() {
        write_project_config(
            &project,
            r#"env:
  APP_URL: "${url}"
"#,
        )?;
        let _cleanup = reconcile_project_env_with_fake_runtime_catalog(&paths, &project.id).await;
    }

    assert!(
        result.is_err(),
        "expected removed track to fail before runtime start, got {result:#?}"
    );
    assert_with_normalized_runtime(
        tempdir.path(),
        "demanded_removed_track_fails_without_starting_runtime",
        failure_snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn demand_change_stops_previous_runtime_when_new_runtime_readiness_fails() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mailpit:
  version: "1.0"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_fake_mailpit_artifact(&paths, FAKE_MAILPIT_TRACK)?;
    seed_mailpit_runtime_ports(&paths, FAKE_MAILPIT_TRACK)?;

    reconcile_project_env_with_fake_runtime_catalog(&paths, &project.id).await?;

    write_project_config(
        &project,
        r#"mailpit:
  version: "1.1"
  env:
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAILPIT_DASHBOARD: "${dashboard_url}"
"#,
    )?;
    seed_unready_fake_mailpit_artifact(&paths, FAKE_MAILPIT_NEXT_TRACK)?;

    let result = reconcile_project_env_with_unready_fake_runtime_catalog(&paths, &project.id).await;
    let failure_snapshot = {
        let database = Database::open(&paths)?;
        let runtime_states = database.runtime_observed_states()?;

        (
            format!("{result:#?}"),
            read_dotenv(&project)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_TRACK)?,
            database.managed_resource_track("mailpit", FAKE_MAILPIT_NEXT_TRACK)?,
            database.assigned_ports()?,
            runtime_states.clone(),
        )
    };
    assert!(
        result.is_err(),
        "expected readiness failure, got {result:#?}"
    );
    assert_runtime_status(
        &failure_snapshot.5,
        FAKE_MAILPIT_TRACK,
        RuntimeObservedStatus::Stopped,
    );
    assert_runtime_status(
        &failure_snapshot.5,
        FAKE_MAILPIT_NEXT_TRACK,
        RuntimeObservedStatus::Failed,
    );
    assert_with_normalized_runtime(
        tempdir.path(),
        "demand_change_stops_previous_runtime_when_new_runtime_readiness_fails",
        failure_snapshot,
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn demanded_resource_uses_async_readiness_and_allocation_hooks() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"mysql:
  version: "8.0"
  allocations:
    app-db:
      env:
        DATABASE_URL: "${url}"
"#,
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_fake_sql_artifact(&paths, "mysql", FAKE_SQL_TRACK)?;
    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let catalog = super::ManagedResourceRuntimeCatalog::with_adapter(
        super::ManagedResourceInstallOptions {
            manifest_url: resources::default_artifact_manifest_url().to_string(),
            target_platform: resources::TargetPlatform::current()?,
        },
        AsyncSqlHookRuntimeAdapter::new(Arc::clone(&hook_events))?,
    );
    let database = Database::open(&paths)?;

    crate::project_env::reconcile_project_env_with_catalog(&paths, &project.id, &catalog).await?;
    let started_snapshot = (
        read_dotenv(&project)?,
        database.resource_allocations(&project.id, "mysql")?,
        database.runtime_observed_states()?,
        cloned_hook_events(&hook_events)?,
    );

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    crate::project_env::reconcile_project_env_with_catalog(&paths, &project.id, &catalog).await?;
    runtimes.cleanup().await?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "demanded_resource_uses_async_readiness_and_allocation_hooks",
        started_snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn resource_readiness_slots_include_start_and_poll_during_preparation() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "env:\n  APP_URL: \"${url}\"\n",
    )?;
    let tracks = ["8.0", "8.1", "8.2", "8.3", "8.4"];
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    for track in tracks {
        seed_fake_sql_artifact(&paths, "mysql", track)?;
        let port = pv_fake::port()?;
        Database::open(&paths)?.assign_port(
            PortRequest::resource_port("mysql", track, "mysql", port, port, port),
            |candidate| candidate == port,
        )?;
    }
    let gate = Arc::new(ReadinessWaveGate::with_gated_preparation("8.4"));
    let allocation_events = Arc::new(Mutex::new(Vec::new()));
    let catalog = super::ManagedResourceRuntimeCatalog::with_adapter(
        super::ManagedResourceInstallOptions {
            manifest_url: resources::default_artifact_manifest_url().to_owned(),
            target_platform: resources::TargetPlatform::current()?,
        },
        GatedSqlRuntimeAdapter::new(Arc::clone(&gate), Arc::clone(&allocation_events))?,
    );
    let plan = crate::project_env::ProjectResourcePlan {
        resources: tracks
            .into_iter()
            .map(|track| ProjectManagedResourceInput {
                resource_name: "mysql".to_owned(),
                track: track.to_owned(),
            })
            .collect(),
        allocations: BTreeMap::new(),
    };
    let supervisor = ProcessSupervisor::new(paths.clone());
    let mut database = Database::open(&paths)?;
    let mut context = super::ResourceTrackReconciliationContext {
        catalog: &catalog,
        supervisor: &supervisor,
    };
    let reconciliation =
        super::reconcile_resource_tracks(&paths, &mut database, &mut context, &project, &plan);
    tokio::pin!(reconciliation);

    real::timeout(Duration::from_secs(5), async {
        loop {
            if gate.started.load(Ordering::SeqCst) == 4 {
                return Ok(());
            }
            tokio::select! {
                result = &mut reconciliation => return Err(anyhow!("resource reconciliation finished before filling readiness slots: {result:#?}")),
                () = tokio::task::yield_now() => {}
            }
        }
    })
    .await??;
    assert_eq!(gate.preparation_started.load(Ordering::SeqCst), 0);
    assert_eq!(gate.maximum_active.load(Ordering::SeqCst), 4);

    gate.proceed.add_permits(1);
    gate.finish.add_permits(1);
    real::timeout(Duration::from_secs(5), async {
        while gate.preparation_started.load(Ordering::SeqCst) == 0 {
            tokio::select! {
                result = &mut reconciliation => return Err(anyhow!("resource reconciliation finished before later preparation: {result:#?}")),
                () = tokio::task::yield_now() => {}
            }
        }
        Ok(())
    })
    .await??;
    assert_eq!(gate.started.load(Ordering::SeqCst), 4);

    gate.preparation.add_permits(1);
    real::timeout(Duration::from_secs(5), async {
        while gate.started.load(Ordering::SeqCst) < tracks.len() {
            tokio::select! {
                result = &mut reconciliation => return Err(anyhow!("resource reconciliation finished before final readiness start: {result:#?}")),
                () = tokio::task::yield_now() => {}
            }
        }
        Ok(())
    })
    .await??;
    gate.proceed.add_permits(tracks.len() - 1);
    gate.finish.add_permits(tracks.len() - 1);
    real::timeout(Duration::from_secs(5), &mut reconciliation).await??;

    assert_eq!(cloned_hook_events(&allocation_events)?.len(), tracks.len());
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn resource_readiness_wave_recovers_after_cancellation_and_stays_db_free() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "env:\n  APP_URL: \"${url}\"\n",
    )?;
    let ready_tracks = ["8.0", "8.1"];
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    for track in ready_tracks {
        seed_fake_sql_artifact(&paths, "mysql", track)?;
    }
    for track in ready_tracks {
        let port = pv_fake::port()?;
        Database::open(&paths)?.assign_port(
            PortRequest::resource_port("mysql", track, "mysql", port, port, port),
            |candidate| candidate == port,
        )?;
    }
    let cancelled_gate = Arc::new(ReadinessWaveGate::new());
    let allocation_events = Arc::new(Mutex::new(Vec::new()));
    let cancelled_catalog = super::ManagedResourceRuntimeCatalog::with_adapter(
        super::ManagedResourceInstallOptions {
            manifest_url: resources::default_artifact_manifest_url().to_owned(),
            target_platform: resources::TargetPlatform::current()?,
        },
        GatedSqlRuntimeAdapter::new(Arc::clone(&cancelled_gate), Arc::clone(&allocation_events))?,
    );
    let plan = crate::project_env::ProjectResourcePlan {
        resources: vec![
            ProjectManagedResourceInput {
                resource_name: "unsupported".to_owned(),
                track: "1".to_owned(),
            },
            ProjectManagedResourceInput {
                resource_name: "mysql".to_owned(),
                track: ready_tracks[0].to_owned(),
            },
            ProjectManagedResourceInput {
                resource_name: "mysql".to_owned(),
                track: ready_tracks[1].to_owned(),
            },
        ],
        allocations: BTreeMap::new(),
    };
    let supervisor = ProcessSupervisor::new(paths.clone());
    let mut database = Database::open(&paths)?;
    {
        let mut context = super::ResourceTrackReconciliationContext {
            catalog: &cancelled_catalog,
            supervisor: &supervisor,
        };
        let reconciliation =
            super::reconcile_resource_tracks(&paths, &mut database, &mut context, &project, &plan);
        tokio::pin!(reconciliation);

        real::timeout(Duration::from_secs(5), async {
            loop {
                if cancelled_gate.started.load(Ordering::SeqCst) == ready_tracks.len() {
                    return Ok(());
                }
                tokio::select! {
                    result = &mut reconciliation => {
                        return Err(anyhow!("resource reconciliation finished before cancellation: {result:#?}"));
                    }
                    () = tokio::task::yield_now() => {}
                }
            }
        })
        .await??;
        cancelled_gate.proceed.add_permits(1);
        cancelled_gate.finish.add_permits(1);
        real::timeout(Duration::from_secs(5), async {
            loop {
                if cloned_hook_events(&allocation_events)?.len() == 1 {
                    return Ok(());
                }
                tokio::select! {
                    result = &mut reconciliation => {
                        return Err(anyhow!("resource reconciliation finished with a sibling pending: {result:#?}"));
                    }
                    () = tokio::task::yield_now() => {}
                }
            }
        }).await??;
    }
    let committed_events = cloned_hook_events(&allocation_events)?;
    assert_eq!(committed_events.len(), 1);
    let cancelled_runtime_states = database.runtime_observed_states()?;
    let mut cancelled_pids = BTreeMap::new();
    for track in ready_tracks {
        assert!(paths.resource_runtime_metadata("mysql", track).exists());
        assert_eq!(
            runtime_has_status_for_resource(
                &cancelled_runtime_states,
                "mysql",
                track,
                RuntimeObservedStatus::Running,
            ),
            committed_events.contains(&format!("allocation:{track}"))
        );
        let pid = resource_runtime_metadata_pid(&paths, "mysql", track)?;
        let adopted = supervisor
            .adopt_recorded(&paths.resource_runtime_metadata("mysql", track))?
            .ok_or_else(|| anyhow!("cancelled mysql {track} runtime was not live"))?;
        assert_eq!(u64::from(adopted.pid()), pid);
        cancelled_pids.insert(track, pid);
    }

    let gate = Arc::new(ReadinessWaveGate::new());
    let allocation_gate = Arc::new(Semaphore::new(0));
    let mut adapter =
        GatedSqlRuntimeAdapter::new(Arc::clone(&gate), Arc::clone(&allocation_events))?;
    adapter.allocation_gate = Some(Arc::clone(&allocation_gate));
    let catalog = super::ManagedResourceRuntimeCatalog::with_adapter(
        super::ManagedResourceInstallOptions {
            manifest_url: resources::default_artifact_manifest_url().to_owned(),
            target_platform: resources::TargetPlatform::current()?,
        },
        adapter,
    );
    let mut context = super::ResourceTrackReconciliationContext {
        catalog: &catalog,
        supervisor: &supervisor,
    };
    let result = {
        let reconciliation =
            super::reconcile_resource_tracks(&paths, &mut database, &mut context, &project, &plan);
        tokio::pin!(reconciliation);

        real::timeout(Duration::from_secs(5), async {
            loop {
                if gate.started.load(Ordering::SeqCst) == ready_tracks.len() {
                    return Ok(());
                }
                tokio::select! {
                    result = &mut reconciliation => {
                        return Err(anyhow!("resource reconciliation finished before the readiness wave: {result:#?}"));
                    }
                    () = tokio::task::yield_now() => {}
                }
            }
        })
        .await??;
        assert_eq!(gate.active.load(Ordering::SeqCst), 2);
        assert_eq!(gate.maximum_active.load(Ordering::SeqCst), 2);

        let mut lock_connection = rusqlite::Connection::open(paths.db())?;
        let write_lock =
            lock_connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        gate.proceed.add_permits(ready_tracks.len());
        real::timeout(Duration::from_secs(1), async {
            loop {
                if gate.ready_to_return.load(Ordering::SeqCst) == ready_tracks.len() {
                    return Ok(());
                }
                tokio::select! {
                    result = &mut reconciliation => {
                        return Err(anyhow!("resource reconciliation wrote while readiness was pending: {result:#?}"));
                    }
                    () = tokio::task::yield_now() => {}
                }
            }
        })
        .await??;
        assert_eq!(cloned_hook_events(&allocation_events)?, committed_events);

        drop(write_lock);
        gate.finish.add_permits(1);
        real::timeout(Duration::from_secs(5), async {
            loop {
                if cloned_hook_events(&allocation_events)?.len() == committed_events.len() + 1 {
                    return Ok(());
                }
                tokio::select! {
                    result = &mut reconciliation => return Err(anyhow!("resource allocation was not gated: {result:#?}")),
                    () = tokio::task::yield_now() => {}
                }
            }
        }).await??;
        assert_eq!(gate.active.load(Ordering::SeqCst), 1);
        gate.finish.add_permits(1);
        real::timeout(Duration::from_secs(1), async {
            loop {
                if gate.active.load(Ordering::SeqCst) == 0 {
                    return Ok(());
                }
                tokio::select! {
                    result = &mut reconciliation => return Err(anyhow!("resource allocation finished before release: {result:#?}")),
                    () = tokio::task::yield_now() => {}
                }
            }
        }).await.context("sibling readiness stopped during allocation")??;
        allocation_gate.add_permits(ready_tracks.len());
        real::timeout(Duration::from_secs(5), &mut reconciliation).await?
    };
    let runtime_states = database.runtime_observed_states()?;
    let mut allocation_events = cloned_hook_events(&allocation_events)?;

    for track in ready_tracks {
        assert_eq!(
            resource_runtime_metadata_pid(&paths, "mysql", track)?,
            cancelled_pids[track]
        );
    }
    assert!(matches!(
        result,
        Err(DaemonError::UnsupportedManagedResourceRuntime { resource })
            if resource == "unsupported"
    ));
    let mut expected_events = committed_events;
    expected_events.extend(["allocation:8.0".to_owned(), "allocation:8.1".to_owned()]);
    allocation_events.sort();
    expected_events.sort();
    assert_eq!(allocation_events, expected_events);
    for track in ready_tracks {
        assert_runtime_status_for_resource(
            &runtime_states,
            "mysql",
            track,
            RuntimeObservedStatus::Running,
        );
    }
    runtimes.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn redis_reconciliation_marks_prefix_allocation_ready_and_renders_env() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        redis_project_config(),
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_redis_fixture_artifact(&paths, REDIS_TRACK)?;
    seed_redis_runtime_port(&paths)?;

    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let snapshot = {
        let database = Database::open(&paths)?;

        (
            read_dotenv(&project)?,
            database.managed_resource_track("redis", REDIS_TRACK)?,
            database.resource_allocations(&project.id, "redis")?,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        )
    };

    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    runtimes.cleanup().await?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "redis_reconciliation_marks_prefix_allocation_ready_and_renders_env",
        snapshot,
    )?;

    Ok(())
}

#[tokio::test]
async fn redis_reconciliation_reuses_ready_prefix_allocation() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        redis_project_config(),
    )?;
    let mut database = Database::open(&paths)?;
    database.replace_project_managed_resources(
        &project.id,
        &[ProjectManagedResourceInput {
            resource_name: "redis".to_string(),
            track: REDIS_TRACK.to_string(),
        }],
    )?;
    database.record_managed_resource_track_env_context(
        "redis",
        REDIS_TRACK,
        &BTreeMap::from([
            ("host".to_string(), "127.0.0.1".to_string()),
            ("port".to_string(), "6379".to_string()),
            ("url".to_string(), "redis://127.0.0.1:6379/0".to_string()),
        ]),
    )?;
    database.replace_project_resource_allocations(
        &project.id,
        "redis",
        REDIS_TRACK,
        &[ResourceAllocationInput {
            allocation_name: "cache".to_string(),
            generated_name: "acme-test-cache-".to_string(),
        }],
    )?;
    let adapter = super::redis::RedisRuntimeAdapter::new();
    let context = super::ManagedResourceRuntimeContext {
        resource_name: "redis".to_string(),
        track: REDIS_TRACK.to_string(),
        artifact_path: paths
            .resources()
            .join("redis")
            .join(REDIS_TRACK)
            .join(format!("releases/{REDIS_ARTIFACT_VERSION}")),
        data_dir: paths.resource_data_dir("redis", REDIS_TRACK),
        ports: BTreeMap::from([("redis".to_string(), 6379)]),
        env: BTreeMap::new(),
        postgres_preload_libraries: Vec::new(),
    };
    let resource_env = BTreeMap::new();

    let desired_allocations = database.resource_allocations(&project.id, "redis")?;
    super::ManagedResourceRuntimeAdapter::reconcile_allocations(
        &adapter,
        &paths,
        &mut database,
        &context,
        &resource_env,
        &desired_allocations,
    )
    .await?;
    let first_snapshot = (
        database.resource_allocations(&project.id, "redis")?,
        database.project_env_context(&project.id)?,
    );

    let ready_allocations = database.resource_allocations(&project.id, "redis")?;
    super::ManagedResourceRuntimeAdapter::reconcile_allocations(
        &adapter,
        &paths,
        &mut database,
        &context,
        &resource_env,
        &ready_allocations,
    )
    .await?;
    let second_snapshot = (
        database.resource_allocations(&project.id, "redis")?,
        database.project_env_context(&project.id)?,
    );
    let [first_allocation] = first_snapshot.0.as_slice() else {
        bail!(
            "expected one Redis allocation after first reconciliation, got {:#?}",
            first_snapshot.0
        );
    };
    let [second_allocation] = second_snapshot.0.as_slice() else {
        bail!(
            "expected one Redis allocation after second reconciliation, got {:#?}",
            second_snapshot.0
        );
    };

    assert_eq!(first_allocation.status, ResourceAllocationStatus::Ready);
    assert_eq!(second_allocation.status, ResourceAllocationStatus::Ready);
    assert_eq!(
        first_allocation.generated_name, second_allocation.generated_name,
        "Redis prefix allocation should remain stable across reconciliations"
    );
    assert_eq!(
        first_allocation.env, second_allocation.env,
        "Redis allocation env should remain stable across reconciliations"
    );

    assert_with_normalized_runtime(
        tempdir.path(),
        "redis_reconciliation_reuses_ready_prefix_allocation",
        (first_snapshot, second_snapshot),
    )?;

    Ok(())
}

#[test]
fn redis_process_spec_disables_rdb_enables_aof_and_preserves_process_title() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let adapter = super::redis::RedisRuntimeAdapter::new();
    let context = super::ManagedResourceRuntimeContext {
        resource_name: "redis".to_string(),
        track: REDIS_TRACK.to_string(),
        artifact_path: tempdir.path().join("redis-artifact"),
        data_dir: paths.resource_data_dir("redis", REDIS_TRACK),
        ports: BTreeMap::from([("redis".to_string(), 6380)]),
        env: BTreeMap::new(),
        postgres_preload_libraries: Vec::new(),
    };

    let spec =
        super::ManagedResourceRuntimeAdapter::build_process_spec(&adapter, &paths, &context)?;

    assert!(
        !spec.arguments.iter().any(String::is_empty),
        "Redis process arguments must not contain empty argv tokens: {:#?}",
        spec.arguments
    );
    let config = state::fs::read_to_string(&spec.config_path)?;
    assert!(
        config.lines().any(|line| line == "save \"\""),
        "Redis config must disable RDB snapshots: {config}"
    );
    assert!(
        config.lines().any(|line| line == "appendonly yes"),
        "Redis config must enable AOF persistence: {config}"
    );
    assert!(
        config.lines().any(|line| line == "appendfsync everysec"),
        "Redis config must use the explicit AOF fsync policy: {config}"
    );
    assert!(
        config.lines().any(|line| line == "set-proc-title no"),
        "Redis config must preserve the original process command for PV ownership checks: {config}"
    );
    assert_with_normalized_runtime(
        tempdir.path(),
        "redis_process_spec_disables_rdb_enables_aof_and_preserves_process_title",
        (spec.arguments, config),
    )?;

    Ok(())
}

#[tokio::test]
async fn redis_port_reassignment_refreshes_ready_allocation_env() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        redis_project_config(),
    )?;
    let mut runtimes = ManagedResourceFixtureGuard::new(&paths)?;
    seed_redis_fixture_artifact(&paths, REDIS_TRACK)?;
    seed_redis_runtime_port(&paths)?;

    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let (prefix, initial_port) = {
        let database = Database::open(&paths)?;
        let track = database.managed_resource_track("redis", REDIS_TRACK)?;
        let allocations = database.resource_allocations(&project.id, "redis")?;
        let Some(allocation) = allocations.first() else {
            bail!("Redis reconciliation did not record an allocation");
        };

        (
            allocation.generated_name.clone(),
            required_env_value(&track.env, "port")?,
        )
    };
    stop_recorded_redis_runtime(&paths).await?;
    let redis_port_guard = bind_loopback_port_when_available(initial_port.parse()?).await?;

    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    let snapshot = {
        let database = Database::open(&paths)?;
        let track = database.managed_resource_track("redis", REDIS_TRACK)?;
        let current_port = required_env_value(&track.env, "port")?;
        let allocations = database.resource_allocations(&project.id, "redis")?;
        let Some(allocation) = allocations.first() else {
            bail!("Redis reconciliation did not preserve an allocation");
        };
        let dotenv = read_dotenv(&project)?;

        assert_ne!(
            initial_port, current_port,
            "test setup should force Redis onto a new port"
        );
        assert_eq!(allocation.status, ResourceAllocationStatus::Ready);
        assert_eq!(allocation.generated_name, prefix);
        assert_eq!(required_env_value(&allocation.env, "prefix")?, prefix);
        assert_eq!(required_env_value(&allocation.env, "port")?, current_port);
        assert_eq!(
            required_env_value(&allocation.env, "url")?,
            format!("redis://127.0.0.1:{current_port}/0")
        );
        assert!(dotenv.contains(&format!("REDIS_PORT={current_port}")));
        assert!(dotenv.contains(&format!("CACHE_REDIS_PORT={current_port}")));
        assert!(dotenv.contains(&format!(
            "CACHE_REDIS_URL=redis://127.0.0.1:{current_port}/0"
        )));

        (
            dotenv,
            track,
            allocations,
            database.assigned_ports()?,
            database.runtime_observed_states()?,
        )
    };

    drop(redis_port_guard);
    write_project_config(
        &project,
        r#"env:
  APP_URL: "${url}"
"#,
    )?;
    crate::project_env::reconcile_project_env(&paths, &project.id).await?;
    runtimes.cleanup().await?;

    assert_with_normalized_runtime(
        tempdir.path(),
        "redis_port_reassignment_refreshes_ready_allocation_env",
        snapshot,
    )?;

    Ok(())
}

async fn reconcile_project_env_with_fake_runtime_catalog(
    paths: &PvPaths,
    project_id: &str,
) -> Result<()> {
    reconcile_project_env_with_fake_runtime_catalog_and_manifest_url(
        paths,
        project_id,
        resources::default_artifact_manifest_url(),
    )
    .await
}

async fn reconcile_project_env_with_fake_runtime_catalog_and_manifest_url(
    paths: &PvPaths,
    project_id: &str,
    manifest_url: &str,
) -> Result<()> {
    let catalog = super::fake_runtime_catalog(manifest_url)?;

    crate::project_env::reconcile_project_env_with_catalog(paths, project_id, &catalog).await?;

    Ok(())
}

async fn reconcile_project_env_with_rustfs_runtime_catalog(
    paths: &PvPaths,
    project_id: &str,
) -> Result<()> {
    reconcile_project_env_with_rustfs_runtime_catalog_and_manifest_url(
        paths,
        project_id,
        resources::default_artifact_manifest_url(),
    )
    .await
}

async fn reconcile_project_env_with_rustfs_runtime_catalog_and_manifest_url(
    paths: &PvPaths,
    project_id: &str,
    manifest_url: &str,
) -> Result<()> {
    let catalog = super::rustfs_runtime_catalog(manifest_url)?;

    crate::project_env::reconcile_project_env_with_catalog(paths, project_id, &catalog).await?;

    Ok(())
}

async fn reconcile_project_env_with_unready_fake_runtime_catalog(
    paths: &PvPaths,
    project_id: &str,
) -> Result<(), DaemonError> {
    let catalog = super::fake_unready_runtime_catalog(resources::default_artifact_manifest_url())?;
    clock::install_fake_for_test().advance_when_waiting_in_background(&RESOURCE_READINESS_TIMEOUT);

    crate::project_env::reconcile_project_env_with_catalog(paths, project_id, &catalog).await?;

    Ok(())
}

async fn reconcile_project_env_with_fast_exit_fake_runtime_catalog(
    paths: &PvPaths,
    project_id: &str,
) -> Result<()> {
    let catalog = super::ManagedResourceRuntimeCatalog::with_adapter(
        super::ManagedResourceInstallOptions {
            manifest_url: resources::default_artifact_manifest_url().to_string(),
            target_platform: resources::TargetPlatform::current()?,
        },
        super::fake::FakeMailpitRuntimeAdapter::new()?,
    );

    crate::project_env::reconcile_project_env_with_catalog(paths, project_id, &catalog).await?;

    Ok(())
}

async fn reconcile_project_env_with_unready_postgres_runtime_catalog(
    paths: &PvPaths,
    project_id: &str,
) -> Result<()> {
    let catalog = super::postgres_runtime_catalog(resources::default_artifact_manifest_url())?;
    clock::install_fake_for_test().advance_when_waiting_in_background(&RESOURCE_READINESS_TIMEOUT);

    crate::project_env::reconcile_project_env_with_catalog(paths, project_id, &catalog).await?;

    Ok(())
}

fn link_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
    primary_hostname: &str,
    config_source: &str,
) -> Result<ProjectRecord> {
    let config_path = project_path.join("pv.yml");

    state::fs::write_sensitive_file(&config_path, config_source)?;

    let mut database = Database::open(paths)?;
    let result = database.link_project(LinkProjectInput {
        path: project_path.to_path_buf(),
        original_path: project_path.to_path_buf(),
        primary_hostname: primary_hostname.to_string(),
        config_path,
        desired_php_track: None,
    })?;

    Ok(result.project)
}

fn link_project_with_rustfs_bucket_env(
    paths: &PvPaths,
    project_path: &Utf8Path,
) -> Result<ProjectRecord> {
    link_project(
        paths,
        project_path,
        "acme.test",
        r#"rustfs:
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
"#,
    )
}

fn link_project_with_postgres_database_env(
    paths: &PvPaths,
    project_path: &Utf8Path,
) -> Result<ProjectRecord> {
    link_project_with_postgres_track(paths, project_path, "acme.test", POSTGRES_TRACK)
}

fn link_project_with_postgres_track(
    paths: &PvPaths,
    project_path: &Utf8Path,
    primary_hostname: &str,
    track: &str,
) -> Result<ProjectRecord> {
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

    link_project(paths, project_path, primary_hostname, &config)
}

fn write_project_config(project: &ProjectRecord, config_source: &str) -> Result<()> {
    state::fs::write_sensitive_file(&project.config_path, config_source)?;

    Ok(())
}

fn write_expiring_project_certificate(
    paths: &PvPaths,
    project: &ProjectRecord,
    local_ca: &platform::GeneratedLocalCa,
) -> Result<()> {
    let ca_key_pair = KeyPair::from_pem(&local_ca.private_key_pem)?;
    let issuer = Issuer::from_ca_cert_pem(&local_ca.certificate_pem, ca_key_pair)?;
    let primary_hostname = project
        .primary_hostname
        .as_deref()
        .ok_or_else(|| anyhow!("expected Project `{}` to have a hostname", project.slug))?;
    let mut params = CertificateParams::new(vec![primary_hostname.to_string()])?;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - CertificateDuration::days(1);
    params.not_after = now + CertificateDuration::days(7);
    params
        .distinguished_name
        .push(DnType::CommonName, primary_hostname);
    params.use_authority_key_identifier_extension = true;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let certificate = params.signed_by(&key_pair, &issuer)?;

    state::fs::write_sensitive_file(
        &paths.project_tls_certificate(&project.id),
        &format!("{}{}", certificate.pem(), local_ca.certificate_pem),
    )?;
    state::fs::write_sensitive_file(
        &paths.project_tls_private_key(&project.id),
        &key_pair.serialize_pem(),
    )?;

    Ok(())
}

fn read_dotenv(project: &ProjectRecord) -> Result<String> {
    state::fs::read_to_string(&project.path.join(".env")).map_err(Into::into)
}

fn read_optional_dotenv(project: &ProjectRecord) -> Result<Option<String>> {
    match state::fs::read_to_string(&project.path.join(".env")) {
        Ok(content) => Ok(Some(content)),
        Err(StateError::Filesystem { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn reserve_rustfs_ports(paths: &PvPaths, api_port: u16, console_port: u16) -> Result<()> {
    let mut database = Database::open(paths)?;

    reserve_rustfs_port(&mut database, "api", api_port)?;
    reserve_rustfs_port(&mut database, "console", console_port)?;

    Ok(())
}

fn reserve_available_rustfs_ports(paths: &PvPaths) -> Result<[u16; 2]> {
    let [api_port, console_port] = pv_fake::ports()?;
    reserve_rustfs_ports(paths, api_port, console_port)?;

    Ok([api_port, console_port])
}

fn reserve_rustfs_port(database: &mut Database, port_name: &str, port: u16) -> Result<()> {
    database.assign_port(
        PortRequest::resource_port("rustfs", RUSTFS_TRACK, port_name, port, port, port),
        loopback_tcp_port_available,
    )?;

    Ok(())
}

fn reserve_postgres_port(paths: &PvPaths) -> Result<u16> {
    let port = pv_fake::port()?;
    reserve_postgres_track_port(paths, POSTGRES_TRACK, port)?;

    Ok(port)
}

fn reserve_postgres_track_port(paths: &PvPaths, track: &str, port: u16) -> Result<()> {
    let mut database = Database::open(paths)?;
    database.assign_port(
        PortRequest::resource_port("postgres", track, "postgres", port, port, port),
        loopback_tcp_port_available,
    )?;

    Ok(())
}

/// A client signed in as the admin PV generated for the Postgres track.
async fn connect_postgres_admin(paths: &PvPaths, port: u16) -> Result<PgPool> {
    let env = Database::open(paths)?
        .managed_resource_track("postgres", POSTGRES_TRACK)?
        .env;
    let admin = super::sql::SqlAdminContext {
        host: "127.0.0.1".to_owned(),
        port,
        username: env.get("username").cloned().unwrap_or_default(),
        password: env.get("password").cloned().unwrap_or_default(),
    };

    Ok(PgPool::connect_with(super::sql::postgres_options(&admin)).await?)
}

async fn bind_loopback_ports_when_available(ports: [u16; 2]) -> Result<[TcpListener; 2]> {
    let deadline = real::now() + Duration::from_secs(3);

    loop {
        match bind_loopback_ports(ports) {
            Ok(listeners) => return Ok(listeners),
            Err(error) if real::now() >= deadline => {
                bail!("timed out waiting for RustFS ports to become available: {error}");
            }
            Err(_error) => {
                clock::poll(Duration::from_millis(10)).await;
            }
        }
    }
}

async fn bind_loopback_port_when_available(port: u16) -> Result<TcpListener> {
    let deadline = real::now() + Duration::from_secs(3);

    loop {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return Ok(listener),
            Err(error) if real::now() >= deadline => {
                bail!("timed out waiting for Redis port {port} to become available: {error}");
            }
            Err(_error) => {
                clock::poll(Duration::from_millis(10)).await;
            }
        }
    }
}

fn bind_loopback_ports(ports: [u16; 2]) -> std::io::Result<[TcpListener; 2]> {
    let api_listener = TcpListener::bind(("127.0.0.1", ports[0]))?;
    let console_listener = TcpListener::bind(("127.0.0.1", ports[1]))?;

    Ok([api_listener, console_listener])
}

/// An S3 client signed with the keys PV recorded for the RustFS track.
fn rustfs_client(paths: &PvPaths) -> Result<aws_sdk_s3::Client> {
    let track = Database::open(paths)?.managed_resource_track("rustfs", RUSTFS_TRACK)?;

    Ok(super::rustfs::s3_client(&track.env)?)
}

/// Removes a bucket and its probe behind PV's back.
async fn delete_rustfs_bucket(paths: &PvPaths, bucket: &str) -> Result<()> {
    let client = rustfs_client(paths)?;
    client
        .delete_object()
        .bucket(bucket)
        .key(super::rustfs::PROBE_OBJECT)
        .send()
        .await?;
    client.delete_bucket().bucket(bucket).send().await?;

    Ok(())
}

async fn stop_recorded_rustfs_runtime(paths: &PvPaths) -> Result<()> {
    if let Some(process) = ProcessSupervisor::new(paths.clone())
        .adopt_recorded(&paths.resource_runtime_metadata("rustfs", RUSTFS_TRACK))?
    {
        process.stop(Duration::from_secs(1)).await?;
    }

    Ok(())
}

async fn stop_recorded_redis_runtime(paths: &PvPaths) -> Result<()> {
    if let Some(process) = ProcessSupervisor::new(paths.clone())
        .adopt_recorded(&paths.resource_runtime_metadata("redis", REDIS_TRACK))?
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

async fn read_optional_rustfs_probe(paths: &PvPaths, bucket: &str) -> Result<Option<String>> {
    let probe = rustfs_client(paths)?
        .get_object()
        .bucket(bucket)
        .key(super::rustfs::PROBE_OBJECT)
        .send()
        .await;
    match probe {
        Ok(output) => Ok(Some(String::from_utf8(
            output.body.collect().await?.to_vec(),
        )?)),
        Err(error) if matches!(error.code(), Some("NoSuchKey" | "NoSuchBucket")) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn redis_project_config() -> &'static str {
    r#"redis:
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
"#
}

fn rustfs_runtime_credential_snapshot(
    paths: &PvPaths,
    _project_id: &str,
) -> Result<RustfsRuntimeCredentialSnapshot> {
    let database = Database::open(paths)?;
    let track = database.managed_resource_track("rustfs", RUSTFS_TRACK)?;
    let runtime_metadata_source =
        state::fs::read_to_string(&paths.resource_runtime_metadata("rustfs", RUSTFS_TRACK))?;
    let recorded_access_key = required_env_value(&track.env, "access_key")?;
    let recorded_secret_key = required_env_value(&track.env, "secret_key")?;
    assert!(
        !runtime_metadata_source.contains(&recorded_access_key),
        "raw RustFS runtime metadata should not contain the access key"
    );
    assert!(
        !runtime_metadata_source.contains(&recorded_secret_key),
        "raw RustFS runtime metadata should not contain the secret key"
    );
    let runtime_metadata = serde_json::from_str(&runtime_metadata_source)?;

    Ok(RustfsRuntimeCredentialSnapshot {
        recorded_access_key,
        recorded_secret_key,
        runtime_metadata,
    })
}

fn required_env_value(env: &BTreeMap<String, String>, key: &str) -> Result<String> {
    let Some(value) = env.get(key).filter(|value| !value.is_empty()) else {
        bail!("missing env value `{key}`");
    };

    Ok(value.clone())
}

fn assert_runtime_metadata_omits_credentials(
    snapshot: &RustfsRuntimeCredentialSnapshot,
) -> Result<()> {
    let runtime_metadata = format!("{:#?}", snapshot.runtime_metadata);

    assert!(
        !runtime_metadata.contains(&snapshot.recorded_access_key),
        "RustFS runtime metadata should not contain the access key"
    );
    assert!(
        !runtime_metadata.contains(&snapshot.recorded_secret_key),
        "RustFS runtime metadata should not contain the secret key"
    );

    Ok(())
}

fn assert_rustfs_runtime_uses_supported_arguments(snapshot: &RustfsRuntimeCredentialSnapshot) {
    assert_eq!(
        snapshot
            .runtime_metadata
            .arguments
            .first()
            .map(String::as_str),
        Some("--address"),
        "RustFS should receive flags directly without an unsupported subcommand"
    );
    assert!(
        !snapshot
            .runtime_metadata
            .arguments
            .iter()
            .any(|argument| argument == "server"),
        "RustFS should not receive the unsupported `server` subcommand"
    );
}

fn seed_fake_mailpit_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_fake_mailpit_artifact_with(
        paths,
        track,
        Persona::PvFakeMailpit,
        FakeSettings::default(),
    )
}

fn seed_mailpit_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    let release_path = paths
        .resources()
        .join("mailpit")
        .join(track)
        .join(format!("releases/{FAKE_MAILPIT_ARTIFACT_VERSION}"));

    pv_fake::install(&release_path.join("bin/mailpit"), Persona::Mailpit)?;
    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "mailpit",
        track,
        FAKE_MAILPIT_ARTIFACT_VERSION,
        &release_path,
    )?;

    Ok(())
}

fn record_desired_setup_tracks(database: &mut Database, tracks: &[(&str, &str)]) -> Result<()> {
    for (resource_name, track) in tracks {
        database.record_managed_resource_track_desired(
            resource_name,
            track,
            state::ManagedResourceDesiredState::Installed,
        )?;
    }

    Ok(())
}

fn setup_default_tracks() -> Vec<(&'static str, &'static str)> {
    SETUP_DEFAULT_FIXTURES
        .iter()
        .map(|fixture| (fixture.resource_name, fixture.track))
        .collect()
}

fn find_managed_resource_track<'records>(
    tracks: &'records [state::ManagedResourceTrackRecord],
    resource_name: &str,
    track: &str,
) -> Result<&'records state::ManagedResourceTrackRecord> {
    tracks
        .iter()
        .find(|record| record.resource_name == resource_name && record.track == track)
        .ok_or_else(|| anyhow::anyhow!("missing Managed Resource track {resource_name} {track}"))
}

fn setup_default_fixture(resource_name: &str) -> Result<SetupDefaultFixture> {
    SETUP_DEFAULT_FIXTURES
        .iter()
        .copied()
        .find(|fixture| fixture.resource_name == resource_name)
        .ok_or_else(|| anyhow::anyhow!("missing setup default fixture {resource_name}"))
}

fn seed_setup_default_cached_fixture(
    paths: &PvPaths,
    tempdir: &Utf8Path,
    fixtures: &[SetupDefaultFixture],
) -> Result<()> {
    pv_fake::install_monitor(paths)?;
    let mut cached_fixtures = Vec::new();

    for fixture in fixtures {
        let archive_path = tempdir.join(fixture.archive_file_name);

        create_setup_default_archive(tempdir, &archive_path, fixture)?;
        let sha256 = sha256_file(&archive_path)?;
        let cache_path = paths
            .downloads()
            .join(format!("{sha256}-{}", fixture.archive_file_name));

        copy_file(&archive_path, &cache_path)?;
        cached_fixtures.push(CachedSetupDefaultFixture {
            fixture: *fixture,
            sha256,
            size: file_size(&cache_path)?,
        });
    }

    let manifest = setup_default_manifest(&cached_fixtures);

    state::fs::write_sensitive_file(&paths.downloads().join("manifest.json"), &manifest)?;

    Ok(())
}

fn remote_setup_default_fixtures(
    tempdir: &Utf8Path,
    fixtures: &[SetupDefaultFixture],
) -> Result<(String, BTreeMap<String, Vec<u8>>)> {
    let mut manifest_fixtures = Vec::new();
    let mut archives = BTreeMap::new();

    for fixture in fixtures {
        let archive_path = tempdir.join(format!("remote-{}", fixture.archive_file_name));
        create_setup_default_archive(tempdir, &archive_path, fixture)?;
        let bytes = read_fixture_bytes(&archive_path)?;
        let sha256 = sha256_file(&archive_path)?;
        manifest_fixtures.push(CachedSetupDefaultFixture {
            fixture: *fixture,
            sha256,
            size: u64::try_from(bytes.len())?,
        });
        archives.insert(
            format!(
                "https://artifacts.example.test/{}",
                fixture.archive_file_name
            ),
            bytes,
        );
    }

    Ok((setup_default_manifest(&manifest_fixtures), archives))
}

#[derive(Clone, Debug)]
struct CachedSetupDefaultFixture {
    fixture: SetupDefaultFixture,
    sha256: String,
    size: u64,
}

fn create_setup_default_archive(
    tempdir: &Utf8Path,
    archive_path: &Utf8Path,
    fixture: &SetupDefaultFixture,
) -> Result<()> {
    let archive_parent = tempdir.join(format!("{}-setup-default-archive", fixture.resource_name));
    let root_name = format!("{}-{}", fixture.resource_name, fixture.artifact_version);
    let root = archive_parent.join(&root_name);
    let executable = root.join(fixture.executable_relative_path);

    state::fs::write_sensitive_file(&executable, setup_default_executable())?;
    set_executable(&executable)?;
    for (relative_path, content) in fixture.support_files {
        state::fs::write_sensitive_file(&root.join(relative_path), content)?;
    }
    if fixture.resource_name == "postgres" {
        write_postgres_support_files(&root)?;
    }

    create_archive(&archive_parent, archive_path, &root_name)
}

fn setup_default_manifest(fixtures: &[CachedSetupDefaultFixture]) -> String {
    let resources = fixtures
        .iter()
        .map(setup_default_manifest_resource)
        .collect::<Vec<_>>()
        .join(",\n");

    format!(
        r#"{{
  "schema_version": 1,
  "minimum_pv_version": "0.1.0",
  "resources": [
{resources}
  ]
}}
"#
    )
}

fn setup_default_manifest_resource(cached: &CachedSetupDefaultFixture) -> String {
    let fixture = cached.fixture;

    format!(
        r#"    {{
      "name": "{resource_name}",
      "default_track": "{track}",
      "tracks": [
        {{
          "name": "{track}",
          "artifacts": [
            {{
              "artifact_version": "{artifact_version}",
              "upstream_version": "{track}",
              "pv_build_revision": "1",
              "platform": "any",
              "url": "https://artifacts.example.test/{archive_file_name}",
              "sha256": "{sha256}",
              "size": {size},
              "published_at": "2026-06-08T00:00:00Z"
            }}
          ]
        }}
      ]
    }}"#,
        resource_name = fixture.resource_name,
        track = fixture.track,
        artifact_version = fixture.artifact_version,
        archive_file_name = fixture.archive_file_name,
        sha256 = cached.sha256,
        size = cached.size,
    )
}

fn setup_default_executable() -> &'static str {
    "#!/bin/sh\nexit 0\n"
}

/// Installs a fake as the `bin/pv-fake-mailpit` that PV's fake Mailpit adapter starts.
fn seed_fake_mailpit_artifact_with(
    paths: &PvPaths,
    track: &str,
    persona: Persona,
    settings: FakeSettings,
) -> Result<()> {
    let release_path = paths
        .resources()
        .join("mailpit")
        .join(track)
        .join(format!("releases/{FAKE_MAILPIT_ARTIFACT_VERSION}"));

    pv_fake::install_with_settings(&release_path.join("bin/pv-fake-mailpit"), persona, settings)?;
    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "mailpit",
        track,
        FAKE_MAILPIT_ARTIFACT_VERSION,
        &release_path,
    )?;

    Ok(())
}

/// A runtime that stays alive and never serves its dashboard.
fn seed_unready_fake_mailpit_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_fake_mailpit_artifact_with(paths, track, Persona::LongRunning, FakeSettings::default())
}

/// A runtime that exits right after answering its readiness check.
fn seed_fast_exit_fake_mailpit_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_fake_mailpit_artifact_with(
        paths,
        track,
        Persona::PvFakeMailpit,
        FakeSettings {
            exit_after_first_http_response: true,
            ..FakeSettings::default()
        },
    )
}

fn seed_mailpit_runtime_ports(paths: &PvPaths, track: &str) -> Result<[u16; 2]> {
    Ok([
        seed_mailpit_runtime_port(paths, track, "smtp")?,
        seed_mailpit_runtime_port(paths, track, "dashboard")?,
    ])
}

fn seed_mailpit_runtime_port(paths: &PvPaths, track: &str, port_name: &str) -> Result<u16> {
    let port = pv_fake::port()?;
    let mut database = Database::open(paths)?;
    database.assign_port(
        PortRequest::resource_port("mailpit", track, port_name, port, port, port),
        |candidate| candidate == port,
    )?;

    Ok(port)
}

fn seed_fake_sql_artifact(paths: &PvPaths, resource: &str, track: &str) -> Result<()> {
    let release_path = paths
        .resources()
        .join(resource)
        .join(track)
        .join(format!("releases/{FAKE_SQL_ARTIFACT_VERSION}"));
    let executable = release_path.join("bin/pv-fake-sql");

    pv_fake::install(&executable, Persona::LongRunning)?;
    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        resource,
        track,
        FAKE_SQL_ARTIFACT_VERSION,
        &release_path,
    )?;

    Ok(())
}

fn seed_postgres_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_postgres_fixture_artifact_with(paths, track, Persona::Postgres)
}

/// A Postgres that stays alive without ever listening.
fn seed_unready_postgres_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_postgres_fixture_artifact_with(paths, track, Persona::LongRunning)
}

fn seed_postgres_fixture_artifact_with(
    paths: &PvPaths,
    track: &str,
    postgres: Persona,
) -> Result<()> {
    let artifact_version = format!("{track}.0-pv1");
    let release_path = paths
        .resources()
        .join("postgres")
        .join(track)
        .join(format!("releases/{artifact_version}"));

    write_postgres_fixture_binaries_with(&release_path, postgres)?;
    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "postgres",
        track,
        &artifact_version,
        &release_path,
    )?;

    Ok(())
}

fn seed_postgres_fixture_artifact_for_track(paths: &PvPaths, track: &str) -> Result<()> {
    seed_postgres_fixture_artifact_with(paths, track, Persona::Postgres)
}

fn seed_postgres_preload_modules(
    paths: &PvPaths,
    track: &str,
    libraries: &[PostgresPreloadLibrary],
) -> Result<()> {
    let suffix = TargetPlatform::current()?.shared_library_suffix();
    let release_path = paths
        .resources()
        .join("postgres")
        .join(track)
        .join(format!("releases/{track}.0-pv1"));

    for library in libraries {
        state::fs::write_sensitive_file(
            &release_path.join(format!("lib/postgresql/{}{suffix}", library.as_str())),
            "fixture shared library",
        )?;
    }

    Ok(())
}

fn postgres_runtime_config(paths: &PvPaths, track: &str) -> Result<String> {
    Ok(state::fs::read_to_string(
        &paths.resource_runtime_config("postgres", track),
    )?)
}

fn postgres_runtime_arguments(paths: &PvPaths, track: &str) -> Result<Vec<String>> {
    let metadata = state::fs::read_to_string(&paths.resource_runtime_metadata("postgres", track))?;
    let metadata: serde_json::Value = serde_json::from_str(&metadata)?;
    Ok(serde_json::from_value(metadata["arguments"].clone())?)
}

fn resource_runtime_metadata_pid(paths: &PvPaths, resource_name: &str, track: &str) -> Result<u64> {
    let metadata =
        state::fs::read_to_string(&paths.resource_runtime_metadata(resource_name, track))?;
    let metadata: serde_json::Value = serde_json::from_str(&metadata)?;

    metadata["pid"]
        .as_u64()
        .ok_or_else(|| anyhow!("runtime metadata is missing numeric pid"))
}

fn seed_redis_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    let release_path = paths
        .resources()
        .join("redis")
        .join(track)
        .join(format!("releases/{REDIS_ARTIFACT_VERSION}"));
    pv_fake::install(&release_path.join("bin/redis-server"), Persona::RedisServer)?;
    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "redis",
        track,
        REDIS_ARTIFACT_VERSION,
        &release_path,
    )?;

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
    let release_path = paths
        .resources()
        .join("rustfs")
        .join(track)
        .join(format!("releases/{RUSTFS_ARTIFACT_VERSION}"));

    pv_fake::install_with_settings(&release_path.join("bin/rustfs"), Persona::Rustfs, settings)?;
    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "rustfs",
        track,
        RUSTFS_ARTIFACT_VERSION,
        &release_path,
    )?;

    Ok(())
}

fn seed_redis_runtime_port(paths: &PvPaths) -> Result<u16> {
    let port = pv_fake::port()?;
    let mut database = Database::open(paths)?;
    database.assign_port(
        PortRequest::resource_port("redis", REDIS_TRACK, "redis", port, port, port),
        |candidate| candidate == port,
    )?;

    Ok(port)
}

fn create_archive(
    archive_parent: &Utf8Path,
    archive_path: &Utf8Path,
    root_name: &str,
) -> Result<()> {
    run_fixture_command(
        "/usr/bin/tar",
        &[
            "--use-compress-program",
            "gzip -1",
            "-cf",
            archive_path.as_str(),
            "-C",
            archive_parent.as_str(),
            root_name,
        ],
    )?;

    Ok(())
}

fn write_postgres_fixture_binaries_with(release_path: &Utf8Path, postgres: Persona) -> Result<()> {
    install_postgres_fakes(release_path, postgres)?;
    write_postgres_support_files(release_path)
}

/// The fakes and their scenario files, which an archive carries and PV extracts together.
fn install_postgres_fakes(release_path: &Utf8Path, postgres: Persona) -> Result<()> {
    pv_fake::install(&release_path.join("bin/initdb"), Persona::Initdb)?;
    pv_fake::install(&release_path.join("bin/postgres"), postgres)?;

    Ok(())
}

fn write_postgres_support_files(release_path: &Utf8Path) -> Result<()> {
    state::fs::write_sensitive_file(&release_path.join("share/postgres.bki"), "postgres catalog")?;
    let target_platform = TargetPlatform::current()?;
    for library in target_platform.openssl_library_names() {
        state::fs::write_sensitive_file(
            &release_path.join("lib").join(library),
            "postgres pv2 support file",
        )?;
    }
    for library in ["pg_trgm", "pgcrypto", "sslinfo"] {
        for relative_path in [
            format!(
                "lib/postgresql/{library}{}",
                target_platform.shared_library_suffix()
            ),
            format!("share/extension/{library}.control"),
        ] {
            state::fs::write_sensitive_file(
                &release_path.join(relative_path),
                "postgres pv2 support file",
            )?;
        }
    }

    Ok(())
}

#[derive(Clone, Debug)]
struct AsyncSqlHookRuntimeAdapter {
    artifact_adapter: RuntimeArtifactAdapter,
    hook_events: Arc<Mutex<Vec<String>>>,
    failing_allocation: Option<String>,
}

impl AsyncSqlHookRuntimeAdapter {
    fn new(hook_events: Arc<Mutex<Vec<String>>>) -> Result<Self> {
        Ok(Self {
            artifact_adapter: RuntimeArtifactAdapter::new(
                ResourceName::new("mysql")?,
                "bin/pv-fake-sql",
            ),
            hook_events,
            failing_allocation: None,
        })
    }

    fn failing_allocation(
        hook_events: Arc<Mutex<Vec<String>>>,
        allocation_name: &str,
    ) -> Result<Self> {
        let mut adapter = Self::new(hook_events)?;
        adapter.failing_allocation = Some(allocation_name.to_owned());

        Ok(adapter)
    }
}

impl super::ManagedResourceRuntimeAdapter for AsyncSqlHookRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        "mysql"
    }

    fn artifact_adapter(&self) -> Result<RuntimeArtifactAdapter, crate::DaemonError> {
        Ok(self.artifact_adapter.clone())
    }

    fn port_specs(&self) -> &'static [super::ManagedResourcePortSpec] {
        &[super::ManagedResourcePortSpec {
            name: "mysql",
            preferred_port: 3306,
        }]
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &super::ManagedResourceRuntimeContext,
    ) -> Result<crate::ProcessSpec, crate::DaemonError> {
        let config_path = paths.resource_runtime_config(&context.resource_name, &context.track);
        let track_env_persisted = Database::open(paths)?
            .managed_resource_track(&context.resource_name, &context.track)?
            .env
            .contains_key("host");
        let event = if track_env_persisted {
            "build_process_spec:persisted_env"
        } else {
            "build_process_spec:missing_env"
        };

        push_hook_event(&self.hook_events, event)?;
        state::fs::write_sensitive_file(&config_path, "{}")?;

        Ok(crate::ProcessSpec {
            name: format!("{}-{}", context.resource_name, context.track),
            command: self
                .artifact_adapter
                .executable_path(&context.artifact_path),
            arguments: Vec::new(),
            private_environment: BTreeMap::new(),
            config_path,
            config_fingerprint: None,
            log_path: paths.resource_log(&context.resource_name, &context.track),
            metadata_path: paths.resource_runtime_metadata(&context.resource_name, &context.track),
            resource_name: context.resource_name.clone(),
            track: context.track.clone(),
        })
    }

    fn readiness(
        &self,
        _context: &super::ManagedResourceRuntimeContext,
    ) -> Result<super::ManagedResourceReadiness, crate::DaemonError> {
        let hook_events = Arc::clone(&self.hook_events);

        Ok(super::ManagedResourceReadiness::async_check(
            "sql:mysql:admin",
            move || {
                let hook_events = Arc::clone(&hook_events);

                Box::pin(async move {
                    push_hook_event(&hook_events, "readiness")?;

                    Ok(())
                })
            },
        ))
    }

    fn resource_env(
        &self,
        context: &super::ManagedResourceRuntimeContext,
    ) -> Result<EnvContextValues, crate::DaemonError> {
        Ok(BTreeMap::from([
            ("host".to_string(), "127.0.0.1".to_string()),
            ("port".to_string(), required_sql_port(context)?.to_string()),
        ]))
    }

    fn reconcile_allocations<'a>(
        &'a self,
        _paths: &'a PvPaths,
        database: &'a mut Database,
        context: &'a super::ManagedResourceRuntimeContext,
        _resource_env: &'a EnvContextValues,
        allocations: &'a [ResourceAllocationRecord],
    ) -> super::ManagedResourceAllocationFuture<'a> {
        let hook_events = Arc::clone(&self.hook_events);

        Box::pin(async move {
            push_hook_event(&hook_events, "allocation")?;
            let port = required_sql_port(context)?;

            for allocation in allocations {
                if self.failing_allocation.as_deref() == Some(allocation.allocation_name.as_str()) {
                    return Err(crate::DaemonError::UnexpectedProtocolResponse {
                        reason: format!(
                            "fixture rejected allocation `{}`",
                            allocation.allocation_name
                        ),
                    });
                }
                database.mark_resource_allocation_ready(
                    &allocation.project_id,
                    &allocation.resource_name,
                    &allocation.track,
                    &allocation.allocation_name,
                    &BTreeMap::from([
                        ("database".to_string(), allocation.generated_name.clone()),
                        ("host".to_string(), "127.0.0.1".to_string()),
                        ("password".to_string(), "secret".to_string()),
                        ("port".to_string(), port.to_string()),
                        (
                            "url".to_string(),
                            format!(
                                "mysql://root:secret@127.0.0.1:{port}/{}",
                                allocation.generated_name
                            ),
                        ),
                        ("username".to_string(), "root".to_string()),
                    ]),
                )?;
            }

            Ok(())
        })
    }
}

struct ReadinessWaveGate {
    started: AtomicUsize,
    active: AtomicUsize,
    maximum_active: AtomicUsize,
    ready_to_return: AtomicUsize,
    proceed: Arc<Semaphore>,
    finish: Arc<Semaphore>,
    preparation_track: Option<String>,
    preparation_started: AtomicUsize,
    preparation: Arc<Semaphore>,
    readiness_error: Option<String>,
}

impl ReadinessWaveGate {
    fn new() -> Self {
        Self {
            started: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            maximum_active: AtomicUsize::new(0),
            ready_to_return: AtomicUsize::new(0),
            proceed: Arc::new(Semaphore::new(0)),
            finish: Arc::new(Semaphore::new(0)),
            preparation_track: None,
            preparation_started: AtomicUsize::new(0),
            preparation: Arc::new(Semaphore::new(0)),
            readiness_error: None,
        }
    }

    fn with_gated_preparation(track: &str) -> Self {
        Self {
            preparation_track: Some(track.to_owned()),
            ..Self::new()
        }
    }
}

#[derive(Clone)]
struct GatedSqlRuntimeAdapter {
    artifact_adapter: RuntimeArtifactAdapter,
    gate: Arc<ReadinessWaveGate>,
    allocation_events: Arc<Mutex<Vec<String>>>,
    allocation_gate: Option<Arc<Semaphore>>,
}

impl GatedSqlRuntimeAdapter {
    fn new(
        gate: Arc<ReadinessWaveGate>,
        allocation_events: Arc<Mutex<Vec<String>>>,
    ) -> Result<Self> {
        Ok(Self {
            artifact_adapter: RuntimeArtifactAdapter::new(
                ResourceName::new("mysql")?,
                "bin/pv-fake-sql",
            ),
            gate,
            allocation_events,
            allocation_gate: None,
        })
    }
}

impl super::ManagedResourceRuntimeAdapter for GatedSqlRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        "mysql"
    }

    fn artifact_adapter(&self) -> Result<RuntimeArtifactAdapter, crate::DaemonError> {
        Ok(self.artifact_adapter.clone())
    }

    fn port_specs(&self) -> &'static [super::ManagedResourcePortSpec] {
        &[super::ManagedResourcePortSpec {
            name: "mysql",
            preferred_port: 3306,
        }]
    }

    fn prepare_runtime<'a>(
        &'a self,
        _paths: &'a PvPaths,
        context: &'a super::ManagedResourceRuntimeContext,
    ) -> super::ManagedResourcePreparationFuture<'a> {
        Box::pin(async move {
            if self.gate.preparation_track.as_deref() == Some(context.track.as_str()) {
                self.gate.preparation_started.fetch_add(1, Ordering::SeqCst);
                acquire_test_gate(Arc::clone(&self.gate.preparation)).await?;
            }

            Ok(())
        })
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &super::ManagedResourceRuntimeContext,
    ) -> Result<crate::ProcessSpec, crate::DaemonError> {
        let config_path = paths.resource_runtime_config(&context.resource_name, &context.track);
        state::fs::write_sensitive_file(&config_path, "{}")?;

        Ok(crate::ProcessSpec {
            name: format!("{}-{}", context.resource_name, context.track),
            command: self
                .artifact_adapter
                .executable_path(&context.artifact_path),
            arguments: Vec::new(),
            private_environment: BTreeMap::new(),
            config_path,
            config_fingerprint: None,
            log_path: paths.resource_log(&context.resource_name, &context.track),
            metadata_path: paths.resource_runtime_metadata(&context.resource_name, &context.track),
            resource_name: context.resource_name.clone(),
            track: context.track.clone(),
        })
    }

    fn readiness(
        &self,
        context: &super::ManagedResourceRuntimeContext,
    ) -> Result<super::ManagedResourceReadiness, crate::DaemonError> {
        let gate = Arc::clone(&self.gate);
        let track = context.track.clone();

        Ok(super::ManagedResourceReadiness::async_check(
            format!("gated:mysql:{track}"),
            move || {
                let gate = Arc::clone(&gate);

                Box::pin(async move {
                    let attempt = gate.started.fetch_add(1, Ordering::SeqCst);
                    if gate.readiness_error.is_none() || attempt == 0 {
                        let active = gate.active.fetch_add(1, Ordering::SeqCst) + 1;
                        gate.maximum_active.fetch_max(active, Ordering::SeqCst);
                        acquire_test_gate(Arc::clone(&gate.proceed)).await?;
                        gate.ready_to_return.fetch_add(1, Ordering::SeqCst);
                        acquire_test_gate(Arc::clone(&gate.finish)).await?;
                        gate.active.fetch_sub(1, Ordering::SeqCst);
                    }
                    if let Some(reason) = &gate.readiness_error {
                        return Err(crate::DaemonError::UnexpectedProtocolResponse {
                            reason: reason.clone(),
                        });
                    }

                    Ok(())
                })
            },
        ))
    }

    fn resource_env(
        &self,
        context: &super::ManagedResourceRuntimeContext,
    ) -> Result<EnvContextValues, crate::DaemonError> {
        Ok(BTreeMap::from([
            ("host".to_owned(), "127.0.0.1".to_owned()),
            ("port".to_owned(), required_sql_port(context)?.to_string()),
        ]))
    }

    fn reconcile_allocations<'a>(
        &'a self,
        _paths: &'a PvPaths,
        _database: &'a mut Database,
        context: &'a super::ManagedResourceRuntimeContext,
        _resource_env: &'a EnvContextValues,
        _allocations: &'a [ResourceAllocationRecord],
    ) -> super::ManagedResourceAllocationFuture<'a> {
        Box::pin(async move {
            push_hook_event(
                &self.allocation_events,
                &format!("allocation:{}", context.track),
            )?;
            if let Some(gate) = &self.allocation_gate {
                acquire_test_gate(Arc::clone(gate)).await?;
            }
            Ok(())
        })
    }
}

async fn acquire_test_gate(gate: Arc<Semaphore>) -> Result<(), crate::DaemonError> {
    let permit = gate.acquire_owned().await.map_err(|error| {
        crate::DaemonError::UnexpectedProtocolResponse {
            reason: format!("test readiness gate closed: {error}"),
        }
    })?;
    permit.forget();

    Ok(())
}

fn assert_with_normalized_postgres_runtime(
    tempdir: &Utf8Path,
    name: &'static str,
    snapshot: impl std::fmt::Debug,
) -> Result<()> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.add_filter(&regex_literal(tempdir.as_str()), "<tempdir>");
    settings.add_filter(
        r#"project_id: "[a-z0-9]{10}""#,
        r#"project_id: "<project_id>""#,
    );
    settings.add_filter(r"[0-9a-f]{32}", "<postgres_password>");
    settings.add_filter(
        r"postgres://pv_root:<postgres_password>@127\.0\.0\.1:\d+",
        "postgres://pv_root:<postgres_password>@127.0.0.1:<postgres_port>",
    );
    settings.add_filter(r"DB_PORT=\d+", "DB_PORT=<postgres_port>");
    settings.add_filter(r"port = \d+", "port = <postgres_port>");
    settings.add_filter(r"port=\d+", "port=<postgres_port>");
    settings.add_filter(r"PGPORT=\d+", "PGPORT=<postgres_port>");
    settings.add_filter(r#""port": "\d+""#, r#""port": "<postgres_port>""#);
    settings.add_filter(r"port: \d+", "port: <postgres_port>");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
        Ok::<(), anyhow::Error>(())
    })?;

    Ok(())
}

fn assert_with_normalized_runtime(
    tempdir: &Utf8Path,
    name: &'static str,
    snapshot: impl std::fmt::Debug,
) -> Result<()> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.add_filter(&regex_literal(tempdir.as_str()), "<tempdir>");
    settings.add_filter(
        r#"project_id: "[a-z0-9]{10}""#,
        r#"project_id: "<project_id>""#,
    );
    settings.add_filter(
        r"MAILPIT_DASHBOARD=http://127\.0\.0\.1:\d+",
        "MAILPIT_DASHBOARD=http://127.0.0.1:<dashboard_port>",
    );
    settings.add_filter(r"MAIL_PORT=\d+", "MAIL_PORT=<smtp_port>");
    settings.add_filter(
        r"S3_ENDPOINT=http://127\.0\.0\.1:\d+",
        "S3_ENDPOINT=http://127.0.0.1:<api_port>",
    );
    settings.add_filter(
        r"AWS_ENDPOINT=http://127\.0\.0\.1:\d+",
        "AWS_ENDPOINT=http://127.0.0.1:<api_port>",
    );
    settings.add_filter(
        r"AWS_URL=http://127\.0\.0\.1:\d+",
        "AWS_URL=http://127.0.0.1:<api_port>",
    );
    settings.add_filter(
        r"(S3_SECRET_KEY|AWS_SECRET_ACCESS_KEY)=[0-9a-f]{32}",
        "$1=<secret_key>",
    );
    settings.add_filter(r"REDIS_PORT=\d+", "REDIS_PORT=<redis_port>");
    settings.add_filter(
        r"REDIS_URL=redis://127\.0\.0\.1:\d+/0",
        "REDIS_URL=redis://127.0.0.1:<redis_port>/0",
    );
    settings.add_filter(r"CACHE_REDIS_PORT=\d+", "CACHE_REDIS_PORT=<redis_port>");
    settings.add_filter(
        r"CACHE_REDIS_URL=redis://127\.0\.0\.1:\d+/0",
        "CACHE_REDIS_URL=redis://127.0.0.1:<redis_port>/0",
    );
    settings.add_filter(
        r#""RUSTFS_SECRET_KEY": "[0-9a-f]{32}""#,
        r#""RUSTFS_SECRET_KEY": "<secret_key>""#,
    );
    settings.add_filter(
        r#"recorded_secret_key: "[0-9a-f]{32}""#,
        r#"recorded_secret_key: "<secret_key>""#,
    );
    settings.add_filter(
        r#""dashboard_url": "http://127\.0\.0\.1:\d+""#,
        r#""dashboard_url": "http://127.0.0.1:<dashboard_port>""#,
    );
    settings.add_filter(
        r#""endpoint": "http://127\.0\.0\.1:\d+""#,
        r#""endpoint": "http://127.0.0.1:<api_port>""#,
    );
    settings.add_filter(
        r#""url": "http://127\.0\.0\.1:\d+""#,
        r#""url": "http://127.0.0.1:<api_port>""#,
    );
    settings.add_filter(
        r#""secret_key": "[0-9a-f]{32}""#,
        r#""secret_key": "<secret_key>""#,
    );
    settings.add_filter(r#""smtp_port": "\d+""#, r#""smtp_port": "<smtp_port>""#);
    settings.add_filter(
        r#""url": "redis://127\.0\.0\.1:\d+/0""#,
        r#""url": "redis://127.0.0.1:<redis_port>/0""#,
    );
    settings.add_filter(
        r"redis-ping:127\.0\.0\.1:\d+",
        "redis-ping:127.0.0.1:<redis_port>",
    );
    settings.add_filter(r"port \d+", "port <redis_port>");
    if name.starts_with("redis_") {
        settings.add_filter(r#""port": "\d+""#, r#""port": "<redis_port>""#);
    } else if name.starts_with("rustfs_") {
        settings.add_filter(r#""port": "\d+""#, r#""port": "<api_port>""#);
    } else {
        settings.add_filter(r#""port": "\d+""#, r#""port": "<port>""#);
    }
    settings.add_filter(r"tcp:127\.0\.0\.1:\d+", "tcp:127.0.0.1:<readiness_port>");
    settings.add_filter(
        r"http:127\.0\.0\.1:\d+/__pv_unready_fixture__",
        "http:127.0.0.1:<readiness_port>/__pv_unready_fixture__",
    );
    settings.add_filter(
        r"DATABASE_URL=mysql://root:secret@127\.0\.0\.1:\d+/acme_test_app_db",
        "DATABASE_URL=mysql://root:secret@127.0.0.1:<mysql_port>/acme_test_app_db",
    );
    settings.add_filter(
        r#"mysql://root:secret@127\.0\.0\.1:\d+/acme_test_app_db"#,
        "mysql://root:secret@127.0.0.1:<mysql_port>/acme_test_app_db",
    );
    settings.add_filter(r"http:127\.0\.0\.1:\d+/", "http:127.0.0.1:<api_port>/");
    settings.add_filter(r"http://127\.0\.0\.1:\d+/", "http://127.0.0.1:<api_port>/");
    settings.add_filter(r"127\.0\.0\.1:\d+", "127.0.0.1:<port>");
    settings.add_filter(r"timeout_ms: \d+", "timeout_ms: <timeout_ms>");
    settings.add_filter(r"os error \d+", "os error <code>");
    settings.add_filter(
        r"I/O error: (Connection refused|Connection reset by peer) \(os error <code>\)|I/O error: HTTP readiness returned non-success status|deadline has elapsed",
        "I/O error: readiness unavailable",
    );
    settings.add_filter(r"port: \d+", "port: <port>");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
        Ok::<(), anyhow::Error>(())
    })?;

    Ok(())
}

fn assert_failed_mailpit_runtime(states: &[state::RuntimeObservedStateRecord]) {
    assert_runtime_status(states, FAKE_MAILPIT_TRACK, RuntimeObservedStatus::Failed);
}

fn push_hook_event(
    hook_events: &Arc<Mutex<Vec<String>>>,
    event: &str,
) -> Result<(), crate::DaemonError> {
    let mut events =
        hook_events
            .lock()
            .map_err(|_error| crate::DaemonError::UnexpectedProtocolResponse {
                reason: "async hook event log was poisoned".to_string(),
            })?;
    events.push(event.to_string());

    Ok(())
}

fn cloned_hook_events(hook_events: &Arc<Mutex<Vec<String>>>) -> Result<Vec<String>> {
    let events = hook_events
        .lock()
        .map_err(|_error| anyhow::anyhow!("async hook event log was poisoned"))?;

    Ok(events.clone())
}

fn required_sql_port(
    context: &super::ManagedResourceRuntimeContext,
) -> Result<u16, crate::DaemonError> {
    context.ports.get("mysql").copied().ok_or_else(|| {
        crate::DaemonError::ManagedResourcePortMissing {
            resource: context.resource_name.clone(),
            track: context.track.clone(),
            port: "mysql".to_string(),
        }
    })
}

fn assert_runtime_status(
    states: &[state::RuntimeObservedStateRecord],
    track: &str,
    status: RuntimeObservedStatus,
) {
    assert_runtime_status_for_resource(states, "mailpit", track, status);
}

fn assert_runtime_status_for_resource(
    states: &[state::RuntimeObservedStateRecord],
    resource_name: &str,
    track: &str,
    status: RuntimeObservedStatus,
) {
    let found = runtime_has_status_for_resource(states, resource_name, track, status);
    assert!(
        found,
        "expected {resource_name} track {track:?} runtime status {status:?}, got {states:#?}"
    );
}

fn runtime_has_status_for_resource(
    states: &[state::RuntimeObservedStateRecord],
    resource_name: &str,
    track: &str,
    status: RuntimeObservedStatus,
) -> bool {
    let expected_subject = RuntimeSubject::Resource {
        name: resource_name.to_string(),
        track: track.to_string(),
    };

    states
        .iter()
        .any(|record| record.subject == expected_subject && record.status == status)
}

fn runtime_files_exist(paths: &PvPaths, track: &str) -> Result<RuntimeFilePresence> {
    runtime_files_exist_for_resource(paths, "mailpit", track)
}

fn mailpit_fixture_result<T, E>(paths: &PvPaths, result: Result<T, E>) -> Result<T>
where
    E: Debug,
{
    match result {
        Ok(value) => Ok(value),
        Err(error) => Err(mailpit_fixture_error(paths, &error)),
    }
}

fn mailpit_fixture_error(paths: &PvPaths, error: &impl Debug) -> anyhow::Error {
    let log_path = paths.resource_log("mailpit", FAKE_MAILPIT_TRACK);
    match state::fs::read_to_string(&log_path) {
        Ok(log) => anyhow!("Mailpit fixture failed with {error:#?}\n{log}"),
        Err(log_error) => anyhow!(
            "Mailpit fixture failed with {error:#?}; failed to read {log_path}: {log_error}"
        ),
    }
}

fn runtime_files_exist_for_resource(
    paths: &PvPaths,
    resource_name: &str,
    track: &str,
) -> Result<RuntimeFilePresence> {
    Ok(RuntimeFilePresence {
        metadata: path_exists(&paths.resource_runtime_metadata(resource_name, track))?,
        config: path_exists(&paths.resource_runtime_config(resource_name, track))?,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon runtime tests assert runtime file cleanup directly"
)]
fn path_exists(path: &Utf8Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn sha256_file(path: &Utf8Path) -> Result<String> {
    let output = run_fixture_command("/usr/bin/shasum", &["-a", "256", path.as_str()])?;
    let text = String::from_utf8(output)?;
    let Some((sha256, _path)) = text.split_once(' ') else {
        bail!("shasum output did not include a sha256 digest");
    };

    Ok(sha256.to_string())
}

#[expect(
    clippy::disallowed_types,
    reason = "daemon runtime tests shell out to build archive fixtures without extra dev-dependencies"
)]
fn run_fixture_command(program: &str, args: &[&str]) -> Result<Vec<u8>> {
    let output = std::process::Command::new(program)
        .env("COPYFILE_DISABLE", "1")
        .args(args)
        .output()?;
    if !output.status.success() {
        bail!(
            "fixture command `{program}` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    Ok(output.stdout)
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon runtime tests seed cached artifact fixtures directly"
)]
fn copy_file(from: &Utf8Path, to: &Utf8Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(from, to)?;

    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon runtime tests read generated artifact archives into scripted clients"
)]
fn read_fixture_bytes(path: &Utf8Path) -> Result<Vec<u8>> {
    Ok(std::fs::read(path)?)
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon runtime tests read fixture archive metadata for manifest size"
)]
fn file_size(path: &Utf8Path) -> Result<u64> {
    Ok(std::fs::metadata(path)?.len())
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon runtime tests set fixture executable bits directly"
)]
fn set_executable(path: &Utf8Path) -> Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions)?;

    Ok(())
}

fn regex_literal(value: &str) -> String {
    let mut literal = String::new();

    for character in value.chars() {
        if matches!(
            character,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            literal.push('\\');
        }
        literal.push(character);
    }

    literal
}

/// Two test ports for the Gateway, shared by every reconciliation in a test, as the daemon
/// shares its listeners.
fn test_gateway_listeners() -> anyhow::Result<crate::GatewayListenerHolder> {
    let [http_port, https_port] = pv_fake::ports()?;

    Ok(crate::GatewayListenerHolder::new(
        platform::GatewayListenerSource::Bind {
            http_port,
            https_port,
        },
    ))
}
