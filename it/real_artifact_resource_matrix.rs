use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use camino::Utf8Path;
use platform::clock::real;
use pv_fake::real_artifact_manifest_url;
use resources::{
    ArtifactManifestCache, ManagedResourceCommands, ManifestPolicy, NoDownloadProgress,
    ResourceAdapter, TargetPlatform, TrackName, TrackSelector,
};
use state::testing::{project_input, test_home};
use state::{
    Database, ProjectRecord, PvPaths, ResourceAllocationStatus, RuntimeObservedStatus,
    RuntimeSubject,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(600);
const SETUP_DEFAULTS: &[(&str, &str)] = &[
    ("composer", "2"),
    ("frankenphp", "8.5"),
    ("mailpit", "1"),
    ("mysql", "8.4"),
    ("php", "8.5"),
    ("postgres", "18"),
    ("redis", "8.8"),
    ("rustfs", "1"),
];

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_artifact_manifest_contains_setup_defaults_for_current_platform() -> Result<()> {
    let Some(manifest_url) = real_artifact_manifest_url()? else {
        return Ok(());
    };
    let (_tempdir, paths) = test_home()?;
    let client = resources::UreqResourceHttpClient::new();
    let refresh = ArtifactManifestCache::new(paths.downloads()).refresh(
        ManifestPolicy::LatestOnly,
        &manifest_url,
        &client,
    )?;
    let target = TargetPlatform::current()?;

    for &(name, version) in SETUP_DEFAULTS {
        if target == TargetPlatform::DarwinAmd64 && matches!(name, "php" | "frankenphp") {
            continue;
        }
        let adapter = ResourceAdapter::for_target(name, target)?;
        let track = TrackName::new(version)?;
        refresh
            .manifest
            .select_latest(adapter.resource_name(), &track, target)
            .with_context(|| {
                format!("manifest is missing setup default {name} track {track} for {target:?}")
            })?;
    }

    Ok(())
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_artifact_resource_matrix_smokes_backing_services_and_composer() -> Result<()> {
    let Some(manifest_url) = real_artifact_manifest_url()? else {
        return Ok(());
    };

    let (tempdir, paths) = test_home()?;
    pv_fake::install_monitor(&paths)?;
    let client = resources::UreqResourceHttpClient::new();
    let target = TargetPlatform::current()?;
    let commands = ManagedResourceCommands::new(paths.clone(), manifest_url, target);
    for name in ["mysql", "postgres", "redis", "mailpit", "rustfs"] {
        let adapter = ResourceAdapter::for_target(name, target)?;
        let installed = commands.install(&adapter, setup_track_selector(name)?, &client)?;
        assert_eq!(installed.track().as_str(), setup_track(name)?);
    }
    let with_composer = target != TargetPlatform::DarwinAmd64;
    if with_composer {
        commands.install_composer_with_php_pair(
            setup_track_selector("php")?,
            &client,
            &NoDownloadProgress,
        )?;
    }

    let project = link_resource_matrix_project(&paths, &tempdir.path().join("project"))?;
    let scope = format!("project:{}", project.id);
    pv_fake::seed_local_ca(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    pv_fake::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(
        paths.clone(),
        daemon::HostIntegration::isolated(pv_fake::ports()?),
    )
    .await?;
    let result = real::timeout(TEST_TIMEOUT, async {
        run_reconciliation_job(&paths, &scope).await?;
        assert_resource_matrix_evidence(&paths, &project)?;
        if with_composer {
            run_composer_shim(&paths).await?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("real artifact resource matrix timed out")
    .and_then(|result| result);

    let demand_cleanup = async {
        state::fs::write_sensitive_file(
            &project.config_path,
            r#"env:
  APP_URL: "${url}"
"#,
        )?;
        real::timeout(TEST_TIMEOUT, run_reconciliation_job(&paths, &scope))
            .await
            .context("cleanup reconciliation timed out")??;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let shutdown = daemon.shutdown().await.map_err(anyhow::Error::from);
    let failures = [
        ("demand cleanup", demand_cleanup),
        ("daemon shutdown", shutdown),
    ]
    .into_iter()
    .filter_map(|(label, outcome)| outcome.err().map(|error| format!("{label}: {error:#}")))
    .collect::<Vec<_>>();
    if failures.is_empty() {
        return result;
    }
    let cleanup = format!("cleanup also failed:\n{}", failures.join("\n"));
    match result {
        Ok(()) => bail!("{cleanup}"),
        Err(error) => Err(error.context(cleanup)),
    }
}

fn link_resource_matrix_project(paths: &PvPaths, project_path: &Utf8Path) -> Result<ProjectRecord> {
    let config = format!(
        r#"env:
  APP_URL: "${{url}}"
mysql:
  version: "{mysql_track}"
  env:
    MYSQL_HOST: "${{host}}"
    MYSQL_PORT: "${{port}}"
    MYSQL_USERNAME: "${{username}}"
    MYSQL_PASSWORD: "${{password}}"
  allocations:
    app-db:
      env:
        MYSQL_DATABASE: "${{database}}"
        MYSQL_URL: "${{url}}"
postgres:
  version: "{postgres_track}"
  env:
    POSTGRES_HOST: "${{host}}"
    POSTGRES_PORT: "${{port}}"
    POSTGRES_USERNAME: "${{username}}"
    POSTGRES_PASSWORD: "${{password}}"
  allocations:
    app-db:
      env:
        POSTGRES_DATABASE: "${{database}}"
        POSTGRES_URL: "${{url}}"
redis:
  version: "{redis_track}"
  env:
    REDIS_HOST: "${{host}}"
    REDIS_PORT: "${{port}}"
    REDIS_URL: "${{url}}"
  allocations:
    cache:
      env:
        REDIS_PREFIX: "${{prefix}}"
mailpit:
  version: "{mailpit_track}"
  env:
    MAIL_HOST: "${{smtp_host}}"
    MAIL_PORT: "${{smtp_port}}"
    MAILPIT_DASHBOARD: "${{dashboard_url}}"
rustfs:
  version: "{rustfs_track}"
  env:
    S3_ENDPOINT: "${{endpoint}}"
    S3_ACCESS_KEY: "${{access_key}}"
    S3_SECRET_KEY: "${{secret_key}}"
  allocations:
    uploads:
      env:
        AWS_BUCKET: "${{bucket}}"
        AWS_ENDPOINT: "${{endpoint}}"
        AWS_ACCESS_KEY_ID: "${{access_key}}"
        AWS_SECRET_ACCESS_KEY: "${{secret_key}}"
        AWS_URL: "${{url}}"
"#,
        mysql_track = setup_track("mysql")?,
        postgres_track = setup_track("postgres")?,
        redis_track = setup_track("redis")?,
        mailpit_track = setup_track("mailpit")?,
        rustfs_track = setup_track("rustfs")?,
    );

    state::fs::write_sensitive_file(&project_path.join("pv.yml"), &config)?;
    let mut database = Database::open(paths)?;
    let result = database.link_project(project_input(
        project_path,
        "real-artifact-resources.test",
        None,
    ))?;

    Ok(result.project)
}

fn assert_resource_matrix_evidence(paths: &PvPaths, project: &ProjectRecord) -> Result<()> {
    let database = Database::open(paths)?;
    let dotenv = state::fs::read_to_string(&project.path.join(".env"))?;
    for expected in [
        "MYSQL_URL=mysql://",
        "POSTGRES_URL=postgres://",
        "REDIS_URL=redis://",
        // Allocation names start with the Project's slug, which comes from its directory name.
        "REDIS_PREFIX=project.cache.",
        "MAILPIT_DASHBOARD=http://127.0.0.1:",
        "AWS_BUCKET=project-uploads",
        "AWS_ENDPOINT=http://127.0.0.1:",
    ] {
        ensure!(
            dotenv.contains(expected),
            "expected .env to contain `{expected}`; .env content redacted"
        );
    }

    for name in ["mysql", "postgres", "redis", "rustfs"] {
        let allocations = database.resource_allocations(&project.id, name)?;
        let ready = allocations
            .iter()
            .filter(|allocation| allocation.status == ResourceAllocationStatus::Ready)
            .count();
        ensure!(
            ready == 1,
            "expected one ready `{name}` allocation, got {ready}: {allocations:#?}"
        );
    }

    let runtime_states = database.runtime_observed_states()?;
    for resource in ["mailpit", "mysql", "postgres", "redis", "rustfs"] {
        let track = setup_track(resource)?;
        if !runtime_states.iter().any(|state| {
            state.subject == RuntimeSubject::resource(resource, track)
                && state.status == RuntimeObservedStatus::Running
        }) {
            bail!("expected running runtime status for `{resource}`; states: {runtime_states:#?}");
        }

        if !state::fs::path_exists(&paths.resource_runtime_metadata(resource, track)) {
            bail!("expected runtime metadata for `{resource}`");
        }
        if !state::fs::path_exists(&paths.resource_log(resource, track)) {
            bail!("expected runtime log for `{resource}`");
        }
    }

    Ok(())
}

fn setup_track(resource: &str) -> Result<&'static str> {
    SETUP_DEFAULTS
        .iter()
        .find_map(|&(name, track)| (name == resource).then_some(track))
        .with_context(|| format!("unknown setup resource `{resource}`"))
}

fn setup_track_selector(resource: &str) -> Result<TrackSelector> {
    Ok(TrackSelector::Track(TrackName::new(setup_track(
        resource,
    )?)?))
}

async fn run_reconciliation_job(paths: &PvPaths, scope: &str) -> Result<()> {
    let paths = paths.clone();
    let scope = scope.to_owned();
    tokio::task::spawn_blocking(move || daemon::run_job_blocking(paths, "reconcile", &scope))
        .await??;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "ignored real-artifact E2E shells out to PV's CLI to exercise the Composer shim"
)]
async fn run_composer_shim(paths: &PvPaths) -> Result<()> {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_pv"))
        .args(["shim:composer", "--version"])
        .env("HOME", paths.home())
        .output()
        .await?;

    if !output.status.success() {
        bail!(
            "composer shim failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}
