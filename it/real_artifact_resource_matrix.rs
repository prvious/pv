use std::time::Duration;
use tokio::process::Command;

use anyhow::{Context, Result, bail, ensure};
use camino::Utf8Path;
use platform::clock::real;
use resources::testing::real_artifact_home;
use resources::{
    ManifestPolicy, NoDownloadProgress, ResourceAdapter, TargetPlatform, TrackName, TrackSelector,
    UreqResourceHttpClient,
};
use state::testing::project_input;
use state::{
    Database, ProjectRecord, PvPaths, ResourceAllocationStatus, RuntimeObservedStatus,
    RuntimeSubject,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(600);
const PHP_TRACK: &str = "8.5";
const MYSQL_TRACK: &str = "8.4";
const POSTGRES_TRACK: &str = "18";
const REDIS_TRACK: &str = "8.8";
const MAILPIT_TRACK: &str = "1";
const RUSTFS_TRACK: &str = "1";
const BACKING_SERVICES: [(&str, &str); 5] = [
    ("mysql", MYSQL_TRACK),
    ("postgres", POSTGRES_TRACK),
    ("redis", REDIS_TRACK),
    ("mailpit", MAILPIT_TRACK),
    ("rustfs", RUSTFS_TRACK),
];

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_artifact_manifest_contains_setup_defaults_for_current_platform() -> Result<()> {
    let Some((_tempdir, _paths, commands)) = real_artifact_home()? else {
        return Ok(());
    };
    let manifest = commands.manifest_snapshot(
        ManifestPolicy::LatestOnly,
        &UreqResourceHttpClient::new(),
        &NoDownloadProgress,
    )?;
    let target = commands.target_platform;
    let tools = [
        ("composer", "2"),
        ("php", PHP_TRACK),
        ("frankenphp", PHP_TRACK),
    ];
    for (name, version) in BACKING_SERVICES.into_iter().chain(tools) {
        if target == TargetPlatform::DarwinAmd64 && matches!(name, "php" | "frankenphp") {
            continue;
        }
        let adapter = ResourceAdapter::for_target(name, target)?;
        let track = TrackName::new(version)?;
        manifest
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
    let Some((tempdir, paths, commands)) = real_artifact_home()? else {
        return Ok(());
    };

    pv_fake::install_monitor(&paths)?;
    let client = UreqResourceHttpClient::new();
    let target = commands.target_platform;
    for (name, version) in BACKING_SERVICES {
        let adapter = ResourceAdapter::for_target(name, target)?;
        let installed = commands.install(&adapter, TrackSelector::parse(version)?, &client)?;
        assert_eq!(installed.track().as_str(), version);
    }
    let with_composer = target != TargetPlatform::DarwinAmd64;
    if with_composer {
        commands.install_composer_with_php_pair(
            TrackSelector::parse(PHP_TRACK)?,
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
    let reconcile = async || daemon::run_job(&paths, "reconcile", &scope, &mut ()).await;
    let result = real::timeout(TEST_TIMEOUT, async {
        reconcile().await?;
        assert_resource_matrix_evidence(&paths, &project)?;
        assert_mail_is_tagged(&paths).await?;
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
        real::timeout(TEST_TIMEOUT, reconcile())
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
  version: "{MYSQL_TRACK}"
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
  version: "{POSTGRES_TRACK}"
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
  version: "{REDIS_TRACK}"
  env:
    REDIS_HOST: "${{host}}"
    REDIS_PORT: "${{port}}"
    REDIS_URL: "${{url}}"
  allocations:
    cache:
      env:
        REDIS_PREFIX: "${{prefix}}"
mailpit:
  version: "{MAILPIT_TRACK}"
  env:
    MAIL_HOST: "${{smtp_host}}"
    MAIL_PORT: "${{smtp_port}}"
    MAIL_USERNAME: "${{smtp_username}}"
    MAIL_PASSWORD: "${{smtp_password}}"
    MAILPIT_DASHBOARD: "${{dashboard_url}}"
rustfs:
  version: "{RUSTFS_TRACK}"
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
        "MAIL_USERNAME=project\n",
        "MAIL_PASSWORD=pv\n",
        "AWS_BUCKET=project-uploads",
        "AWS_ENDPOINT=http://127.0.0.1:",
    ] {
        ensure!(
            dotenv.contains(expected),
            "expected .env to contain `{expected}`; .env content redacted"
        );
    }

    for name in ["mysql", "postgres", "redis", "rustfs"] {
        let ready = database
            .resource_allocations(&project.id, name)?
            .into_iter()
            .filter(|allocation| allocation.status == ResourceAllocationStatus::Ready)
            .count();
        ensure!(
            ready == 1,
            "expected one ready `{name}` allocation, got {ready}"
        );
    }

    let runtime_states = database.runtime_observed_states()?;
    for (resource, track) in BACKING_SERVICES {
        ensure!(
            RuntimeSubject::resource(resource, track).status_in(&runtime_states)
                == Some(RuntimeObservedStatus::Running),
            "expected running runtime status for `{resource}`; states: {runtime_states:#?}"
        );
        ensure!(
            paths.resource_runtime_metadata(resource, track).exists(),
            "expected runtime metadata for `{resource}`"
        );
        ensure!(
            paths.resource_log(resource, track).exists(),
            "expected runtime log for `{resource}`"
        );
    }

    Ok(())
}

/// Mail sent with the rendered credentials carries the Project's slug as its tag, and mail sent
/// without credentials still arrives.
async fn assert_mail_is_tagged(paths: &PvPaths) -> Result<()> {
    let env = Database::open(paths)?
        .managed_resource_track("mailpit", MAILPIT_TRACK)?
        .env;
    let message = paths.home().join("message.eml");
    state::fs::write_sensitive_file(&message, "Subject: PV\r\n\r\nHello\r\n")?;
    let smtp = format!("smtp://127.0.0.1:{}", env["smtp_port"]);
    let send = [
        &smtp,
        "--mail-from",
        "from@example.com",
        "--mail-rcpt",
        "to@example.com",
        "--upload-file",
        message.as_str(),
    ];
    curl(&send).await?;
    curl(&[&send[..], &["--user", "project:pv"]].concat()).await?;

    for (path, expected) in [
        ("messages", 2),
        ("search?query=tag:project", 1),
        ("search?query=tag:proj", 0),
    ] {
        let url = format!("{}/api/v1/{path}", env["dashboard_url"]);
        let response = serde_json::from_str::<serde_json::Value>(&curl(&[&url]).await?)?;
        let count = response["messages"].as_array().map(Vec::len);
        ensure!(count == Some(expected), "`{path}` returned {response}");
    }
    Ok(())
}

async fn curl(arguments: &[&str]) -> Result<String> {
    let output = Command::new("/usr/bin/curl")
        .args(["--disable", "--fail", "--silent", "--show-error"])
        .args(arguments)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "curl failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

async fn run_composer_shim(paths: &PvPaths) -> Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_pv"))
        .args(["shim:composer", "--version"])
        .env("HOME", paths.home())
        .output()
        .await?;

    ensure!(
        output.status.success(),
        "composer shim failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}
