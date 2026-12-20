//! Run the real CLI, monitors and resources without modifying machine DNS or trust.
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::process::Output;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use assert_cmd::cargo::cargo_bin;
use camino::{Utf8Path, Utf8PathBuf};
use daemon::{
    HostIntegration, MonitorCleanup, MonitorExit, MonitorStop, RunningDaemon, StopSignal,
};
use platform::clock::real;
use platform::windows::{admin, system_directory};
use resources::testing::{
    FixtureArtifact, manifest_resource, manifest_track, manifest_with_resources, single_track,
};
use resources::{ArtifactInstaller, ArtifactManifest, ResourceAdapter, TargetPlatform, TrackName};
use state::testing::initialized_home;
use state::{Database, JobStatus, ManagedResourceTrackInstallInput, PvPaths, app_release, fs};
use tokio::process::Command;

pub(super) fn install_resources(paths: &PvPaths, directory: &Utf8Path) -> Result<()> {
    let mut database = Database::open(paths)?;
    let target = TargetPlatform::current()?;
    let mut entries = BTreeMap::new();
    for (name, track, version) in [
        ("caddy", "2", "2.11.4-pv1"),
        ("composer", "2", "2.11.4-pv1"),
        ("php", "8.5", "8.5.7-pv1"),
        ("frankenphp", "8.5", "8.5.7-pv1"),
        ("php", "8.4", "8.4.22-pv1"),
        ("frankenphp", "8.4", "8.4.22-pv1"),
        ("php", "8.3", "8.3.31-pv1"),
        ("frankenphp", "8.3", "8.3.31-pv1"),
        ("mysql", "8.4", "8.4.13.1-pv1"),
        ("postgres", "18", "18.7-pv1"),
        ("mailpit", "1", "1.35.0-pv1"),
        ("rustfs", "1", "1.0.0-beta.9-pv1"),
    ] {
        let platform = if name == "composer" {
            "any"
        } else {
            target.as_str()
        };
        let archive = directory.join(format!("{name}-{track}-{platform}.tar.gz"));
        let fixture =
            FixtureArtifact::new(name, version, platform).with_archive(fs_err::read(&archive)?);
        let (_, tracks) = entries.entry(name).or_insert_with(|| (track, Vec::new()));
        tracks.push(manifest_track(track, &[&fixture]));
        let manifest = ArtifactManifest::parse(&manifest_with_resources(&[single_track(
            name,
            track,
            &[&fixture],
        )]))?;
        let adapter = ResourceAdapter::for_target(name, target)?;
        let selector = TrackName::new(track)?;
        let artifact = manifest
            .select_latest(adapter.resource_name(), &selector, target)?
            .artifact;
        let release = ArtifactInstaller::new(paths.resources())
            .install(&adapter, &selector, artifact, &archive)?;
        database.record_managed_resource_tracks_desired_and_installed(&[
            ManagedResourceTrackInstallInput {
                resource_name: name,
                track,
                installed_version: version,
                current_artifact_path: release.release_path(),
            },
        ])?;
    }
    let entries = entries
        .into_iter()
        .map(|(name, (default, tracks))| manifest_resource(name, default, tracks))
        .collect::<Vec<_>>();
    fs::write_sensitive_file(
        &paths.downloads().join("manifest.json"),
        &manifest_with_resources(&entries),
    )?;
    database.record_global_php_default_track("8.5")?;
    Ok(())
}

async fn run(paths: &PvPaths, project: &Utf8Path, command: &str, args: &[&str]) -> Result<Output> {
    let output = Command::new(paths.active_pv_binary().with_file_name(command))
        .current_dir(project)
        .env("USERPROFILE", paths.home())
        .env("HOME", paths.home())
        .env("COMPOSER_DISABLE_NETWORK", "1")
        .env_remove("COMPOSER_CAFILE")
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR")
        .env_remove("CURL_CA_BUNDLE")
        .args(args)
        .kill_on_drop(true)
        .output()
        .await?;
    ensure!(output.status.success(), "{command} {args:?}: {output:?}");
    Ok(output)
}

#[tokio::test]
#[ignore = "requires the Windows resource candidates in PV_WINDOWS_ARCHIVES"]
#[expect(
    clippy::disallowed_methods,
    reason = "explicitly selected local artifact inputs"
)]
async fn link_native_project() -> Result<()> {
    let archives = Utf8PathBuf::from(std::env::var("PV_WINDOWS_ARCHIVES")?);
    let (temporary, _) = initialized_home()?;
    let paths = PvPaths::for_home(temporary.path().join("PV User"));
    fs::ensure_layout(&paths)?;
    let app = Utf8Path::from_path(cargo_bin!("pv")).context("invalid PV executable path")?;
    app_release::install_binary(&paths, env!("CARGO_PKG_VERSION"), app)?;
    app_release::activate(&paths, env!("CARGO_PKG_VERSION"))?;
    let ca = platform::generate_local_ca()?;
    fs::write_sensitive_file(&paths.ca_certificate(), &ca.certificate_pem)?;
    fs::write_sensitive_file(&paths.ca_private_key(), &ca.private_key_pem)?;
    install_resources(&paths, &archives)?;
    let project = paths.home().join("Native project");
    fs::write_sensitive_file(
        &project.join("pv.yml"),
        r#"php:
  version: "8.5"
env:
  APP_URL: "${url}"
mysql:
  version: "8.4"
  allocations:
    app-db:
      env:
        MYSQL_URL: "${url}"
postgres:
  version: "18"
  allocations:
    app-db:
      env:
        POSTGRES_URL: "${url}"
mailpit:
  version: "1"
  env:
    SMTP_PORT: "${smtp_port}"
rustfs:
  version: "1"
  allocations:
    uploads:
      env:
        AWS_BUCKET: "${bucket}"
"#,
    )?;
    fs::write_sensitive_file(
        &project.join("public/index.php"),
        "<?php echo PHP_VERSION, ' ', PHP_SAPI;",
    )?;
    let ports = {
        let http = TcpListener::bind(("127.0.0.1", 0))?;
        let https = TcpListener::bind(("127.0.0.1", 0))?;
        [http.local_addr()?.port(), https.local_addr()?.port()]
    };
    let daemon = RunningDaemon::start(paths.clone(), HostIntegration::isolated(ports)).await?;
    let result = real::timeout(Duration::from_secs(240), async {
        check_project(&paths, &project, "native.test", "8.5.7", Some(ports[1])).await?;
        for (track, version, hostname) in [
            ("8.3", "8.3.31", "older.test"),
            ("8.4", "8.4.22", "other.test"),
        ] {
            let defaults = resources::php_track_defaults(&paths, track)?;
            let ca = paths.ca_certificate().as_str().replace('\\', "/");
            // Windows PowerShell writes UTF-8 with a BOM. Make the two
            // settings disagree so a missed OpenSSL directive is observable.
            let settings = if track == "8.3" {
                format!("\u{feff}openssl.cafile=\"{ca}\"\ncurl.cainfo=\"other.pem\"\n")
            } else {
                format!("openssl.cafile=\"\" ; unset\ncurl.cainfo=\"{ca}\"\n")
            };
            fs::write_sensitive_file(&defaults.conf_dir.join("team.ini"), &settings)?;
            let other = paths.home().join(hostname);
            fs::write_sensitive_file(
                &other.join("pv.yml"),
                &format!("php:\n  version: \"{track}\"\n"),
            )?;
            fs::write_sensitive_file(
                &other.join("public/index.php"),
                "<?php echo PHP_VERSION, ' ', PHP_SAPI;",
            )?;
            check_project(&paths, &other, hostname, version, Some(ports[1])).await?;
        }
        // No certificate store mutation. Exercise the same cache eviction as ca:untrust.
        let mut previous = Vec::new();
        for track in ["8.3", "8.4", "8.5"] {
            previous.push(daemon::monitor_state(&paths, &format!("workers/php-{track}")).await?);
        }
        daemon::restart_php_workers_after_trust_change(&paths).await?;
        for before in previous {
            let after = daemon::monitor_state(&paths, &before.subject).await?;
            ensure!(
                after.runtime_pid != before.runtime_pid && after.exit.is_none(),
                "{after:?}"
            );
        }
        let env = fs::read_to_string(&project.join(".env"))?;
        for key in ["MYSQL_URL=", "POSTGRES_URL=", "SMTP_PORT=", "AWS_BUCKET="] {
            ensure!(env.contains(key), "missing {key}");
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("link timed out")
    .and_then(|r| r);
    let shutdown = daemon.shutdown().await;
    let recovery = if result.is_ok() && shutdown.is_ok() {
        recover_databases(&paths, ports).await
    } else {
        Ok(())
    };
    let stop = daemon::stop_recorded_runtimes(&paths).await;
    if stop.is_err() || shutdown.is_err() {
        eprintln!(
            "Retained the isolated home for diagnostics at {}",
            temporary.keep()
        );
    }
    result?;
    shutdown?;
    recovery?;
    stop?;
    Ok(())
}

async fn recover_databases(paths: &PvPaths, ports: [u16; 2]) -> Result<()> {
    let mut previous = Vec::new();
    for subject in ["resources/mysql/8.4", "resources/postgres/18"] {
        previous.push(daemon::monitor_state(paths, subject).await?);
    }
    let restarted = RunningDaemon::start(paths.clone(), HostIntegration::isolated(ports)).await?;
    let result = async {
        daemon::run_job(paths, "reconcile", "system", &mut ()).await?;
        for before in previous {
            let after = daemon::monitor_state(paths, &before.subject).await?;
            ensure!(
                after == before && after.exit.is_none(),
                "{before:?} changed to {after:?}"
            );
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    restarted.shutdown().await?;
    result?;
    let gateway = daemon::monitor_state(paths, "gateway").await?;
    let connection = admin::UnixStream::connect(paths.gateway_admin_socket().as_std_path()).await?;
    ensure!(connection.peer_pid()? == gateway.runtime_pid);
    drop(connection);
    let stopped = daemon::stop_monitor(
        paths,
        "gateway",
        MonitorStop {
            signal: StopSignal::Terminate,
            grace_ms: 10_000,
        },
    )
    .await?;
    ensure!(
        stopped.exit == Some(MonitorExit::Code(0)) && stopped.cleanup == MonitorCleanup::Complete,
        "gateway shutdown: {stopped:?}"
    );
    Ok(())
}

pub(super) async fn check_project(
    paths: &PvPaths,
    project: &Utf8Path,
    hostname: &str,
    version: &str,
    isolated_port: Option<u16>,
) -> Result<()> {
    run(paths, project, "pv.exe", &["link", "--hostname", hostname]).await?;
    let project_id = Database::open(paths)?
        .project_by_hostname(hostname)?
        .context("missing linked project")?
        .id;
    let scope = format!("project:{project_id}");
    // Link persists the project and queues reconciliation. The CLI can
    // return before Caddy is listening or the first cluster is initialized.
    loop {
        if let Some(job) = Database::open(paths)?
            .recent_jobs()?
            .into_iter()
            .find(|job| job.scope == scope && job.status != JobStatus::Running)
        {
            ensure!(job.status == JobStatus::Succeeded, "{job:?}");
            break;
        }
        platform::clock::poll(Duration::from_millis(100)).await;
    }
    let php = run(paths, project, "php.exe", &["-r", "echo PHP_VERSION;"]).await?;
    ensure!(php.stdout == version.as_bytes(), "{php:?}");
    // Run code inside Composer itself so a successful php.exe probe cannot
    // hide wrong PHP selection or a separate Composer CA override.
    fs::write_sensitive_file(
        &project.join("composer.json"),
        r#"{
        "autoload": {"psr-4": {"Probe\\": ""}},
        "scripts": {"probe": "Probe\\Runtime::check"}
    }"#,
    )?;
    fs::write_sensitive_file(
        &project.join("Runtime.php"),
        r#"<?php
        namespace Probe;
        class Runtime {
            public static function check() {
                echo PHP_VERSION, ' ', ini_get('openssl.cafile');
            }
        }
    "#,
    )?;
    let composer = run(
        paths,
        project,
        "composer.exe",
        &["--no-plugins", "run-script", "probe"],
    )
    .await?;
    let expected = if version.starts_with("8.5.") {
        resources::windows_php::ca_bundle(paths)
    } else {
        paths.ca_certificate()
    };
    ensure!(
        composer.stdout == format!("{version} {}", expected.as_str().replace('\\', "/")).as_bytes(),
        "{composer:?}"
    );
    let expected = format!("{version} frankenphp");
    let url = match isolated_port {
        Some(port) => format!("https://{hostname}:{port}/"),
        None => {
            let url = format!("https://{hostname}/");
            // Use the system client with Schannel, outside PV's PHP settings.
            let response = Command::new(system_directory()?.join("curl.exe"))
                .args([
                    "--disable",
                    "--noproxy",
                    "*",
                    "--fail",
                    "--max-time",
                    "15",
                    &url,
                ])
                .output()
                .await?;
            ensure!(
                response.status.success() && response.stdout == expected.as_bytes(),
                "{response:?}"
            );
            url
        }
    };
    let check = r#"
            $request = curl_init($argv[1]);
            curl_setopt_array($request, [
                CURLOPT_PROXY => '',
                CURLOPT_TIMEOUT => 10,
                CURLOPT_FAILONERROR => true,
            ]);
            if (isset($argv[2])) {
                curl_setopt($request, CURLOPT_RESOLVE, [$argv[2]]);
                curl_setopt($request, CURLOPT_CAINFO, $argv[3]);
            }
            if (!curl_exec($request)) {
                fwrite(STDERR, curl_error($request));
                exit(1);
            }
        "#;
    let (resolve, ca);
    let mut args = vec!["-r", check, "--", &url];
    if let Some(port) = isolated_port {
        resolve = format!("{hostname}:{port}:127.0.0.1");
        ca = paths.ca_certificate();
        args.extend([resolve.as_str(), ca.as_str()]);
    }
    let response = run(paths, project, "php.exe", &args).await?;
    ensure!(response.stdout == expected.as_bytes(), "{response:?}");
    Ok(())
}
