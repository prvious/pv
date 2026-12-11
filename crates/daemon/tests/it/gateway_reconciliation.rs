use anyhow::{Context, Error, Result, bail, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use config::{ConfigError, ProjectConfigFile};
use daemon::gateway::{
    CONFIG_VALIDATION_TIMEOUT, CaddyCliCommand, RUNTIME_ADMIN_READINESS_TIMEOUT,
    RUNTIME_RELOAD_READINESS_TIMEOUT, RUNTIME_START_READINESS_TIMEOUT, build_runtime_plan,
    gateway_process_spec, promote_validated_config_for_test,
    reconcile_project_gateway_runtimes_for_test, validate_config, worker_process_spec,
};
use daemon::gateway_config::{
    GatewayProjectRoute, GatewayUpstream, PhpWorkerProject, render_gateway_project_config,
    render_php_worker_project_config,
};
use daemon::{CaddyAdminError, DaemonError, GatewayListenerHolder, ProcessSupervisor, StopSignal};
use insta::{Settings, allow_duplicates, assert_debug_snapshot};
use platform::clock::{self, Limit, real};
use pv_fake::{FakeSettings, GatewayListeners, Persona};
use resources::{PHP_TRACK_DEFAULT_INI, ResourcesError, php_track_defaults};
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use state::{
    Database, JobDiagnosticSubject, JobRecord, JobStatus, LinkDiscoveredProjectInput,
    LinkProjectInput, ManagedResourceTrackRemovalInput, PortOwner, PortRequest,
    ProjectEnvObservedStatus, ProjectMode, ProjectPhpRuntimeInput, ProjectReconciliationStateInput,
    ProjectRecord, PvPaths, RUNTIME_PORT_FALLBACK_END, RUNTIME_PORT_FALLBACK_START,
    RuntimeObservedStatus, RuntimeSubject, StateError, fs,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::future::Future;
use std::io::Write;
use std::process::Output;
use std::slice;
use std::time::Duration;
use tokio::net::TcpStream;

const GATEWAY_RECONCILIATION_SUMMARY: &str = "Gateway runtime reconciled";

async fn reconcile_gateway_runtimes(
    paths: &PvPaths,
    gateway_listeners: &GatewayListenerHolder,
) -> Result<String, DaemonError> {
    ensure_fake_caddy(paths).map_err(|error| DaemonError::UnexpectedProtocolResponse {
        reason: error.to_string(),
    })?;
    daemon::gateway::reconcile_gateway_runtimes(paths, gateway_listeners).await
}

/// Runs `reconciliation` on the fake clock, moving the clock past `limit` once PV waits on it.
async fn reconcile_past<T>(limit: &Limit, reconciliation: impl Future<Output = T>) -> Result<T> {
    let clock = platform::clock::install_fake_for_test();
    let (result, ()) = tokio::try_join!(async { Ok::<_, Error>(reconciliation.await) }, async {
        Ok(clock.advance_when_waiting(limit).await?)
    })?;

    Ok(result)
}

fn seed_php_restart_projects(
    paths: &PvPaths,
    projects_dir: &Utf8Path,
) -> Result<[(&'static str, u16); 3]> {
    let ports = pv_fake::ports::<3>()?;
    let worker_ports = [
        ("8.4", ports[0]),
        ("8.4+redis", ports[1]),
        ("8.5", ports[2]),
    ];
    let mut database = Database::open(paths)?;
    for (track, extensions) in [("8.3", &[][..]), ("8.4", &["redis"][..]), ("8.5", &[][..])] {
        let release = seed_installed_php_with_extensions(paths, track, extensions)?;
        seed_installed_frankenphp_with_extensions(paths, track, &release, extensions)?;
        write_fake_frankenphp(&release.join("bin/frankenphp"))?;
    }
    for (project, track, extensions) in [
        ("base", "8.4", ""),
        ("extended", "8.4", "redis"),
        ("other", "8.5", ""),
    ] {
        let root = create_project_with_config(
            projects_dir,
            project,
            &format!("php:\n  version: \"{track}\"\n  extensions: [{extensions}]\n"),
        )?;
        database.link_project(LinkProjectInput {
            config_path: root.join("pv.yml"),
            path: root.clone(),
            original_path: root,
            primary_hostname: format!("{project}.test"),
            desired_php_track: Some(track.to_owned()),
        })?;
    }
    seed_runtime_ports(paths, &mut database, &worker_ports)?;
    Ok(worker_ports)
}

async fn start_php_restart_daemon(paths: &PvPaths) -> Result<daemon::RunningDaemon> {
    let host = crate::host::test_host()?;
    ensure_fake_caddy(paths)?;
    pv_fake::seed_dns_port(paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    Ok(daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?)
}

async fn wait_for_job(
    database: &Database,
    select: impl Fn(&JobRecord) -> bool,
) -> Result<JobRecord> {
    real::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(job) = database
                .recent_jobs()?
                .into_iter()
                .find(|job| select(job) && job.status != JobStatus::Running)
            {
                return Ok::<_, Error>(job);
            }
            clock::poll(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("job did not finish")?
}

#[tokio::test]
async fn php_restart_replaces_only_workers_on_the_requested_track() -> Result<()> {
    let _clock = clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let worker_ports = seed_php_restart_projects(&paths, tempdir.path())?;
    let database = Database::open(&paths)?;
    let daemon = start_php_restart_daemon(&paths).await?;
    let result: Result<()> = async {
        let startup = wait_for_job(&database, |job| job.kind == "reconcile").await?;
        ensure!(startup.status == JobStatus::Succeeded, "{startup:?}");

        let capture_workers = || -> Result<Vec<_>> {
            worker_ports
                .iter()
                .map(|(key, _)| required_runtime_metadata_pid(&paths.worker_runtime_metadata(key)))
                .collect()
        };
        let original_workers = capture_workers()?;
        let gateway_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
        let gateway_config = fake_admin_current_bytes(&paths.gateway_root_config())?;
        let gateway_loads = fake_admin_load_bodies(&paths.gateway_root_config())?;
        let assigned_ports = database.assigned_ports()?;
        let restart = |track: &'static str| {
            let paths = paths.clone();
            tokio::task::spawn_blocking(move || {
                daemon::run_job_blocking(paths, "restart", &format!("resource:php:{track}"))
            })
        };

        let Err(no_workers) = restart("8.3").await? else {
            bail!("no worker runs on PHP 8.3");
        };
        assert!(matches!(&no_workers, DaemonError::DaemonRejected { .. }));
        assert!(
            database
                .recent_jobs()?
                .iter()
                .all(|job| job.kind != "restart")
        );

        let defaults = php_track_defaults(&paths, "8.4")?;
        fs::write_sensitive_file(defaults.php_ini(), "memory_limit = 768M\n")?;
        fs::write_sensitive_file(
            &defaults.conf_dir().join("extra.ini"),
            "display_errors = On\n",
        )?;
        let completed = restart("8.4").await??;
        let replacement_workers = capture_workers()?;
        assert_ne!(replacement_workers[0], original_workers[0]);
        assert_ne!(replacement_workers[1], original_workers[1]);
        assert_eq!(replacement_workers[2], original_workers[2]);
        assert_eq!(assigned_ports, database.assigned_ports()?);
        assert_eq!(
            gateway_config,
            fake_admin_current_bytes(&paths.gateway_root_config())?
        );

        let readiness_failure = Utf8PathBuf::from(format!(
            "{}.readiness-fail",
            paths.worker_root_config("8.4")
        ));
        fs::write_sensitive_file(&readiness_failure, "")?;
        let Err(failure) = restart("8.4").await? else {
            bail!("the base worker exited during readiness");
        };
        assert!(matches!(&failure, DaemonError::DaemonRejected { .. }));
        let jobs = database
            .recent_jobs()?
            .into_iter()
            .filter(|job| job.kind == "restart")
            .collect::<Vec<_>>();
        assert_eq!(
            jobs.iter().map(|job| job.status).collect::<Vec<_>>(),
            [JobStatus::Failed, JobStatus::Succeeded]
        );
        assert_ne!(
            required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4+redis"))?,
            replacement_workers[1]
        );
        assert_eq!(
            required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.5"))?,
            original_workers[2]
        );
        assert_eq!(
            required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?,
            gateway_pid
        );
        assert_eq!(
            gateway_config,
            fake_admin_current_bytes(&paths.gateway_root_config())?
        );
        assert_eq!(
            gateway_loads,
            fake_admin_load_bodies(&paths.gateway_root_config())?
        );
        assert_eq!(assigned_ports, database.assigned_ports()?);

        let unresolved = database.unresolved_job_failures()?;
        assert_eq!(unresolved.len(), 1);
        assert_eq!(
            unresolved[0].subject,
            JobDiagnosticSubject::Resource {
                name: "php".to_owned(),
                track: "8.4".to_owned(),
            }
        );

        fs::remove_file(&readiness_failure)?;
        let reconciliation = daemon::submit_job(paths.clone(), "reconcile", "system").await?;
        let recovered = wait_for_job(&database, |job| job.id == reconciliation.id).await?;
        assert_eq!(recovered.status, JobStatus::Succeeded, "{recovered:?}");
        assert_eq!(
            database
                .job(&jobs[0].id)?
                .context("missing failed restart")?
                .status,
            JobStatus::Failed
        );
        assert!(database.unresolved_job_failures()?.is_empty());

        let mut settings = Settings::clone_current();
        settings.add_filter(tempdir.path().as_str(), "<tempdir>");
        settings.add_filter("/private<tempdir>", "<tempdir>");
        settings.bind(|| {
            assert_debug_snapshot!((
                no_workers.to_string(),
                completed.summary,
                failure.to_string()
            ))
        });
        Ok(())
    }
    .await;
    let shutdown = daemon.shutdown().await;
    let cleanup = guard.cleanup().await;
    result?;
    shutdown?;
    cleanup?;
    Ok(())
}

#[tokio::test]
async fn php_restart_refuses_a_pending_worker_configuration_change() -> Result<()> {
    let clock = clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut guard = GatewayRuntimeGuard::standard(paths.clone())?;
    seed_php_restart_projects(&paths, tempdir.path())?;
    let database = Database::open(&paths)?;
    let daemon = start_php_restart_daemon(&paths).await?;
    let result: Result<()> = async {
        let startup = wait_for_job(&database, |job| job.kind == "reconcile").await?;
        ensure!(startup.status == JobStatus::Succeeded, "{startup:?}");
        let project = database
            .projects()?
            .into_iter()
            .find(|project| project.primary_hostname.as_deref() == Some("extended.test"))
            .context("missing extended Project")?;
        let runtime_key = "8.4+redis";
        let worker_config = paths.worker_root_config(runtime_key);
        let worker_metadata = paths.worker_runtime_metadata(runtime_key);
        let worker_pid = required_runtime_metadata_pid(&worker_metadata)?;
        let fragment = paths
            .worker_projects_config_dir(runtime_key)
            .join(format!("{}.Caddyfile", project.id));
        let previous_fragment = fs::read_to_string(&fragment)?;
        // Fall back to the Project directory without queuing a config file watch event.
        fs::delete_dir_all(&project.path.join("public"))?;
        pv_fake::write_gateway_control(&worker_config, json!({"load_statuses": [422]}))?;
        let reconciliation = daemon::submit_job(paths.clone(), "reconcile", "system").await?;
        let rejected = wait_for_job(&database, |job| job.id == reconciliation.id).await?;
        assert_eq!(rejected.status, JobStatus::Failed, "{rejected:?}");
        assert_eq!(fs::read_to_string(&fragment)?, previous_fragment);
        assert_eq!(fake_admin_load_bodies(&worker_config)?.len(), 1);

        let refusal = daemon::submit_job(paths.clone(), "restart", "resource:php:8.4").await;
        let Err(DaemonError::DaemonRejected { message }) = refusal else {
            bail!("expected the daemon to refuse the PHP restart, got {refusal:?}");
        };
        assert_debug_snapshot!(message, @r#""A configuration change for PHP track 8.4 workers has not been applied yet. See `pv status`.""#);
        assert!(database.recent_jobs()?.iter().all(|job| job.kind != "restart"));

        pv_fake::write_gateway_control(&worker_config, json!({"load_statuses": [200]}))?;
        // The retry scan queues reconciliation after the first scan detects the mismatch.
        clock.advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN).await?;
        clock.advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN).await?;
        let scope = format!("project:{}", project.id);
        let recovered = wait_for_job(&database, |job| job.scope == scope).await?;
        assert_eq!(recovered.status, JobStatus::Succeeded, "{recovered:?}");
        assert_eq!(fake_admin_load_bodies(&worker_config)?.len(), 2);
        assert_ne!(fs::read_to_string(&fragment)?, previous_fragment);
        assert_eq!(required_runtime_metadata_pid(&worker_metadata)?, worker_pid);
        Ok(())
    }
    .await;
    let shutdown = daemon.shutdown().await;
    let cleanup = guard.cleanup().await;
    result?;
    shutdown?;
    cleanup?;
    Ok(())
}

#[tokio::test]
async fn php_restart_refuses_or_skips_a_pair_pending_removal() -> Result<()> {
    let _clock = clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut guard = GatewayRuntimeGuard::standard(paths.clone())?;
    seed_php_restart_projects(&paths, tempdir.path())?;
    let mut database = Database::open(&paths)?;
    let daemon = start_php_restart_daemon(&paths).await?;
    let readiness_gate = Utf8PathBuf::from(format!(
        "{}.readiness-gate",
        paths.worker_root_config("8.5")
    ));
    let result: Result<()> = async {
        let startup = wait_for_job(&database, |job| job.kind == "reconcile").await?;
        ensure!(startup.status == JobStatus::Succeeded, "{startup:?}");
        let workers = ["8.4", "8.4+redis"].map(|key| paths.worker_runtime_metadata(key));
        let original_pids = workers.iter().map(|path| required_runtime_metadata_pid(path))
            .collect::<Result<Vec<_>>>()?;
        fs::write_sensitive_file(&readiness_gate, "")?;
        let blocker = daemon::submit_job(paths.clone(), "restart", "resource:php:8.5").await?;
        let pending = daemon::submit_job(paths.clone(), "restart", "resource:php:8.4").await?;
        assert_eq!(
            database.job(&blocker.id)?.context("missing blocking restart")?.status,
            JobStatus::Running
        );
        database.record_managed_resource_tracks_removal_intent(&["php", "frankenphp"].map(
            |resource_name| ManagedResourceTrackRemovalInput {
                resource_name,
                track: "8.4",
                prune: false,
                force: true,
            },
        ))?;
        fs::remove_file(&readiness_gate)?;
        let blocker = wait_for_job(&database, |job| job.id == blocker.id).await?;
        assert_eq!(blocker.status, JobStatus::Succeeded, "{blocker:?}");
        let skipped = wait_for_job(&database, |job| job.id == pending.id).await?;
        let refusal = daemon::submit_job(paths.clone(), "restart", "resource:php:8.4").await;
        let Err(DaemonError::DaemonRejected { message }) = refusal else {
            bail!("expected the daemon to refuse the PHP restart, got {refusal:?}; queued job: {skipped:?}");
        };
        assert_eq!(skipped.status, JobStatus::Succeeded, "{skipped:?}");
        assert_debug_snapshot!((skipped.summary, message), @r#"
        (
            Some(
                "Restart of php track 8.4 skipped because the track is no longer installed",
            ),
            "Managed Resource `php` track `8.4` is not installed",
        )
        "#);
        assert_eq!(
            database.recent_jobs()?.iter().filter(|job| job.kind == "restart").count(),
            2
        );
        assert!(database.unresolved_job_failures()?.is_empty());
        let runtime_states = database.runtime_observed_states()?;
        for (worker, original_pid) in workers.iter().zip(original_pids) {
            assert_eq!(required_runtime_metadata_pid(worker)?, original_pid);
            assert!(process_is_alive(original_pid)?);
        }
        for subject in [
            RuntimeSubject::PhpWorker { php_track: "8.4".to_owned() },
            RuntimeSubject::PhpRuntimeWorker { php_runtime_key: "8.4+redis".to_owned() },
        ] {
            assert!(runtime_states.iter().any(|state|
                state.subject == subject && state.status == RuntimeObservedStatus::Running
            ), "{runtime_states:?}");
        }
        Ok(())
    }
    .await;
    let release = fs::remove_file_if_exists(&readiness_gate);
    let shutdown = daemon.shutdown().await;
    let cleanup = guard.cleanup().await;
    result?;
    release?;
    shutdown?;
    cleanup?;
    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_stops_before_workers_when_caddy_is_missing() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let release_path = tempdir.path().join("fake-frankenphp-release");
    let fake_frankenphp = release_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp)?;

    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &release_path,
    )?;
    seed_runtime_ports(&paths, &mut database, &[])?;
    drop(database);

    let summary = daemon::gateway::reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

    assert_eq!(summary, "Gateway runtime skipped; Caddy is not installed");
    assert!(!paths.gateway_runtime_metadata().exists());
    assert!(!paths.worker_runtime_metadata("8.4").exists());

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_rejects_invalid_caddy_two_without_fallback() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let caddy_release = tempdir.path().join("fake-caddy-3-release");
    let invalid_caddy_release = tempdir.path().join("invalid-caddy-2-release");
    let frankenphp_release = tempdir.path().join("fake-frankenphp-release");

    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;

    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "3",
        "fake-caddy-3-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "invalid-caddy-2-pv1",
        &invalid_caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &frankenphp_release,
    )?;
    seed_runtime_ports(&paths, &mut database, &[])?;
    drop(database);

    let result = daemon::gateway::reconcile_gateway_runtimes(&paths, &gateway_listeners).await;

    assert!(matches!(
        result,
        Err(DaemonError::Resources(
            resources::ResourcesError::InvalidArtifactLayout { resource, .. }
        )) if resource == "caddy"
    ));
    assert!(!paths.gateway_runtime_metadata().exists());
    assert!(!paths.worker_runtime_metadata("8.4").exists());

    runtime_guard.cleanup().await?;

    Ok(())
}

type FreshStartupFailure = fn(&Result<String, DaemonError>) -> bool;

#[tokio::test]
async fn gateway_reconciliation_rolls_back_after_fresh_startup_failure() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let rows: [(&str, GatewayListeners, &Limit, FreshStartupFailure); 2] = [
        (
            "admin startup",
            GatewayListeners::Nothing,
            &RUNTIME_ADMIN_READINESS_TIMEOUT,
            |result| {
                matches!(
                    result,
                    Err(DaemonError::CaddyAdmin(
                        CaddyAdminError::AdminReadinessTimedOut { .. }
                    ))
                )
            },
        ),
        // The admin wait has its own name, so the advance lands only once it has passed.
        (
            "service readiness",
            GatewayListeners::AdminOnly,
            &RUNTIME_START_READINESS_TIMEOUT,
            |result| matches!(result, Err(DaemonError::ReadinessTimedOut { .. })),
        ),
    ];

    for (name, fake_listeners, limit, failed) in rows {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
        let caddy_release = tempdir.path().join("fake-caddy-release");
        let previous_root_config = "previous gateway config\n";

        pv_fake::install_with_settings(
            &caddy_release.join("bin/caddy"),
            Persona::Caddy,
            FakeSettings {
                gateway_listeners: fake_listeners,
                ..FakeSettings::default()
            },
        )?;
        let mut database = Database::open(&paths)?;
        database.record_managed_resource_track_installed(
            "caddy",
            "2",
            "fake-caddy-pv1",
            &caddy_release,
        )?;
        seed_runtime_ports(&paths, &mut database, &[])?;
        drop(database);
        fs::write_sensitive_file(&paths.gateway_root_config(), previous_root_config)?;

        let result = reconcile_past(
            limit,
            daemon::gateway::reconcile_gateway_runtimes(&paths, &gateway_listeners),
        )
        .await?;

        assert!(failed(&result), "{name}: {result:?}");
        assert_eq!(
            fs::read_to_string(&paths.gateway_root_config())?,
            previous_root_config,
            "{name}"
        );
        assert!(!paths.gateway_runtime_metadata().exists(), "{name}");

        runtime_guard.cleanup().await?;
    }

    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "regression tests spawn a nested test process to control inherited env without unsafe mutation"
)]
type TestProcessCommand = std::process::Command;

#[tokio::test]
async fn gateway_reconciliation_starts_gateway_and_one_worker_per_php_track() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let release_path = tempdir.path().join("fake-frankenphp-release");
    let decoy_release_path = tempdir.path().join("fake-frankenphp-83-release");
    let fake_frankenphp = release_path.join("bin/frankenphp");
    let decoy_frankenphp = decoy_release_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp)?;
    write_fake_frankenphp(&decoy_frankenphp)?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: None,
    })?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.3",
        "fake-frankenphp-83-pv1",
        &decoy_release_path,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &release_path,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);

    let summary = reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

    assert_eq!(summary, GATEWAY_RECONCILIATION_SUMMARY);
    assert!(paths.gateway_runtime_metadata().exists());
    assert!(paths.worker_runtime_metadata("8.4").exists());

    let database = Database::open(&paths)?;
    assert_runtime_states_snapshot(
        "gateway_reconciliation_starts_gateway_and_one_worker_per_php_track",
        database.runtime_observed_states()?,
    )?;
    assert_worker_command(&paths, "8.4", &fake_frankenphp)?;

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_recovers_after_bounded_worker_wave_is_cancelled() -> Result<()> {
    let gateway_listeners = std::sync::Arc::new(crate::host::test_gateway_listeners()?);
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let track = "8.4";
    let extension_sets = [
        Vec::new(),
        vec!["redis"],
        vec!["xdebug"],
        vec!["apcu"],
        vec!["redis", "xdebug"],
    ];
    let mut runtime_keys = extension_sets
        .iter()
        .map(|extensions| {
            state::php_runtime_key(
                track,
                &extensions
                    .iter()
                    .map(|extension| (*extension).to_owned())
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    runtime_keys.sort();
    let hostnames = [
        "acme.test",
        "api.acme.test",
        "broken.test",
        "changed.acme.test",
        "other.test",
    ];
    let mut database = Database::open(&paths)?;
    let ports = available_loopback_ports(runtime_keys.len() + 2)?;
    for (index, (extensions, hostname)) in extension_sets.iter().zip(hostnames).enumerate() {
        let extensions = extensions.join(", ");
        let project_root = create_project_with_config(
            tempdir.path(),
            &format!("project-{index}"),
            &format!("php:\n  version: \"{track}\"\n  extensions: [{extensions}]\n"),
        )?;
        database.link_project(LinkProjectInput {
            path: project_root.clone(),
            original_path: project_root.clone(),
            primary_hostname: hostname.to_owned(),
            config_path: project_root.join("pv.yml"),
            desired_php_track: Some(track.to_owned()),
        })?;
    }
    drop(database);
    let release_path =
        seed_installed_php_with_extensions(&paths, track, &["apcu", "redis", "xdebug"])?;
    seed_installed_frankenphp_with_extensions(
        &paths,
        track,
        &release_path,
        &["apcu", "redis", "xdebug"],
    )?;
    write_fake_frankenphp(&release_path.join("bin/frankenphp"))?;
    let mut database = Database::open(&paths)?;
    let worker_ports = runtime_keys
        .iter()
        .zip(&ports[2..])
        .map(|(runtime_key, port)| (runtime_key.as_str(), *port))
        .collect::<Vec<_>>();
    seed_runtime_ports(&paths, &mut database, &worker_ports)?;
    drop(database);
    ensure_fake_caddy(&paths)?;

    let gates = runtime_keys
        .iter()
        .map(|track| {
            Utf8PathBuf::from(format!(
                "{}.readiness-gate",
                paths.worker_root_config(track)
            ))
        })
        .collect::<Vec<_>>();
    let probes = runtime_keys
        .iter()
        .map(|track| {
            Utf8PathBuf::from(format!(
                "{}.readiness-probed",
                paths.worker_root_config(track)
            ))
        })
        .collect::<Vec<_>>();
    for gate in &gates {
        fs::write_sensitive_file(gate, "wait\n")?;
    }

    let reconciliation_paths = paths.clone();
    let reconciliation_gateway_listeners = std::sync::Arc::clone(&gateway_listeners);
    let mut reconciliation = tokio::spawn(async move {
        reconcile_gateway_runtimes(&reconciliation_paths, &reconciliation_gateway_listeners).await
    });
    let mut reconciliation_completed = false;
    let inspection = async {
        tokio::select! {
            result = &mut reconciliation => {
                reconciliation_completed = true;
                bail!("worker readiness reconciliation finished before the first wave was gated: {result:#?}");
            }
            result = wait_for_existing_path_count(&probes, 4) => result?,
        }

        ensure!(
            runtime_keys[..4]
                .iter()
                .all(|runtime_key| paths.worker_runtime_metadata(runtime_key).exists()),
            "first worker wave did not publish all runtime records"
        );
        ensure!(
            !paths.worker_runtime_metadata(&runtime_keys[4]).exists(),
            "fifth worker started before a first-wave slot opened"
        );
        ensure!(!probes[4].exists(), "fifth worker probed too early");
        ensure!(!paths.gateway_runtime_metadata().exists(), "Gateway started before workers");
        fs::remove_file(&gates[0])?;
        tokio::select! {
            result = &mut reconciliation => {
                reconciliation_completed = true;
                bail!("worker reconciliation finished with siblings still gated: {result:#?}");
            }
            result = wait_for_existing_path_count(&probes, 5) => result?,
        }
        let worker_pids = runtime_keys
            .iter()
            .map(|runtime_key| {
                required_runtime_metadata_pid(&paths.worker_runtime_metadata(runtime_key))
            })
            .collect::<Result<Vec<_>>>()?;
        for (index, runtime_key) in runtime_keys.iter().enumerate() {
            let metadata: Value = serde_json::from_str(&fs::read_to_string(
                &paths.worker_runtime_metadata(runtime_key),
            )?)?;
            if index == 0 {
                ensure!(metadata["replacement_required"] != true);
                ensure!(metadata["applied_config_fingerprint"].is_string());
            } else {
                ensure!(metadata["replacement_required"] == true);
                ensure!(metadata["applied_config_fingerprint"].is_null());
            }
        }

        Ok::<_, anyhow::Error>(worker_pids)
    }
    .await;
    if reconciliation_completed {
        inspection?;
        bail!("worker readiness reconciliation finished before inspection completed");
    }
    reconciliation.abort();
    let cancellation = reconciliation.await;
    let worker_pids = inspection?;
    let cancellation = match cancellation {
        Ok(result) => bail!("worker readiness reconciliation was not cancelled: {result:?}"),
        Err(error) => error,
    };
    assert!(cancellation.is_cancelled());
    for gate in gates.iter().skip(1) {
        fs::remove_file(gate)?;
    }
    assert!(!paths.gateway_runtime_metadata().exists());

    let summary = real::timeout(
        Duration::from_secs(10),
        reconcile_gateway_runtimes(&paths, &gateway_listeners),
    )
    .await
    .context("cancelled worker readiness reconciliation did not recover")??;
    assert_eq!(summary, GATEWAY_RECONCILIATION_SUMMARY);
    for (index, (runtime_key, worker_pid)) in runtime_keys.iter().zip(&worker_pids).enumerate() {
        let recovered_pid =
            required_runtime_metadata_pid(&paths.worker_runtime_metadata(runtime_key))?;
        if index == 0 {
            assert_eq!(recovered_pid, *worker_pid);
        } else {
            assert_ne!(recovered_pid, *worker_pid);
        }
        let metadata: Value = serde_json::from_str(&fs::read_to_string(
            &paths.worker_runtime_metadata(runtime_key),
        )?)?;
        assert_ne!(metadata["replacement_required"], true);
        assert!(metadata["applied_config_fingerprint"].is_string());
    }

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    for runtime_key in runtime_keys {
        stop_runtime(&paths.worker_runtime_metadata(&runtime_key)).await?;
    }

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_move_accepts_prior_proof_after_artifact_change() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let moving_root = create_project_with_config(tempdir.path(), "moving", "php: \"8.4\"\n")?;
    let peer_root = create_project_with_config(tempdir.path(), "peer", "php: \"8.4\"\n")?;
    link_project_record(&paths, &moving_root, "acme.test", Some("8.4"))?;
    link_project_record(&paths, &peer_root, "api.acme.test", Some("8.4"))?;
    let caddy_release = tempdir.path().join("caddy");
    let source_release = tempdir.path().join("frankenphp-84");
    let replaced_release = tempdir.path().join("frankenphp-84b");
    let destination_release = tempdir.path().join("frankenphp-85");
    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    write_fake_frankenphp(&source_release.join("bin/frankenphp"))?;
    write_fake_frankenphp(&replaced_release.join("bin/frankenphp"))?;
    write_fake_frankenphp(&destination_release.join("bin/frankenphp"))?;
    let ports = available_loopback_ports(4)?;
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-84-pv1",
        &source_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.5",
        "fake-85-pv1",
        &destination_release,
    )?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[("8.4", ports[2]), ("8.5", ports[3])],
    )?;
    let moving = database
        .projects()?
        .into_iter()
        .find(|project| project.path == moving_root)
        .ok_or_else(|| anyhow::anyhow!("missing moving Project"))?;
    drop(database);
    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let file_name = format!("{}.Caddyfile", moving.id);
    let source_fragment = paths.worker_projects_config_dir("8.4").join(&file_name);
    let gateway_fragment = paths.gateway_projects_config_dir().join(&file_name);
    let previous_gateway = fs::read_to_string(&gateway_fragment)?;

    Database::open(&paths)?.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-84b-pv1",
        &replaced_release,
    )?;
    fs::write_sensitive_file(&moving.config_path, "php: \"8.5\"\n")?;

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let moved_worker_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    assert!(process_is_alive(moved_worker_pid)?);
    assert!(!source_fragment.exists());
    let destination_fragment = paths.worker_projects_config_dir("8.5").join(&file_name);
    assert!(destination_fragment.exists());
    assert_ne!(fs::read_to_string(&gateway_fragment)?, previous_gateway);
    assert!(process_is_alive(required_runtime_metadata_pid(
        &paths.gateway_runtime_metadata()
    )?)?);

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.5")).await?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_runtime_move_to_a_missing_track_keeps_the_source() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let moving_root = create_project_with_config(tempdir.path(), "moving", "php: \"8.4\"\n")?;
    let peer_root = create_project_with_config(tempdir.path(), "peer", "php: \"8.4\"\n")?;
    link_project_record(&paths, &moving_root, "acme.test", Some("8.4"))?;
    link_project_record(&paths, &peer_root, "api.acme.test", Some("8.4"))?;
    let caddy_release = tempdir.path().join("caddy");
    let source_release = tempdir.path().join("frankenphp-84");
    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    write_fake_frankenphp(&source_release.join("bin/frankenphp"))?;
    let ports = available_loopback_ports(4)?;
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-84-pv1",
        &source_release,
    )?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[("8.4", ports[2]), ("8.5", ports[3])],
    )?;
    let moving = database
        .projects()?
        .into_iter()
        .find(|project| project.path == moving_root)
        .ok_or_else(|| anyhow::anyhow!("missing moving Project"))?;
    drop(database);
    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let source_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    let file_name = format!("{}.Caddyfile", moving.id);
    let source_fragment = paths.worker_projects_config_dir("8.4").join(&file_name);
    let gateway_fragment = paths.gateway_projects_config_dir().join(&file_name);
    let previous_source = format!(
        "# preserved source site\n{}",
        fs::read_to_string(&source_fragment)?
    );
    fs::write_sensitive_file(&source_fragment, &previous_source)?;
    fs::write_sensitive_file(&moving.config_path, "php: [\n")?;
    let validation_error = project_config_error(&moving_root)?;
    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    assert_eq!(fs::read_to_string(&source_fragment)?, previous_source);
    assert_project_error(&paths, &moving.id, &validation_error)?;
    let previous_gateway = fs::read_to_string(&gateway_fragment)?;
    fs::write_sensitive_file(&moving.config_path, "php: \"8.5\"\n")?;

    let missing_destination = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    assert!(matches!(
        missing_destination,
        Err(DaemonError::UnexpectedProtocolResponse { .. })
    ));
    assert_eq!(fs::read_to_string(&source_fragment)?, previous_source);
    assert_eq!(fs::read_to_string(&gateway_fragment)?, previous_gateway);
    assert!(process_is_alive(source_pid)?);
    assert_project_error(&paths, &moving.id, &validation_error)?;
    let peer = Database::open(&paths)?
        .project_by_path(&peer_root)?
        .context("peer Project")?;
    assert_active_php_route(
        &paths,
        &peer,
        ("8.4", ports[2]),
        Some("api.acme.test"),
        Some("api.acme.test"),
    )?;
    assert!(
        !paths
            .worker_projects_config_dir("8.5")
            .join(&file_name)
            .exists()
    );

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn failed_worker_readiness_does_not_cancel_siblings_or_reload_gateway() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let track = "8.4";
    let base_project =
        create_project_with_config(tempdir.path(), "base", "php:\n  version: \"8.4\"\n")?;
    let peer_project = create_project_with_config(tempdir.path(), "peer", "php: \"8.4\"\n")?;
    let redis_project = create_project_with_config(
        tempdir.path(),
        "redis",
        "php:\n  version: \"8.4\"\n  extensions: [redis]\n",
    )?;
    let xdebug_project = create_project_with_config(
        tempdir.path(),
        "xdebug",
        "php:\n  version: \"8.4\"\n  extensions: [xdebug]\n",
    )?;
    link_project_record(&paths, &base_project, "acme.test", Some(track))?;
    link_project_record(&paths, &peer_project, "old.acme.test", Some(track))?;
    let base_record = Database::open(&paths)?
        .projects()?
        .into_iter()
        .find(|project| project.path == base_project)
        .ok_or_else(|| anyhow::anyhow!("missing base Project"))?;
    let peer_record = Database::open(&paths)?
        .projects()?
        .into_iter()
        .find(|project| project.path == peer_project)
        .ok_or_else(|| anyhow::anyhow!("missing peer Project"))?;

    let release_path = seed_installed_php_with_extensions(&paths, track, &["redis", "xdebug"])?;
    seed_installed_frankenphp_with_extensions(&paths, track, &release_path, &["redis", "xdebug"])?;
    write_fake_frankenphp(&release_path.join("bin/frankenphp"))?;
    ensure_fake_caddy(&paths)?;

    let base_runtime_key = state::php_runtime_key(track, &[])?;
    let redis_runtime_key = state::php_runtime_key(track, &["redis".to_owned()])?;
    let xdebug_runtime_key = state::php_runtime_key(track, &["xdebug".to_owned()])?;
    let ports = available_loopback_ports(5)?;
    let mut database = Database::open(&paths)?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[
            (&base_runtime_key, ports[2]),
            (&redis_runtime_key, ports[3]),
            (&xdebug_runtime_key, ports[4]),
        ],
    )?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let gateway_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    let base_worker_pid =
        required_runtime_metadata_pid(&paths.worker_runtime_metadata(&base_runtime_key))?;
    let gateway_root = read_test_bytes(paths.gateway_root_config())?;
    let gateway_load_count = fake_admin_load_bodies(&paths.gateway_root_config())?.len();

    let source_fragment = paths
        .worker_projects_config_dir(&base_runtime_key)
        .join(format!("{}.Caddyfile", base_record.id));
    let peer_fragment = paths
        .worker_projects_config_dir(&base_runtime_key)
        .join(format!("{}.Caddyfile", peer_record.id));
    let old_source_content = fs::read_to_string(&source_fragment)?;
    fs::write_sensitive_file(
        &base_record.config_path,
        "php:\n  version: \"8.4\"\n  extensions: [xdebug]\n",
    )?;
    link_project_record(&paths, &peer_project, "new.acme.test", Some(track))?;
    link_project_record(&paths, &redis_project, "api.acme.test", Some(track))?;
    link_project_record(&paths, &xdebug_project, "other.test", Some(track))?;
    let redis_failure_marker = Utf8PathBuf::from(format!(
        "{}.readiness-fail",
        paths.worker_root_config(&redis_runtime_key)
    ));
    fs::write_sensitive_file(&redis_failure_marker, "fail\n")?;

    let xdebug_gate = Utf8PathBuf::from(format!(
        "{}.readiness-gate",
        paths.worker_root_config(&xdebug_runtime_key)
    ));
    let xdebug_probe = Utf8PathBuf::from(format!(
        "{}.readiness-probed",
        paths.worker_root_config(&xdebug_runtime_key)
    ));
    fs::write_sensitive_file(&xdebug_gate, "wait\n")?;
    let release_sibling_after_failure = async {
        real::timeout(Duration::from_secs(5), async {
            loop {
                let redis_failed = Database::open(&paths)?
                    .runtime_observed_states()?
                    .iter()
                    .any(|record| {
                        record.subject
                            == RuntimeSubject::PhpRuntimeWorker {
                                php_runtime_key: redis_runtime_key.clone(),
                            }
                            && record.status == RuntimeObservedStatus::Failed
                    });
                if redis_failed && xdebug_probe.exists() {
                    fs::remove_file(&xdebug_gate)?;
                    return Ok::<(), Error>(());
                }
                clock::poll(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("failing sibling did not finish while xdebug was gated")?
    };
    let (result, release_result) = tokio::join!(
        reconcile_gateway_runtimes(&paths, &gateway_listeners),
        release_sibling_after_failure,
    );
    release_result?;
    let xdebug_worker_pid =
        required_runtime_metadata_pid(&paths.worker_runtime_metadata(&xdebug_runtime_key))?;
    let gateway_still_running = process_is_alive(gateway_pid)?;
    let base_worker_still_running = process_is_alive(base_worker_pid)?;
    let xdebug_worker_running = process_is_alive(xdebug_worker_pid)?;
    let xdebug_metadata: Value = serde_json::from_str(&fs::read_to_string(
        &paths.worker_runtime_metadata(&xdebug_runtime_key),
    )?)?;
    let xdebug_status = Database::open(&paths)?
        .runtime_observed_states()?
        .into_iter()
        .find(|record| {
            record.subject
                == RuntimeSubject::PhpRuntimeWorker {
                    php_runtime_key: xdebug_runtime_key.clone(),
                }
        })
        .map(|record| record.status);
    let gateway_pid_after = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    let gateway_root_after = read_test_bytes(paths.gateway_root_config())?;
    let gateway_load_count_after = fake_admin_load_bodies(&paths.gateway_root_config())?.len();
    let redis_runtime_removed = !paths.worker_runtime_metadata(&redis_runtime_key).exists()
        && !paths.worker_runtime_metadata(&redis_runtime_key).exists();

    let source_content_after_failure = if source_fragment.exists() {
        Some(fs::read_to_string(&source_fragment)?)
    } else {
        None
    };
    let peer_content_after_failure = fs::read_to_string(&peer_fragment)?;
    stop_recorded_runtime_preserving_files(&paths, &paths.gateway_runtime_metadata()).await?;
    let verified_gateway_root = fs::read_to_string(&paths.gateway_root_config())?;
    fs::write_sensitive_file(
        &paths.gateway_root_config(),
        &format!("{verified_gateway_root}# unverified change\n"),
    )?;
    let unverified_failure = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    assert!(matches!(
        unverified_failure,
        Err(DaemonError::UnexpectedProtocolResponse { .. })
    ));
    wait_for_process_exit(gateway_pid).await?;
    // A failed worker with unprovable prior bytes and no live Gateway restarts the Gateway
    // from the desired plan instead of leaving it dead; the tampered bytes are never loaded.
    let restarted_gateway_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    assert_ne!(restarted_gateway_pid, gateway_pid);
    assert!(process_is_alive(restarted_gateway_pid)?);
    assert!(!fs::read_to_string(&paths.gateway_root_config())?.contains("# unverified change"));
    assert_eq!(fs::read_to_string(&source_fragment)?, old_source_content);

    fs::write_sensitive_file(&paths.gateway_root_config(), &verified_gateway_root)?;
    let recovery_failure = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    assert!(matches!(
        recovery_failure,
        Err(DaemonError::UnexpectedProtocolResponse { .. })
    ));
    let recovered_gateway_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    assert_ne!(recovered_gateway_pid, gateway_pid);
    assert!(process_is_alive(recovered_gateway_pid)?);
    assert_eq!(
        fs::read_to_string(&paths.gateway_root_config())?,
        verified_gateway_root
    );
    // The restarted Gateway is verifiably running the desired config, so normal hygiene
    // applies: the stale fragment of the moved project is collected instead of retained.
    assert!(!source_fragment.exists());
    assert_eq!(
        required_runtime_metadata_pid(&paths.worker_runtime_metadata(&xdebug_runtime_key))?,
        xdebug_worker_pid
    );
    assert!(
        Database::open(&paths)?
            .runtime_observed_states()?
            .iter()
            .any(|record| {
                record.subject == RuntimeSubject::Gateway
                    && record.status == RuntimeObservedStatus::Running
            })
    );

    fs::remove_file(&redis_failure_marker)?;
    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    assert!(!source_fragment.exists());
    let committed_peer_content = fs::read_to_string(&peer_fragment)?;
    assert!(process_is_alive(base_worker_pid)?);
    assert_eq!(
        required_runtime_metadata_pid(&paths.worker_runtime_metadata(&xdebug_runtime_key))?,
        xdebug_worker_pid
    );
    stop_runtime(&paths.worker_runtime_metadata(&redis_runtime_key)).await?;
    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata(&base_runtime_key)).await?;
    stop_runtime(&paths.worker_runtime_metadata(&xdebug_runtime_key)).await?;

    assert!(
        matches!(
        &result,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason.contains(&format!("php-worker-{redis_runtime_key}"))
        ),
        "unexpected worker failure: {result:?}"
    );
    assert!(gateway_still_running);
    assert!(base_worker_still_running);
    assert!(xdebug_worker_running);
    assert!(xdebug_metadata["applied_config_fingerprint"].is_string());
    assert_ne!(xdebug_metadata["replacement_required"], true);
    assert_eq!(xdebug_status, Some(RuntimeObservedStatus::Running));
    assert_eq!(gateway_pid_after, gateway_pid);
    assert_eq!(gateway_root_after, gateway_root);
    assert_eq!(gateway_load_count_after, gateway_load_count);
    assert!(redis_runtime_removed);
    assert_eq!(
        source_content_after_failure.as_deref(),
        Some(old_source_content.as_str())
    );
    assert!(!peer_content_after_failure.contains("old.acme.test"));
    assert!(peer_content_after_failure.contains("new.acme.test"));
    assert!(!committed_peer_content.contains("old.acme.test"));
    assert!(committed_peer_content.contains("new.acme.test"));

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_starts_gateway_without_linked_projects() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let release_path = tempdir.path().join("fake-frankenphp-release");
    let fake_frankenphp = release_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp)?;

    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &release_path,
    )?;
    seed_runtime_ports(&paths, &mut database, &[])?;
    drop(database);

    let summary = reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

    assert_eq!(summary, GATEWAY_RECONCILIATION_SUMMARY);
    assert!(paths.gateway_runtime_metadata().exists());
    assert!(!paths.worker_runtime_metadata("8.4").exists());

    stop_runtime(&paths.gateway_runtime_metadata()).await?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn fresh_runtime_exit_is_reported_before_the_readiness_timeout() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    for runtime in ["gateway", "php-worker-8.4"] {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
        let release = tempdir.path().join("fast-exit-release");
        let go = tempdir.path().join("exit");
        let ports = available_loopback_ports(3)?;
        let mut database = Database::open(&paths)?;
        let metadata_path = if runtime == "gateway" {
            write_fast_exit_runtime(&release.join("bin/caddy"), &go)?;
            database.record_managed_resource_track_installed(
                "caddy",
                "2",
                "fast-exit-caddy-pv1",
                &release,
            )?;
            seed_runtime_ports(&paths, &mut database, &[])?;
            paths.gateway_runtime_metadata()
        } else {
            let project_root = tempdir.path().join("acme");
            write_fast_exit_runtime(&release.join("bin/frankenphp"), &go)?;
            create_project(&project_root, "php: \"8.4\"\nroot: public\n")?;
            database.link_project(LinkProjectInput {
                path: project_root.clone(),
                original_path: project_root.clone(),
                primary_hostname: "acme.test".to_owned(),
                config_path: project_root.join("pv.yml"),
                desired_php_track: Some("8.4".to_owned()),
            })?;
            database.record_managed_resource_track_installed(
                "frankenphp",
                "8.4",
                "fast-exit-frankenphp-pv1",
                &release,
            )?;
            seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
            paths.worker_runtime_metadata("8.4")
        };
        drop(database);

        let (result, ()) = real::timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                async {
                    Ok::<_, Error>(reconcile_gateway_runtimes(&paths, &gateway_listeners).await)
                },
                release_fast_exit_runtime(&metadata_path, &go),
            )
        })
        .await
        .with_context(|| {
            format!("reconciliation waited for the readiness timeout after {runtime} exited")
        })??;

        assert!(
            matches!(
                &result,
                Err(DaemonError::UnexpectedProtocolResponse { reason })
                    if reason.contains(&format!("runtime `{runtime}` exited before readiness was verified"))
            ),
            "unexpected {runtime} exit result: {result:?}"
        );
        assert!(!metadata_path.exists(), "{runtime}");
        assert!(!paths.gateway_runtime_metadata().exists(), "{runtime}");

        runtime_guard.cleanup().await?;
    }

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_restores_generated_files_after_env_only_edit() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let frankenphp_release = tempdir.path().join("fake-frankenphp-release");

    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;
    let mut database = Database::open(&paths)?;
    let project = database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &frankenphp_release,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let first_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let first_worker_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?
        .ok_or_else(|| anyhow::anyhow!("expected worker runtime metadata"))?;
    let gateway_validations = fake_validator_spawns(&paths.gateway_root_config())?;
    let worker_validations = fake_validator_spawns(&paths.worker_root_config("8.4"))?;

    fs::write_sensitive_file(
        &project_root.join("pv.yml"),
        r#"php: "8.4"
root: public
env:
  APP_URL: "${url}"
"#,
    )?;

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let second_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let second_worker_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?
        .ok_or_else(|| anyhow::anyhow!("expected worker runtime metadata"))?;
    let gateway_metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.gateway_runtime_metadata())?)?;
    let worker_metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.worker_runtime_metadata("8.4"))?)?;
    let edited_gateway_root = "# externally edited generated Gateway config\n";
    let edited_worker_root = "# externally edited generated worker config\n";
    let gateway_fragment_path = paths
        .gateway_projects_config_dir()
        .join(format!("{}.Caddyfile", project.project.id));
    let worker_fragment_path = paths
        .worker_projects_config_dir("8.4")
        .join(format!("{}.Caddyfile", project.project.id));
    let edited_gateway_fragment = "# externally edited generated Gateway fragment\n";
    let edited_worker_fragment = "# externally edited generated worker fragment\n";
    fs::write_sensitive_file(&paths.gateway_root_config(), edited_gateway_root)?;
    fs::write_sensitive_file(&paths.worker_root_config("8.4"), edited_worker_root)?;
    fs::write_sensitive_file(&gateway_fragment_path, edited_gateway_fragment)?;
    fs::write_sensitive_file(&worker_fragment_path, edited_worker_fragment)?;
    let defaults = php_track_defaults(&paths, "8.4")?;
    fs::remove_file(defaults.php_ini())?;
    fs::delete_dir_all(defaults.conf_dir())?;

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let third_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let third_worker_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?
        .ok_or_else(|| anyhow::anyhow!("expected worker runtime metadata"))?;

    let restored_php_ini = fs::read_to_string(defaults.php_ini());
    let restored_conf_dir = fs::path_is_directory(defaults.conf_dir());
    fs::remove_file_if_exists(defaults.php_ini())?;
    fs::ensure_user_dir(defaults.php_ini())?;
    let invalid_defaults_result = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    let runtime_states = Database::open(&paths)?.runtime_observed_states()?;

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;

    assert_eq!(second_gateway_pid, first_gateway_pid);
    assert_eq!(second_worker_pid, first_worker_pid);
    assert_eq!(third_gateway_pid, first_gateway_pid);
    assert_eq!(third_worker_pid, first_worker_pid);
    assert_eq!(
        fake_validator_spawns(&paths.gateway_root_config())?,
        gateway_validations
    );
    assert_eq!(
        fake_validator_spawns(&paths.worker_root_config("8.4"))?,
        worker_validations
    );
    assert!(fake_admin_load_bodies(&paths.gateway_root_config())?.is_empty());
    assert!(fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.is_empty());
    assert_ne!(
        fs::read_to_string(&paths.gateway_root_config())?,
        edited_gateway_root
    );
    assert_ne!(
        fs::read_to_string(&paths.worker_root_config("8.4"))?,
        edited_worker_root
    );
    assert_ne!(
        fs::read_to_string(&gateway_fragment_path)?,
        edited_gateway_fragment
    );
    assert_ne!(
        fs::read_to_string(&worker_fragment_path)?,
        edited_worker_fragment
    );
    assert!(gateway_metadata["applied_config_fingerprint"].is_string());
    assert!(worker_metadata["applied_config_fingerprint"].is_string());
    assert_ne!(gateway_metadata["replacement_required"], true);
    assert_ne!(worker_metadata["replacement_required"], true);
    assert_eq!(restored_php_ini?, PHP_TRACK_DEFAULT_INI);
    assert!(restored_conf_dir?);
    let Err(DaemonError::State(StateError::Filesystem { path, .. })) = invalid_defaults_result
    else {
        bail!("expected invalid PHP defaults path, got {invalid_defaults_result:?}");
    };
    assert_eq!(path, defaults.php_ini());
    let worker_status = runtime_states
        .iter()
        .find(|record| matches!(&record.subject, RuntimeSubject::PhpWorker { php_track } if php_track == "8.4"))
        .map(|record| record.status);
    assert_eq!(worker_status, Some(RuntimeObservedStatus::Failed));

    runtime_guard.cleanup().await?;

    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn unchanged_gateway_config_is_rehardened() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let frankenphp_release = tempdir.path().join("fake-frankenphp-release");
    let caddy_executable = caddy_release.join("bin/caddy");

    write_fake_caddy(&caddy_executable)?;
    write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;
    create_project(&project_root, "php: \"8.4\"\nroot: public\n")?;
    let mut database = Database::open(&paths)?;
    let project = database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &frankenphp_release,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let first_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let root_config = paths.gateway_root_config();
    let fragments_dir = paths.gateway_projects_config_dir();
    let fragment = fragments_dir.join(format!("{}.Caddyfile", project.project.id));
    let gateway_dir = root_config
        .parent()
        .ok_or_else(|| anyhow::anyhow!("expected Gateway config parent"))?;
    let root_bytes = read_test_bytes(root_config.clone())?;
    let fragment_bytes = read_test_bytes(fragment.clone())?;
    let sentinel = fragments_dir.join("notes.txt");
    fs::write_sensitive_file(&sentinel, "preserve me\n")?;
    let sentinel_bytes = read_test_bytes(sentinel.clone())?;
    let validation_count = fake_validator_spawns(&root_config)?;

    set_test_mode(&root_config, 0o644)?;
    set_test_mode(&fragment, 0o644)?;
    set_test_mode(gateway_dir, 0o755)?;
    set_test_mode(&fragments_dir, 0o755)?;
    write_failing_validator(&caddy_executable)?;

    let result = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    let second_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let root_after = read_test_bytes(root_config.clone())?;
    let fragment_after = read_test_bytes(fragment.clone())?;
    let validations_after = fake_validator_spawns(&root_config)?;
    let sentinel_after = if sentinel.exists() {
        Some(read_test_bytes(sentinel)?)
    } else {
        None
    };
    let admin_loads = fake_admin_load_bodies(&root_config)?;

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;

    assert_eq!(result?, GATEWAY_RECONCILIATION_SUMMARY);
    assert_eq!(second_gateway_pid, first_gateway_pid);
    assert_eq!(root_after, root_bytes);
    assert_eq!(fragment_after, fragment_bytes);
    assert_eq!(sentinel_after, Some(sentinel_bytes));
    assert_eq!(test_mode(&root_config)?, 0o600);
    assert_eq!(test_mode(&fragment)?, 0o600);
    assert_eq!(test_mode(gateway_dir)?, 0o700);
    assert_eq!(test_mode(&fragments_dir)?, 0o700);
    assert_eq!(validations_after, validation_count);
    assert!(admin_loads.is_empty());

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn targeted_project_reconciliation_touches_only_old_and_new_workers() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let acme = create_project_with_config(tempdir.path(), "acme", "php: \"8.4\"\nroot: public\n")?;
    let other = create_project_with_config(tempdir.path(), "other", "php: \"8.4\"\n")?;
    let unrelated = create_project_with_config(tempdir.path(), "api", "php: \"8.3\"\n")?;
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let frankenphp_83_release = tempdir.path().join("fake-frankenphp-83-release");
    let frankenphp_84_release = tempdir.path().join("fake-frankenphp-84-release");
    let frankenphp_85_release = tempdir.path().join("fake-frankenphp-85-release");
    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    for release in [
        &frankenphp_83_release,
        &frankenphp_84_release,
        &frankenphp_85_release,
    ] {
        write_fake_frankenphp(&release.join("bin/frankenphp"))?;
    }

    let mut database = Database::open(&paths)?;
    let acme = database
        .link_project(LinkProjectInput {
            path: acme.clone(),
            original_path: acme.clone(),
            primary_hostname: "acme.test".to_owned(),
            config_path: acme.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    let mut other_project_id = None;
    let mut unrelated_project_id = None;
    for (project, hostname, track) in [
        (&other, "other.test", "8.4"),
        (&unrelated, "api.acme.test", "8.3"),
    ] {
        let linked = database.link_project(LinkProjectInput {
            path: project.clone(),
            original_path: project.clone(),
            primary_hostname: hostname.to_owned(),
            config_path: project.join("pv.yml"),
            desired_php_track: Some(track.to_owned()),
        })?;
        if track == "8.3" {
            unrelated_project_id = Some(linked.project.id);
        } else {
            other_project_id = Some(linked.project.id);
        }
    }
    let other_project_id =
        other_project_id.ok_or_else(|| anyhow::anyhow!("expected same-runtime Project id"))?;
    let unrelated_project_id =
        unrelated_project_id.ok_or_else(|| anyhow::anyhow!("expected unrelated Project id"))?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    for (track, release) in [
        ("8.3", &frankenphp_83_release),
        ("8.4", &frankenphp_84_release),
        ("8.5", &frankenphp_85_release),
    ] {
        database.record_managed_resource_track_installed(
            "frankenphp",
            track,
            &format!("fake-frankenphp-{track}-pv1"),
            release,
        )?;
    }
    let ports = available_loopback_ports(4)?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[("8.3", ports[2]), ("8.4", ports[3])],
    )?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners)
        .await
        .context("start initial targeted-reconciliation runtimes")?;
    let gateway_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    let worker_83_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.3"))?;
    let worker_84_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    let gateway_loads = fake_admin_load_bodies(&paths.gateway_root_config())?.len();
    let worker_83_requests = fake_admin_requests(&paths.worker_root_config("8.3"))?.len();
    let worker_84_loads = fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len();
    let unrelated_gateway_fragment_path = paths
        .gateway_projects_config_dir()
        .join(format!("{unrelated_project_id}.Caddyfile"));
    let unrelated_worker_fragment_path = paths
        .worker_projects_config_dir("8.3")
        .join(format!("{unrelated_project_id}.Caddyfile"));
    let other_worker_fragment_path = paths
        .worker_projects_config_dir("8.4")
        .join(format!("{other_project_id}.Caddyfile"));
    let unrelated_gateway_fragment = fs::read_to_string(&unrelated_gateway_fragment_path)?;
    let unrelated_worker_fragment = fs::read_to_string(&unrelated_worker_fragment_path)?;
    let other_worker_fragment = fs::read_to_string(&other_worker_fragment_path)?;

    let initial_observations = Database::open(&paths)?.runtime_observed_states()?;
    let mut database = Database::open(&paths)?;
    for subject in [
        RuntimeSubject::Gateway,
        RuntimeSubject::PhpWorker {
            php_track: "8.4".to_owned(),
        },
    ] {
        database.record_runtime_observed_snapshot(
            subject,
            RuntimeObservedStatus::Failed,
            Some("previous readiness failure"),
        )?;
    }
    drop(database);

    fs::write_sensitive_file(&unrelated.join("pv.yml"), "php: [\n")?;
    fs::write_sensitive_file(
        &acme.config_path,
        r#"php: "8.4"
root: public
env:
  APP_URL: "${url}"
"#,
    )?;
    reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &acme.id).await?;

    assert_eq!(
        required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?,
        gateway_pid
    );
    assert_eq!(
        required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?,
        worker_84_pid
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
        gateway_loads
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len(),
        worker_84_loads
    );
    assert_eq!(
        fake_admin_requests(&paths.worker_root_config("8.3"))?.len(),
        worker_83_requests
    );
    assert_eq!(
        fs::read_to_string(&other_worker_fragment_path)?,
        other_worker_fragment
    );
    assert_eq!(
        fs::read_to_string(&unrelated_gateway_fragment_path)?,
        unrelated_gateway_fragment
    );
    assert_eq!(
        fs::read_to_string(&unrelated_worker_fragment_path)?,
        unrelated_worker_fragment
    );

    for subject in [
        RuntimeSubject::Gateway,
        RuntimeSubject::PhpWorker {
            php_track: "8.4".to_owned(),
        },
    ] {
        let observed = Database::open(&paths)?
            .runtime_observed_states()?
            .into_iter()
            .find(|record| record.subject == subject)
            .ok_or_else(|| anyhow::anyhow!("missing runtime observation"))?;
        let initial = initial_observations
            .iter()
            .find(|record| record.subject == subject)
            .ok_or_else(|| anyhow::anyhow!("missing initial runtime observation"))?;
        assert_eq!(observed.status, initial.status);
        assert_eq!(observed.message, initial.message);
    }

    fs::write_sensitive_file(&acme.path.join("web/index.php"), "<?php\n")?;
    fs::write_sensitive_file(&acme.config_path, "php: \"8.4\"\nroot: web\n")?;
    reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &acme.id).await?;

    assert_eq!(
        fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len(),
        worker_84_loads + 1
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
        gateway_loads
    );
    assert_eq!(
        fake_admin_requests(&paths.worker_root_config("8.3"))?.len(),
        worker_83_requests
    );
    assert_eq!(
        fs::read_to_string(&other_worker_fragment_path)?,
        other_worker_fragment
    );

    link_project_record(&paths, &acme.path, "www.acme.test", Some("8.4"))?;
    reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &acme.id).await?;

    assert_eq!(
        fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
        gateway_loads + 1
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len(),
        worker_84_loads + 2
    );
    assert_eq!(
        fake_admin_requests(&paths.worker_root_config("8.3"))?.len(),
        worker_83_requests
    );

    fs::write_sensitive_file(&acme.config_path, "php: \"8.5\"\nroot: web\n")?;
    // System reconciliation releases undesired workers' assignments. Seed the new
    // worker's test port at the transition, rather than racing other tests for 45000.
    let worker_85_port = pv_fake::port()?;
    let mut database = Database::open(&paths)?;
    database.assign_port(
        PortRequest::php_worker("8.5", worker_85_port, worker_85_port, worker_85_port),
        |_port| true,
    )?;
    database.replace_project_php_runtime(
        &acme.id,
        Some(&ProjectPhpRuntimeInput {
            track: "8.5".to_owned(),
            requested_extensions: Vec::new(),
            loaded_extensions: Vec::new(),
            ignored_extensions: Vec::new(),
        }),
    )?;
    drop(database);
    reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &acme.id)
        .await
        .context("switch the target Project to PHP 8.5")?;

    assert_eq!(
        required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?,
        gateway_pid
    );
    assert_eq!(
        required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.3"))?,
        worker_83_pid
    );
    assert_eq!(
        required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?,
        worker_84_pid
    );
    assert!(paths.worker_runtime_metadata("8.5").exists());
    assert_eq!(
        fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
        gateway_loads + 2
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len(),
        worker_84_loads + 3
    );
    assert_eq!(
        fake_admin_requests(&paths.worker_root_config("8.3"))?.len(),
        worker_83_requests
    );
    assert_eq!(
        fs::read_to_string(&unrelated_gateway_fragment_path)?,
        unrelated_gateway_fragment
    );
    assert_eq!(
        fs::read_to_string(&unrelated_worker_fragment_path)?,
        unrelated_worker_fragment
    );
    assert_eq!(
        fs::read_to_string(&other_worker_fragment_path)?,
        other_worker_fragment
    );

    let original_key = fs::read_to_string(&paths.ca_private_key())?;
    fs::write_sensitive_file(&paths.ca_private_key(), "invalid replacement key\n")?;
    write_failing_validator(&caddy_release.join("bin/caddy"))?;
    let changed_root =
        reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &acme.id).await;
    assert!(
        matches!(
            changed_root,
            Err(DaemonError::UnexpectedProtocolResponse { .. })
        ),
        "expected changed CA key to reach validation: {changed_root:?}"
    );
    fs::write_sensitive_file(&paths.ca_private_key(), &original_key)?;
    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    fs::write_sensitive_file(&unrelated.join("pv.yml"), "php: \"8.3\"\n")?;

    for (delete_gateway, delete_worker) in [(true, false), (false, true), (true, true)] {
        let gateway_loads_before_removal =
            fake_admin_load_bodies(&paths.gateway_root_config())?.len();
        let gateway_fragment = paths
            .gateway_projects_config_dir()
            .join(format!("{}.Caddyfile", acme.id));
        let worker_fragment = paths
            .worker_projects_config_dir("8.5")
            .join(format!("{}.Caddyfile", acme.id));
        fs::write_sensitive_file(&acme.config_path, "serve: false\nphp: \"8.5\"\n")?;
        let mut database = Database::open(&paths)?;
        database.link_project_with_mode(
            LinkProjectInput {
                path: acme.path.clone(),
                original_path: acme.original_path.clone(),
                primary_hostname: "acme.test".to_owned(),
                config_path: acme.config_path.clone(),
                desired_php_track: Some("8.5".to_owned()),
            },
            ProjectMode::ResourceOnly,
        )?;
        drop(database);
        if delete_gateway {
            fs::remove_file(&gateway_fragment)?;
        }
        if delete_worker {
            fs::remove_file(&worker_fragment)?;
        }
        reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &acme.id).await?;
        assert_eq!(
            fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
            gateway_loads_before_removal + 1,
        );
        assert!(!paths.worker_runtime_metadata("8.5").exists());
        assert!(!gateway_fragment.exists());
        assert!(!worker_fragment.exists());
        fs::write_sensitive_file(&acme.config_path, "php: \"8.5\"\n")?;
        // Stopping the undemanded worker releases its seeded port. Seed a
        // fresh one for each restart instead of racing parallel tests on defaults.
        let worker_port = pv_fake::port()?;
        let mut database = Database::open(&paths)?;
        database.assign_port(
            PortRequest::php_worker("8.5", worker_port, worker_port, worker_port),
            |_port| true,
        )?;
        database.link_project_with_mode(
            LinkProjectInput {
                path: acme.path.clone(),
                original_path: acme.original_path.clone(),
                primary_hostname: "acme.test".to_owned(),
                config_path: acme.config_path.clone(),
                desired_php_track: Some("8.5".to_owned()),
            },
            ProjectMode::Served,
        )?;
        drop(database);
        reconcile_gateway_runtimes(&paths, &gateway_listeners)
            .await
            .context("restore the served Project after stopping its PHP 8.5 worker")?;
        assert!(gateway_fragment.exists());
        assert!(worker_fragment.exists());
    }

    let mut database = Database::open(&paths)?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::PhpWorker {
            php_track: "8.3".to_owned(),
        },
        RuntimeObservedStatus::Failed,
        Some("stale worker cleanup failed"),
    )?;
    drop(database);
    reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &acme.id).await?;
    let worker_83_status = Database::open(&paths)?
        .runtime_observed_states()?
        .into_iter()
        .find(|state| {
            state.subject
                == RuntimeSubject::PhpWorker {
                    php_track: "8.3".to_owned(),
                }
        })
        .map(|state| state.status);
    assert_eq!(worker_83_status, Some(RuntimeObservedStatus::Running));

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    for track in ["8.3", "8.4", "8.5"] {
        stop_runtime(&paths.worker_runtime_metadata(track)).await?;
    }

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn targeted_project_reconciliation_preserves_old_route_until_new_worker_is_ready()
-> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root =
        create_project_with_config(tempdir.path(), "acme", "php: \"8.4\"\nroot: public\n")?;
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let frankenphp_84_release = tempdir.path().join("fake-frankenphp-84-release");
    let frankenphp_85_release = tempdir.path().join("fake-frankenphp-85-release");
    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    write_fake_frankenphp(&frankenphp_84_release.join("bin/frankenphp"))?;
    fs::write_sensitive_file(
        &frankenphp_85_release.join("bin/frankenphp"),
        "#!/bin/sh\nif [ \"$1\" = validate ]; then exit 0; fi\nexit 1\n",
    )?;
    set_executable(&frankenphp_85_release.join("bin/frankenphp"))?;

    let mut database = Database::open(&paths)?;
    let project = database
        .link_project(LinkProjectInput {
            path: project_root.clone(),
            original_path: project_root,
            primary_hostname: "acme.test".to_owned(),
            config_path: tempdir.path().join("acme/pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-8.4-pv1",
        &frankenphp_84_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.5",
        "fake-frankenphp-8.5-pv1",
        &frankenphp_85_release,
    )?;
    let ports = available_loopback_ports(4)?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[("8.4", ports[2]), ("8.5", ports[3])],
    )?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let gateway_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    let old_worker_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    let gateway_root = fs::read_to_string(&paths.gateway_root_config())?;
    let old_worker_root = fs::read_to_string(&paths.worker_root_config("8.4"))?;
    let gateway_loads = fake_admin_load_bodies(&paths.gateway_root_config())?.len();

    fs::write_sensitive_file(&project.config_path, "php: \"8.5\"\nroot: public\n")?;
    let mut database = Database::open(&paths)?;
    database.replace_project_php_runtime(
        &project.id,
        Some(&ProjectPhpRuntimeInput {
            track: "8.5".to_owned(),
            requested_extensions: Vec::new(),
            loaded_extensions: Vec::new(),
            ignored_extensions: Vec::new(),
        }),
    )?;
    drop(database);
    let failed =
        reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &project.id).await;

    assert!(
        matches!(
            &failed,
            Err(DaemonError::UnexpectedProtocolResponse { reason })
                if reason == "runtime `php-worker-8.5` exited before readiness was verified"
        ),
        "unexpected worker startup failure: {failed:?}"
    );
    assert!(process_is_alive(gateway_pid)?);
    assert!(process_is_alive(old_worker_pid)?);
    assert_eq!(
        fs::read_to_string(&paths.gateway_root_config())?,
        gateway_root
    );
    assert_eq!(
        fs::read_to_string(&paths.worker_root_config("8.4"))?,
        old_worker_root
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
        gateway_loads
    );
    assert!(!paths.worker_runtime_metadata("8.5").exists());

    write_fake_frankenphp(&frankenphp_85_release.join("bin/frankenphp"))?;
    reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &project.id)
        .await
        .context("retrying PHP runtime transition")?;

    assert_eq!(
        required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?,
        gateway_pid
    );
    assert!(paths.worker_runtime_metadata("8.5").exists());
    wait_for_process_exit(old_worker_pid).await?;
    assert!(!paths.worker_runtime_metadata("8.4").exists());

    let new_worker_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.5"))?;
    let gateway_fragment_path = paths
        .gateway_projects_config_dir()
        .join(format!("{}.Caddyfile", project.id));
    let worker_fragment_path = paths
        .worker_projects_config_dir("8.5")
        .join(format!("{}.Caddyfile", project.id));
    fs::write_sensitive_file(&project.config_path, "serve: false\nphp: \"8.5\"\n")?;
    let mut database = Database::open(&paths)?;
    database.link_project_with_mode(
        LinkProjectInput {
            path: project.path.clone(),
            original_path: project.original_path.clone(),
            primary_hostname: "ignored.test".to_owned(),
            config_path: project.config_path.clone(),
            desired_php_track: Some("8.5".to_owned()),
        },
        ProjectMode::ResourceOnly,
    )?;
    drop(database);
    pv_fake::write_gateway_control(
        &paths.gateway_root_config(),
        json!({"load_statuses": [422]}),
    )?;

    let failed =
        reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &project.id).await;

    assert!(matches!(
        failed,
        Err(DaemonError::CaddyAdmin(CaddyAdminError::LoadRejected {
            status: 422,
            ..
        }))
    ));
    assert!(gateway_fragment_path.exists());
    assert!(worker_fragment_path.exists());
    assert!(process_is_alive(new_worker_pid)?);

    pv_fake::write_gateway_control(
        &paths.gateway_root_config(),
        json!({"load_statuses": [200]}),
    )?;
    reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &project.id)
        .await
        .context("retrying resource-only transition")?;

    assert!(!gateway_fragment_path.exists());
    assert!(!worker_fragment_path.exists());
    wait_for_process_exit(new_worker_pid).await?;
    assert!(!paths.worker_runtime_metadata("8.5").exists());

    stop_runtime(&paths.gateway_runtime_metadata()).await?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_takes_full_path_when_applied_fingerprint_is_missing() -> Result<()>
{
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let caddy_release = tempdir.path().join("fake-caddy-release");
    write_fake_caddy(&caddy_release.join("bin/caddy"))?;

    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    seed_runtime_ports(&paths, &mut database, &[])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let first_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let mut metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.gateway_runtime_metadata())?)?;
    let Some(metadata) = metadata.as_object_mut() else {
        bail!("runtime metadata must be an object");
    };
    metadata.remove("applied_config_fingerprint");
    fs::write_sensitive_file(
        &paths.gateway_runtime_metadata(),
        &serde_json::to_string(metadata)?,
    )?;
    let validation_count = fake_validator_spawns(&paths.gateway_root_config())?;

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let second_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.gateway_runtime_metadata())?)?;

    stop_runtime(&paths.gateway_runtime_metadata()).await?;

    assert_eq!(second_gateway_pid, first_gateway_pid);
    assert_eq!(
        fake_validator_spawns(&paths.gateway_root_config())?,
        validation_count + 1
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
        1
    );
    assert!(metadata["applied_config_fingerprint"].is_string());
    assert_ne!(metadata["replacement_required"], true);

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_validates_changed_or_missing_ca_key() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let executable = caddy_release.join("bin/caddy");
    write_fake_caddy(&executable)?;

    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    seed_runtime_ports(&paths, &mut database, &[])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let initial_metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.gateway_runtime_metadata())?)?;
    let initial_root = read_test_bytes(paths.gateway_root_config())?;
    let initial_current = fake_admin_current_bytes(&paths.gateway_root_config())?;
    let initial_certificate = read_test_bytes(paths.ca_certificate())?;

    write_failing_validator(&executable)?;
    let unchanged_result = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    let unchanged_metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.gateway_runtime_metadata())?)?;
    let unchanged_loads = fake_admin_load_bodies(&paths.gateway_root_config())?;

    let mut outcomes = Vec::new();
    for replacement in [Some("invalid replacement key\n"), None] {
        if let Some(replacement) = replacement {
            fs::write_sensitive_file(&paths.ca_private_key(), replacement)?;
        } else {
            fs::remove_file(&paths.ca_private_key())?;
        }
        let result = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
        let metadata: Value =
            serde_json::from_str(&fs::read_to_string(&paths.gateway_runtime_metadata())?)?;
        outcomes.push((
            result,
            metadata,
            Database::open(&paths)?.runtime_observed_states()?,
            read_test_bytes(paths.gateway_root_config())?,
            fake_admin_current_bytes(&paths.gateway_root_config())?,
            read_test_bytes(paths.ca_certificate())?,
            fake_admin_load_bodies(&paths.gateway_root_config())?,
        ));
    }

    stop_runtime(&paths.gateway_runtime_metadata()).await?;

    assert_eq!(unchanged_result?, GATEWAY_RECONCILIATION_SUMMARY);
    assert_eq!(unchanged_metadata["pid"], initial_metadata["pid"]);
    assert_eq!(
        unchanged_metadata["applied_config_fingerprint"],
        initial_metadata["applied_config_fingerprint"]
    );
    assert!(unchanged_loads.is_empty());
    assert!(initial_metadata["applied_config_fingerprint"].is_string());

    for (result, metadata, runtime_states, root, current, certificate, loads) in outcomes {
        let Err(DaemonError::UnexpectedProtocolResponse { reason }) = result else {
            bail!("expected CA-key change to reach the rejecting validator, got {result:?}");
        };
        let mut settings = Settings::clone_current();
        settings.add_filter(tempdir.path().as_str(), "<tempdir>");
        settings.add_filter(r"\.candidate\.\d+\.\d+\.tmp", ".candidate.<id>.tmp");
        settings.bind(|| {
            allow_duplicates! {
                assert_debug_snapshot!(reason, @r#""Caddy config validation failed for <tempdir>/home/.pv/config/gateway/Caddyfile.candidate.<id>.tmp: status=exit status: 42; stdout=validator stdout\n; stderr=validator stderr\n""#);
            }
        });
        let gateway_status = runtime_states
            .iter()
            .find(|record| record.subject == RuntimeSubject::Gateway)
            .map(|record| record.status);
        assert_eq!(gateway_status, Some(RuntimeObservedStatus::Failed));
        assert_eq!(metadata["pid"], initial_metadata["pid"]);
        assert_eq!(
            metadata["applied_config_fingerprint"],
            initial_metadata["applied_config_fingerprint"]
        );
        assert_ne!(metadata["replacement_required"], true);
        assert_eq!(root, initial_root);
        assert_eq!(current, initial_current);
        assert_eq!(certificate, initial_certificate);
        assert!(loads.is_empty());
    }

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_replaces_legacy_admin_off_process_before_admin_contact()
-> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let legacy_release = tempdir.path().join("fake-caddy-legacy-release");
    let caddy_executable = caddy_release.join("bin/caddy");
    let legacy_executable = legacy_release.join("bin/caddy");

    write_fake_caddy(&caddy_executable)?;
    write_fake_caddy(&legacy_executable)?;

    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    let ports = pv_fake::ports::<2>()?;
    seed_runtime_ports(&paths, &mut database, &[])?;
    drop(database);

    fs::write_sensitive_file(
        &paths.gateway_root_config(),
        &format!("{{\n    admin off\n    http_port {}\n}}\n", ports[0]),
    )?;
    let mut legacy_spec = gateway_process_spec(&paths, &CaddyCliCommand::caddy(&legacy_executable));
    legacy_spec.resource_name = "gateway".to_owned();
    legacy_spec.track = "core".to_owned();
    let supervisor = ProcessSupervisor::new(paths.clone());
    let mut legacy_process = supervisor.start(legacy_spec).await?;
    assert!(
        supervisor
            .adopt_recorded(&paths.gateway_runtime_metadata(),)?
            .is_some(),
        "legacy fixture must be adoptable before reconciliation"
    );

    let summary = daemon::gateway::reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    assert_eq!(summary, GATEWAY_RECONCILIATION_SUMMARY);
    real::timeout(Duration::from_secs(1), async {
        loop {
            if legacy_process.has_exited()? {
                return Ok::<(), DaemonError>(());
            }
            clock::poll(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_elapsed| anyhow::anyhow!("legacy Gateway was not reaped after replacement"))??;

    let replacement_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected replacement gateway metadata"))?;
    let root_config = fs::read_to_string(&paths.gateway_root_config())?;
    assert!(root_config.contains(&format!(
        "admin \"unix/{}|0600\"",
        paths.gateway_admin_socket()
    )));
    assert!(!root_config.contains("admin off"));

    daemon::gateway::reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let stable_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected stable gateway metadata"))?;
    assert_eq!(stable_pid, replacement_pid);

    stop_runtime(&paths.gateway_runtime_metadata()).await?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_replaces_dead_gateway_process() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let release_path = tempdir.path().join("fake-frankenphp-release");
    let fake_frankenphp = release_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp)?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: None,
    })?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &release_path,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let first_metadata = state::testing::read_to_string(&paths.gateway_runtime_metadata())?;
    let first_metadata_json: serde_json::Value = serde_json::from_str(&first_metadata)?;
    let first_gateway_pid = metadata_pid(&first_metadata_json)?;
    let first_gateway = ProcessSupervisor::new(paths.clone())
        .adopt_recorded(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("first Gateway was not adoptable"))?;
    assert_eq!(first_gateway.pid(), first_gateway_pid);
    first_gateway.stop(Duration::from_secs(1)).await?;

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let second_metadata = state::testing::read_to_string(&paths.gateway_runtime_metadata())?;

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;

    assert_ne!(first_metadata, second_metadata);

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_replaces_a_gateway_whose_record_was_lost() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let release_path = tempdir.path().join("fake-frankenphp-release");
    let fake_frankenphp = release_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp)?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: None,
    })?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &release_path,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let first_metadata = state::testing::read_to_string(&paths.gateway_runtime_metadata())?;
    let first_metadata_json: serde_json::Value = serde_json::from_str(&first_metadata)?;
    let first_gateway_pid = metadata_pid(&first_metadata_json)?;
    assert_eq!(
        runtime_guard.capture(paths.gateway_runtime_metadata())?,
        first_gateway_pid
    );
    // As a start cancelled after its monitor began: the runtime's monitor is PV's own, so its
    // listener is not foreign.
    fs::delete_file(&paths.gateway_runtime_metadata())?;

    let result = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    let replacement_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    let first_gateway_exited = !process_is_alive(first_gateway_pid)?;
    runtime_guard.cleanup().await?;

    assert_eq!(result?, GATEWAY_RECONCILIATION_SUMMARY);
    assert_ne!(replacement_pid, first_gateway_pid);
    assert!(first_gateway_exited);

    Ok(())
}

#[tokio::test]
async fn frankenphp_config_validation_timeout_stops_validator_process_group() -> Result<()> {
    let clock = platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let validator = tempdir.path().join("hanging-validator");
    let validator_child_pid = tempdir.path().join("validator-child.pid");
    let config_path = tempdir.path().join("Caddyfile");

    write_hanging_frankenphp_validator(&validator, &validator_child_pid)?;
    fs::write_sensitive_file(&config_path, "{}\n")?;

    let command = CaddyCliCommand::frankenphp(&validator);
    let environment = BTreeMap::new();
    let (result, ()) = tokio::try_join!(
        async { Ok::<_, Error>(validate_config(&command, &config_path, &environment).await) },
        async {
            wait_for_existing_path_count(slice::from_ref(&validator_child_pid), 1).await?;
            clock
                .advance_when_waiting(&CONFIG_VALIDATION_TIMEOUT)
                .await?;
            Ok(())
        },
    )?;

    assert!(matches!(
        result,
        Err(DaemonError::ProtocolTimedOut {
            phase: "FrankenPHP config validation"
        })
    ));

    let sleep_pid = state::testing::read_to_string(&validator_child_pid)?
        .trim()
        .parse::<u32>()?;
    wait_for_process_exit(sleep_pid).await?;

    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn config_validation_stops_descendant_that_retains_output_after_leader_exit() -> Result<()> {
    let tempdir = tempdir()?;
    let validator = tempdir.path().join("detached-output-validator");
    let validator_child_pid = tempdir.path().join("validator-child.pid");
    let config_path = tempdir.path().join("Caddyfile");

    fs::write_sensitive_file(
        &validator,
        &format!(
            r#"#!/bin/sh
set -eu

if [ "$1" = "validate" ]; then
  sleep 150 &
  echo "$!" > {}
  exit 0
fi

exit 2
"#,
            shell_single_quoted(validator_child_pid.as_str())
        ),
    )?;
    set_executable(&validator)?;
    fs::write_sensitive_file(&config_path, "{}\n")?;

    real::timeout(
        Duration::from_secs(5),
        validate_config(
            &CaddyCliCommand::frankenphp(&validator),
            &config_path,
            &BTreeMap::new(),
        ),
    )
    .await??;

    let child_pid = state::testing::read_to_string(&validator_child_pid)?
        .trim()
        .parse::<u32>()?;
    wait_for_process_exit(child_pid).await?;

    Ok(())
}

#[tokio::test]
async fn retired_worker_cleanup_removes_runtime_identity() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let surviving_project_root = tempdir.path().join("other");
    let release_path = tempdir.path().join("fake-frankenphp-release");
    let gateway_release_path = tempdir.path().join("fake-frankenphp-gateway-release");
    let fake_frankenphp = release_path.join("bin/frankenphp");
    let gateway_frankenphp = gateway_release_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp)?;
    write_fake_frankenphp(&gateway_frankenphp)?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;
    create_project(
        &surviving_project_root,
        r#"php: "8.3"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    let project = database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    let surviving_project = database.link_project(LinkProjectInput {
        path: surviving_project_root.clone(),
        original_path: surviving_project_root.clone(),
        primary_hostname: "other.test".to_owned(),
        config_path: surviving_project_root.join("pv.yml"),
        desired_php_track: Some("8.3".to_owned()),
    })?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &release_path,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.3",
        "fake-frankenphp-83-pv1",
        &gateway_release_path,
    )?;
    let ports = available_loopback_ports(4)?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[("8.3", ports[2]), ("8.4", ports[3])],
    )?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let retiring_worker_metadata =
        state::testing::read_to_string(&paths.worker_runtime_metadata("8.4"))?;
    let retiring_worker_metadata_json: serde_json::Value =
        serde_json::from_str(&retiring_worker_metadata)?;
    let retiring_worker_pid = metadata_pid(&retiring_worker_metadata_json)?;
    let surviving_worker_pid =
        required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.3"))?;
    assert!(process_is_alive(surviving_worker_pid)?);
    let retiring_worker_config_dir = paths.worker_config_dir("8.4");

    let mut database = Database::open(&paths)?;
    state::testing::transaction(&mut database, |transaction| {
        transaction
            .execute(
                "DELETE FROM managed_resource_tracks WHERE resource_name = 'frankenphp' AND track = '8.4'",
                [],
            )
            .map(|_deleted| ())
    })?;
    database.unlink_project(&project.project.id)?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

    wait_for_process_exit(retiring_worker_pid).await?;
    let targeted_reconcile_result = reconcile_project_gateway_runtimes_for_test(
        &paths,
        &gateway_listeners,
        &surviving_project.project.id,
    )
    .await;
    let daemon_log_result = state::fs::read_to_string(&paths.daemon_log());

    let surviving_worker_cleanup_result = stop_runtime(&paths.worker_runtime_metadata("8.3")).await;
    let gateway_cleanup_result = stop_runtime(&paths.gateway_runtime_metadata()).await;

    targeted_reconcile_result?;
    let daemon_log = daemon_log_result?;
    surviving_worker_cleanup_result?;
    gateway_cleanup_result?;

    let targeted_phase_events = daemon_log
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|event| {
            event["event"] == "reconciliation_phase_completed"
                && event["job_id"] == "targeted-gateway-test"
        })
        .map(|event| {
            (
                event["phase"].as_str().unwrap_or_default().to_owned(),
                event["subject"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        targeted_phase_events,
        vec![
            ("workers".to_owned(), "target_project".to_owned()),
            ("gateway".to_owned(), "target_project".to_owned()),
            ("workers".to_owned(), "stale_workers".to_owned()),
        ]
    );

    assert!(!process_is_alive(retiring_worker_pid)?);
    assert!(!paths.worker_runtime_metadata("8.4").exists());
    assert!(!paths.worker_admin_socket("8.4").exists());
    assert!(!retiring_worker_config_dir.exists());

    let database = Database::open(&paths)?;
    let assigned_ports = database.assigned_ports()?;
    assert!(!assigned_ports.iter().any(|port| matches!(
        &port.owner,
        PortOwner::PhpWorker { php_runtime_key } if php_runtime_key == "8.4"
    )));

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_preserves_project_fragments_for_invalid_project_config()
-> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let frankenphp_release = tempdir.path().join("fake-frankenphp-release");

    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    let project = database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &frankenphp_release,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let gateway_fragment_path = paths
        .gateway_projects_config_dir()
        .join(format!("{}.Caddyfile", project.project.id));
    let worker_fragment_path = paths
        .worker_projects_config_dir("8.4")
        .join(format!("{}.Caddyfile", project.project.id));
    let gateway_fragment = fs::read_to_string(&gateway_fragment_path)?;
    let worker_fragment = fs::read_to_string(&worker_fragment_path)?;

    fs::write_sensitive_file(&project_root.join("pv.yml"), "php: [\n")?;
    let validation_error = project_config_error(&project_root)?;

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let database = Database::open(&paths)?;
    let observed = database
        .project_env_observed_state(&project.project.id)?
        .ok_or_else(|| anyhow::anyhow!("expected Project env observed failure"))?;
    drop(database);
    let gateway_root_config = fs::read_to_string(&paths.gateway_root_config())?;

    assert_eq!(
        fs::read_to_string(&gateway_fragment_path)?,
        gateway_fragment
    );
    assert_eq!(fs::read_to_string(&worker_fragment_path)?, worker_fragment);
    assert!(matches!(
        observed.status,
        state::ProjectEnvObservedStatus::Failed
    ));
    assert!(gateway_root_config.contains("import "));
    assert!(!gateway_root_config.contains("PV Gateway is running"));

    // Leading comments leave the site group intact, and saved binds are normalised.
    let edited_gateway_fragment =
        format!("# edited preserved Gateway fragment\n{gateway_fragment}");
    let edited_worker_fragment = format!("# edited preserved worker fragment\n{worker_fragment}");
    fs::write_sensitive_file(
        &gateway_fragment_path,
        &edited_gateway_fragment.replace("bind fd/4", "bind 127.0.0.1 ::1"),
    )?;
    fs::write_sensitive_file(
        &worker_fragment_path,
        &edited_worker_fragment.replace("bind 127.0.0.1", "bind 127.0.0.1 ::1"),
    )?;
    let gateway_load_count = fake_admin_load_bodies(&paths.gateway_root_config())?.len();
    let worker_load_count = fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len();

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

    assert_eq!(
        fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
        gateway_load_count + 1
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len(),
        worker_load_count + 1
    );
    assert_eq!(
        fs::read_to_string(&gateway_fragment_path)?,
        edited_gateway_fragment
    );
    assert_eq!(
        fs::read_to_string(&worker_fragment_path)?,
        edited_worker_fragment
    );

    // An unreadable config uses the same last-valid route without another load.
    fs::remove_file_if_exists(&project_root.join("pv.yml"))?;
    fs::ensure_user_dir(&project_root.join("pv.yml"))?;
    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    assert_eq!(
        fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
        gateway_load_count + 1
    );
    assert_eq!(
        fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len(),
        worker_load_count + 1
    );
    assert_eq!(
        fs::read_to_string(&gateway_fragment_path)?,
        edited_gateway_fragment
    );
    assert_eq!(
        fs::read_to_string(&worker_fragment_path)?,
        edited_worker_fragment
    );

    fs::delete_dir_all(&project_root.join("pv.yml"))?;
    fs::write_sensitive_file(&project_root.join("pv.yml"), "php: [\n")?;
    let site_body = gateway_fragment
        .strip_suffix("}\n")
        .context("missing site closing brace")?;
    let mut retained = Vec::new();
    for (case, unrecognised) in [
        (
            "extra address",
            gateway_fragment.replace(
                "acme.test, *.acme.test {",
                "acme.test, *.acme.test, extra.test {",
            ),
        ),
        (
            "second site after inline comments",
            format!(
                "{site_body}    }} # close the first site\n    extra.test {{ # open a second site\n    respond 200\n}}\n"
            ),
        ),
        (
            "inline comment in the site body",
            gateway_fragment.replace("        format json", "        format json # comment"),
        ),
        (
            "tokens after opening brace",
            gateway_fragment.replace("    bind fd/4", "    bind fd/4 { extra"),
        ),
    ] {
        let mut database = Database::open(&paths)?;
        database.assign_port(
            PortRequest::php_worker("8.4", ports[2], ports[2], ports[2]),
            |_| true,
        )?;
        drop(database);
        fs::write_sensitive_file(&gateway_fragment_path, &unrecognised)?;
        fs::write_sensitive_file(&worker_fragment_path, &worker_fragment)?;
        reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

        if gateway_fragment_path.exists() || worker_fragment_path.exists() {
            retained.push(case);
        }
        assert_project_error(&paths, &project.project.id, &validation_error)?;
    }
    assert!(
        retained.is_empty(),
        "retained unrecognised site groups: {retained:?}"
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_skips_invalid_project_without_preserved_fragments() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let acme_root = tempdir.path().join("acme");
    let broken_root = tempdir.path().join("broken");
    let release_path = tempdir.path().join("fake-frankenphp-release");
    let fake_frankenphp = release_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp)?;
    create_project(
        &acme_root,
        r#"php: "8.4"
root: public
"#,
    )?;
    create_project(&broken_root, "php: [\n")?;

    let mut database = Database::open(&paths)?;
    let acme = database.link_project(LinkProjectInput {
        path: acme_root.clone(),
        original_path: acme_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: acme_root.join("pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    let broken = database.link_project(LinkProjectInput {
        path: broken_root.clone(),
        original_path: broken_root.clone(),
        primary_hostname: "broken.test".to_owned(),
        config_path: broken_root.join("pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &release_path,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

    let database = Database::open(&paths)?;
    let observed = database
        .project_env_observed_state(&broken.project.id)?
        .ok_or_else(|| anyhow::anyhow!("expected Project env observed failure"))?;
    assert!(matches!(
        observed.status,
        state::ProjectEnvObservedStatus::Failed
    ));
    assert!(
        paths
            .gateway_projects_config_dir()
            .join(format!("{}.Caddyfile", acme.project.id))
            .exists()
    );
    assert!(
        !paths
            .gateway_projects_config_dir()
            .join(format!("{}.Caddyfile", broken.project.id))
            .exists()
    );

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_uses_persisted_track_after_config_becomes_invalid() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let release_84_path = tempdir.path().join("fake-frankenphp-84-release");
    let release_83_path = tempdir.path().join("fake-frankenphp-83-release");
    let fake_frankenphp_84 = release_84_path.join("bin/frankenphp");
    let fake_frankenphp_83 = release_83_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp_84)?;
    write_fake_frankenphp(&fake_frankenphp_83)?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    let project = database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-84-pv1",
        &release_84_path,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.3",
        "fake-frankenphp-83-pv1",
        &release_83_path,
    )?;
    let ports = available_loopback_ports(4)?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[("8.4", ports[2]), ("8.3", ports[3])],
    )?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let worker_84_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?
        .ok_or_else(|| anyhow::anyhow!("expected 8.4 worker metadata"))?;

    fs::write_sensitive_file(
        &project_root.join("pv.yml"),
        r#"php: "8.3"
root: public
"#,
    )?;
    let mut database = Database::open(&paths)?;
    database.replace_project_desired_php_track(&project.project.id, Some("8.3"))?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    wait_for_process_exit(worker_84_pid).await?;

    fs::write_sensitive_file(&project_root.join("pv.yml"), "php: [\n")?;
    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

    let worker_83_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.3"))?
        .ok_or_else(|| anyhow::anyhow!("expected 8.3 worker metadata"))?;
    let worker_83_alive = process_is_alive(worker_83_pid)?;
    let worker_84_alive = match runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))? {
        Some(pid) => process_is_alive(pid)?,
        None => false,
    };

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    if worker_83_alive {
        stop_runtime(&paths.worker_runtime_metadata("8.3")).await?;
    }
    if worker_84_alive {
        stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;
    }

    assert!(worker_83_alive);
    assert!(!worker_84_alive);

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_recovers_peer_with_a_stale_persisted_extension() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let sql = create_project_with_config(
        tempdir.path(),
        "sql",
        "php:\n  version: 8.4\n  extensions: [redis, pdo_sqlsrv]\n",
    )?;
    let peer = create_project_with_config(tempdir.path(), "peer", "php: 8.3\n")?;
    link_project_record(&paths, &sql, "sql.test", Some("8.4"))?;
    link_project_record(&paths, &peer, "peer.test", Some("8.3"))?;
    seed_installed_php_with_extensions(&paths, "8.4", &["redis", "pdo_sqlsrv"])?;
    let sql_release = tempdir.path().join("old-frankenphp-84-release");
    seed_installed_frankenphp_with_extensions(
        &paths,
        "8.4",
        &sql_release,
        &["redis", "pdo_sqlsrv"],
    )?;
    write_fake_frankenphp(&sql_release.join("bin/frankenphp"))?;
    let peer_release = tempdir.path().join("frankenphp-83-release");
    seed_installed_frankenphp_with_extensions(&paths, "8.3", &peer_release, &[])?;
    write_fake_frankenphp(&peer_release.join("bin/frankenphp"))?;

    let sql_runtime_key = "8.4+pdo_sqlsrv+redis";
    let mut database = Database::open(&paths)?;
    let sql_project = database
        .project_by_path(&sql)?
        .context("expected the SQL Project")?;
    let peer_project = database
        .project_by_path(&peer)?
        .context("expected the peer Project")?;
    database.replace_project_php_runtime(
        &sql_project.id,
        Some(&ProjectPhpRuntimeInput {
            track: "8.4".to_owned(),
            requested_extensions: vec!["redis".to_owned(), "pdo_sqlsrv".to_owned()],
            loaded_extensions: vec!["redis".to_owned(), "pdo_sqlsrv".to_owned()],
            ignored_extensions: Vec::new(),
        }),
    )?;
    let [sql_port, peer_port] = pv_fake::ports()?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[(sql_runtime_key, sql_port), ("8.3", peer_port)],
    )?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let sql_metadata = paths.worker_runtime_metadata(sql_runtime_key);
    let peer_metadata = paths.worker_runtime_metadata("8.3");
    assert!(process_is_alive(required_runtime_metadata_pid(
        &sql_metadata
    )?)?);
    let peer_pid = required_runtime_metadata_pid(&peer_metadata)?;
    let sql_route = paths
        .gateway_projects_config_dir()
        .join(format!("{}.Caddyfile", sql_project.id));
    let saved_route = fs::read_to_string(&sql_route)?;

    fs::write_sensitive_file(&sql.join("pv.yml"), "php: [\n")?;
    let new_release = tempdir.path().join("new-frankenphp-84-release");
    seed_installed_frankenphp_with_extensions(&paths, "8.4", &new_release, &["redis"])?;
    write_fake_frankenphp(&new_release.join("bin/frankenphp"))?;
    stop_recorded_runtime_preserving_files(&paths, &peer_metadata).await?;

    reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &peer_project.id)
        .await?;

    let restarted_peer = required_runtime_metadata_pid(&peer_metadata)?;
    assert_ne!(restarted_peer, peer_pid);
    assert!(process_is_alive(restarted_peer)?);
    assert!(process_is_alive(required_runtime_metadata_pid(
        &sql_metadata
    )?)?);
    assert_eq!(fs::read_to_string(&sql_route)?, saved_route);

    Database::open(&paths)?.record_managed_resource_track_removal_intent(
        "frankenphp",
        "8.4",
        false,
        true,
    )?;
    stop_recorded_runtime_preserving_files(&paths, &peer_metadata).await?;
    let result =
        reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &peer_project.id)
            .await;
    assert!(matches!(
        result,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason == "FrankenPHP is not installed for PHP track `8.4`"
    ));
    let peer_after_removal = required_runtime_metadata_pid(&peer_metadata)?;
    assert_ne!(peer_after_removal, restarted_peer);
    assert!(process_is_alive(peer_after_removal)?);
    assert_eq!(fs::read_to_string(&sql_route)?, saved_route);
    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_runtime_plan_preserves_a_stale_extension_key_without_saved_fragments() -> Result<()>
{
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");

    create_project(&project_root, "php: [\n")?;
    let mut database = Database::open(&paths)?;
    let project = database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root,
        primary_hostname: "acme.test".to_owned(),
        config_path: tempdir.path().join("acme/pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    database.replace_project_php_runtime(
        &project.project.id,
        Some(&ProjectPhpRuntimeInput {
            track: "8.4".to_owned(),
            requested_extensions: vec!["redis".to_owned()],
            loaded_extensions: vec!["redis".to_owned()],
            ignored_extensions: Vec::new(),
        }),
    )?;
    drop(database);
    seed_installed_php_with_extensions(&paths, "8.4", &["redis"])?;
    let release = tempdir.path().join("frankenphp-release");
    seed_installed_frankenphp_with_extensions(&paths, "8.4", &release, &[])?;
    let validation_error = project_config_error(&project.project.path)?;

    // Without a saved route, the invalid Project has no worker to reconstruct.
    assert!(build_runtime_plan(&paths)?.workers.is_empty());
    assert_project_error(&paths, &project.project.id, &validation_error)?;

    // A valid config waiting to be applied still runs on the persisted runtime.
    fs::write_sensitive_file(&project.project.config_path, "serve: false\n")?;
    let plan = build_runtime_plan(&paths)?;
    let [worker] = plan.workers.as_slice() else {
        bail!("expected a single worker for the persisted PHP runtime");
    };
    assert_eq!(worker.runtime_key, "8.4+redis");
    let command = CaddyCliCommand::frankenphp(release.join("bin/frankenphp"));
    let spec = worker_process_spec(&paths, worker, &command, &release)?;
    assert_eq!(
        spec.private_environment
            .get("PHP_INI_SCAN_DIR")
            .map(String::as_str),
        Some(php_track_defaults(&paths, "8.4")?.conf_dir().as_str()),
    );

    fs::write_sensitive_file(
        &release.join("share/pv/php-extensions.json"),
        "invalid JSON",
    )?;
    let result = worker_process_spec(&paths, worker, &command, &release);
    assert!(matches!(
        result,
        Err(DaemonError::Resources(ResourcesError::InvalidArtifactLayout { resource, .. }))
            if resource == "frankenphp"
    ));

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_runtime_plan_recovers_preserved_worker_tree_without_metadata() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");

    create_project(&project_root, "php: [\n")?;
    let mut database = Database::open(&paths)?;
    let project = database
        .link_project(LinkProjectInput {
            path: project_root.clone(),
            original_path: project_root,
            primary_hostname: "acme.test".to_owned(),
            config_path: tempdir.path().join("acme/pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);
    write_saved_php_fragments(&paths, &project, "8.4", ports[2])?;

    let plan = build_runtime_plan(&paths)?;
    let worker = plan
        .workers
        .first()
        .ok_or_else(|| anyhow::anyhow!("expected preserved PHP worker"))?;
    let planned_project = worker
        .projects
        .first()
        .ok_or_else(|| anyhow::anyhow!("expected preserved Project"))?;

    assert_eq!(worker.runtime_key, "8.4");
    assert_eq!(planned_project.id, project.id);
    assert!(!planned_project.render_config);

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_preserves_active_fragments_when_validation_fails() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let release_path = tempdir.path().join("fake-frankenphp-release");
    let fake_frankenphp = release_path.join("bin/frankenphp");

    write_fake_frankenphp(&fake_frankenphp)?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    let project = database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: Some("8.4".to_owned()),
    })?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &release_path,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let gateway_fragment_path = paths
        .gateway_projects_config_dir()
        .join(format!("{}.Caddyfile", project.project.id));
    let worker_fragment_path = paths
        .worker_projects_config_dir("8.4")
        .join(format!("{}.Caddyfile", project.project.id));
    let gateway_fragment = fs::read_to_string(&gateway_fragment_path)?;
    let worker_fragment = fs::read_to_string(&worker_fragment_path)?;

    write_failing_config_validator(&fake_frankenphp)?;
    fs::write_sensitive_file(
        &project_root.join("pv.yml"),
        r#"php: "8.4"
root: .
"#,
    )?;

    let result = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;

    assert!(matches!(
        result,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason.contains("FrankenPHP config validation failed")
    ));
    assert_eq!(
        fs::read_to_string(&gateway_fragment_path)?,
        gateway_fragment
    );
    assert_eq!(fs::read_to_string(&worker_fragment_path)?, worker_fragment);

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_loads_exact_gateway_and_worker_roots_without_restarting()
-> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let other_project_root = tempdir.path().join("other");
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let frankenphp_84_release = tempdir.path().join("fake-frankenphp-84-release");
    let frankenphp_83_release = tempdir.path().join("fake-frankenphp-83-release");

    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    write_fake_frankenphp(&frankenphp_84_release.join("bin/frankenphp"))?;
    write_fake_frankenphp(&frankenphp_83_release.join("bin/frankenphp"))?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;
    create_project(
        &other_project_root,
        r#"php: "8.3"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    let project = database
        .link_project(LinkProjectInput {
            path: project_root.clone(),
            original_path: project_root.clone(),
            primary_hostname: "acme.test".to_owned(),
            config_path: project_root.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    database.link_project(LinkProjectInput {
        path: other_project_root.clone(),
        original_path: other_project_root.clone(),
        primary_hostname: "other.test".to_owned(),
        config_path: other_project_root.join("pv.yml"),
        desired_php_track: Some("8.3".to_owned()),
    })?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-84-pv1",
        &frankenphp_84_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.3",
        "fake-frankenphp-83-pv1",
        &frankenphp_83_release,
    )?;
    let ports = available_loopback_ports(4)?;
    seed_runtime_ports(
        &paths,
        &mut database,
        &[("8.4", ports[2]), ("8.3", ports[3])],
    )?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let first_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let first_worker_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?
        .ok_or_else(|| anyhow::anyhow!("expected worker runtime metadata"))?;
    let first_unaffected_worker_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.3"))?
        .ok_or_else(|| anyhow::anyhow!("expected unaffected worker runtime metadata"))?;
    let gateway_fragment_path = paths
        .gateway_projects_config_dir()
        .join(format!("{}.Caddyfile", project.id));
    let worker_fragment_path = paths
        .worker_projects_config_dir("8.4")
        .join(format!("{}.Caddyfile", project.id));
    let previous_gateway_fragment = fs::read_to_string(&gateway_fragment_path)?;
    let previous_worker_fragment = fs::read_to_string(&worker_fragment_path)?;

    link_project_record(&paths, &project_root, "changed.acme.test", Some("8.4"))?;

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let second_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let second_worker_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?
        .ok_or_else(|| anyhow::anyhow!("expected worker runtime metadata"))?;
    let second_unaffected_worker_pid = runtime_metadata_pid(&paths.worker_runtime_metadata("8.3"))?
        .ok_or_else(|| anyhow::anyhow!("expected unaffected worker runtime metadata"))?;
    let gateway_load_bodies = fake_admin_load_bodies(&paths.gateway_root_config())?;
    let worker_load_bodies = fake_admin_load_bodies(&paths.worker_root_config("8.4"))?;
    let gateway_requests = fake_admin_requests(&paths.gateway_root_config())?;
    let worker_requests = fake_admin_requests(&paths.worker_root_config("8.4"))?;
    let gateway_root = read_test_bytes(paths.gateway_root_config())?;
    let worker_root = read_test_bytes(paths.worker_root_config("8.4"))?;

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.3")).await?;

    assert_eq!(first_gateway_pid, second_gateway_pid);
    assert_eq!(first_worker_pid, second_worker_pid);
    assert_eq!(first_unaffected_worker_pid, second_unaffected_worker_pid);
    assert_ne!(
        previous_gateway_fragment,
        fs::read_to_string(&gateway_fragment_path)?
    );
    assert_ne!(
        previous_worker_fragment,
        fs::read_to_string(&worker_fragment_path)?
    );
    assert_eq!(gateway_load_bodies, vec![gateway_root.clone()]);
    assert_eq!(worker_load_bodies, vec![worker_root.clone()]);
    assert!(fake_admin_load_bodies(&paths.worker_root_config("8.3"))?.is_empty());
    assert!(gateway_load_bodies[0].ends_with(b"\n"));
    assert!(worker_load_bodies[0].ends_with(b"\n"));
    assert_eq!(
        gateway_requests
            .iter()
            .filter(|request| request["method"] == "POST" && request["path"] == "/load")
            .count(),
        1
    );
    assert!(
        gateway_requests
            .iter()
            .any(|request| { request["method"] == "GET" && request["path"] == "/config/" })
    );
    assert_eq!(
        worker_requests
            .iter()
            .filter(|request| request["method"] == "POST" && request["path"] == "/load")
            .count(),
        1
    );
    assert!(
        worker_requests
            .iter()
            .any(|request| { request["method"] == "GET" && request["path"] == "/config/" })
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn hostname_takeover_between_projects_on_one_worker_reconciles() -> Result<()> {
    // Caddy rejects a site address defined twice, so a renamed Project's old sites must not
    // linger next to the Project that takes them over.
    for (takeover, expected) in [
        (
            "swap",
            &[
                "child/public: http://laravel.test, http://*.laravel.test",
                "parent/public: http://api.laravel.test, http://*.api.laravel.test",
            ][..],
        ),
        (
            "unlink",
            &["child/public: http://laravel.test, http://*.laravel.test"][..],
        ),
    ] {
        let gateway_listeners = crate::host::test_gateway_listeners()?;
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
        let parent =
            create_project_with_config(tempdir.path(), "parent", "php: \"8.4\"\nroot: public\n")?;
        let child =
            create_project_with_config(tempdir.path(), "child", "php: \"8.4\"\nroot: public\n")?;
        let frankenphp_release = tempdir.path().join("fake-frankenphp-release");
        write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;
        link_project_record(&paths, &parent, "laravel.test", Some("8.4"))?;
        link_project_record(&paths, &child, "api.laravel.test", Some("8.4"))?;
        let port = pv_fake::port()?;
        let mut database = Database::open(&paths)?;
        database.record_managed_resource_track_installed(
            "frankenphp",
            "8.4",
            "fake-frankenphp-pv1",
            &frankenphp_release,
        )?;
        seed_runtime_ports(&paths, &mut database, &[("8.4", port)])?;
        drop(database);
        reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

        if takeover == "swap" {
            link_project_record(&paths, &parent, "swap.test", Some("8.4"))?;
            link_project_record(&paths, &child, "laravel.test", Some("8.4"))?;
            link_project_record(&paths, &parent, "api.laravel.test", Some("8.4"))?;
        } else {
            let mut database = Database::open(&paths)?;
            let parent_id = database
                .projects()?
                .into_iter()
                .find(|project| project.path == parent)
                .context("parent Project is linked")?
                .id;
            database.unlink_project(&parent_id)?;
            drop(database);
            link_project_record(&paths, &child, "laravel.test", Some("8.4"))?;
        }
        let reconciled = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
        let sites = worker_sites(&paths, "8.4", port, tempdir.path())?;
        let cleanup = runtime_guard.cleanup().await;

        reconciled.with_context(|| format!("{takeover} reconciliation"))?;
        cleanup?;
        assert_eq!(sites, expected, "{takeover}");
    }

    Ok(())
}

#[tokio::test]
async fn hostname_takeover_retires_an_invalid_projects_saved_route() -> Result<()> {
    for peer_track in ["8.4", "8.5"] {
        let listeners = crate::host::test_gateway_listeners()?;
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
        let parent_config = "php: 8.4\nroot: public\n";
        let parent = create_project_with_config(tempdir.path(), "parent", parent_config)?;
        let peer = create_project_with_config(
            tempdir.path(),
            "peer",
            &format!("php: {peer_track}\nroot: public\n"),
        )?;
        let other = create_project_with_config(tempdir.path(), "other", parent_config)?;
        link_project_record(&paths, &parent, "old.test", Some("8.4"))?;
        link_project_record(&paths, &peer, "peer.test", Some(peer_track))?;
        link_project_record(&paths, &other, "other.test", Some("8.4"))?;
        let parent_worker = ("8.4", pv_fake::port()?);
        let peer_worker = if peer_track == "8.4" {
            parent_worker
        } else {
            (peer_track, pv_fake::port()?)
        };
        install_route_test_workers(&paths, &BTreeSet::from([parent_worker, peer_worker]))?;
        reconcile_gateway_runtimes(&paths, &listeners).await?;

        let database = Database::open(&paths)?;
        let parent_record = database
            .project_by_path(&parent)?
            .context("parent Project")?;
        let peer_record = database.project_by_path(&peer)?.context("peer Project")?;
        let other_record = database.project_by_path(&other)?.context("other Project")?;
        drop(database);
        let assert_routes = |parent_hostname, peer_hostname, other_hostname| -> Result<()> {
            for (project, worker, hostname) in [
                (&parent_record, parent_worker, parent_hostname),
                (&peer_record, peer_worker, peer_hostname),
                (&other_record, parent_worker, other_hostname),
            ] {
                assert_active_php_route(&paths, project, worker, hostname, hostname)?;
            }
            Ok(())
        };

        let validation_error = if peer_track == "8.4" {
            fs::write_sensitive_file(&parent_record.config_path, "php: [\n")?;
            project_config_error(&parent)?
        } else {
            write_malformed_project_env(&parent)?
        };
        link_project_record(&paths, &peer, "child.old.test", Some(peer_track))?;
        reconcile_gateway_runtimes(&paths, &listeners).await?;
        assert_routes(Some("old.test"), Some("child.old.test"), Some("other.test"))?;
        assert_project_error(&paths, &parent_record.id, &validation_error)?;

        link_project_record(&paths, &parent, "new.test", Some("8.4"))?;
        link_project_record(&paths, &peer, "old.test", Some(peer_track))?;
        link_project_record(&paths, &other, "next.test", Some("8.4"))?;
        reconcile_gateway_runtimes(&paths, &listeners).await?;
        assert_routes(None, Some("old.test"), Some("next.test"))?;
        assert_project_error(&paths, &parent_record.id, &validation_error)?;

        fs::remove_file_if_exists(&parent.join(".env"))?;
        fs::write_sensitive_file(&parent_record.config_path, parent_config)?;
        reconcile_gateway_runtimes(&paths, &listeners).await?;
        assert_routes(Some("new.test"), Some("old.test"), Some("next.test"))?;

        let load_history = || {
            [
                paths.gateway_root_config(),
                paths.worker_root_config("8.4"),
                paths.worker_root_config(peer_track),
            ]
            .iter()
            .map(|root| fake_admin_load_bodies(root))
            .collect::<Result<Vec<_>>>()
        };
        let loads = load_history()?;
        reconcile_gateway_runtimes(&paths, &listeners).await?;
        assert_eq!(load_history()?, loads);

        // Retire a stale route even when no Project claims the released hostname.
        link_project_record(&paths, &parent, "unclaimed.test", Some("8.4"))?;
        fs::write_sensitive_file(&parent_record.config_path, "php: [\n")?;
        let validation_error = project_config_error(&parent)?;
        reconcile_gateway_runtimes(&paths, &listeners).await?;
        assert_routes(None, Some("old.test"), Some("next.test"))?;
        assert_project_error(&paths, &parent_record.id, &validation_error)?;

        runtime_guard.cleanup().await?;
    }

    Ok(())
}

#[tokio::test]
async fn hostname_takeover_recovers_worker_sites_after_gateway_rejection() -> Result<()> {
    for (targeted, config_change, malformed_env) in [
        (true, None, false),
        (false, None, false),
        (true, Some("php: [\n"), false),
        (false, Some("php: [\n"), false),
        (false, Some("serve: false\nphp: 8.4\n"), true),
        (false, Some("serve: false\nphp: 8.4\n"), false),
    ] {
        let listeners = crate::host::test_gateway_listeners()?;
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
        let config = "php: 8.4\nroot: public\n";
        let peer = create_project_with_config(tempdir.path(), "peer", config)?;
        let claimant = create_project_with_config(tempdir.path(), "claimant", config)?;
        let pending_disable =
            config_change.is_some_and(|config| config.starts_with("serve: false"));
        if !pending_disable {
            link_project_record(&paths, &peer, "old.test", Some("8.4"))?;
        }
        let previous_gateway_hostname = (!pending_disable).then_some("old.test");
        link_project_record(&paths, &claimant, "claimant.test", Some("8.4"))?;
        let worker = ("8.4", pv_fake::port()?);
        install_route_test_workers(&paths, &BTreeSet::from([worker]))?;
        reconcile_gateway_runtimes(&paths, &listeners).await?;
        if pending_disable {
            link_project_record(&paths, &peer, "worker-only.test", Some("8.4"))?;
        }
        let database = Database::open(&paths)?;
        let peer_record = database.project_by_path(&peer)?.context("peer Project")?;
        let claimant_record = database
            .project_by_path(&claimant)?
            .context("claimant Project")?;
        drop(database);

        let reconcile = || async {
            if targeted {
                reconcile_project_gateway_runtimes_for_test(&paths, &listeners, &claimant_record.id)
                    .await
            } else {
                reconcile_gateway_runtimes(&paths, &listeners).await
            }
        };
        let reject_gateway = || {
            pv_fake::write_gateway_control(
                &paths.gateway_root_config(),
                json!({"load_statuses": [422]}),
            )
        };
        let assert_rejected = |result| {
            assert!(
                matches!(
                    result,
                    Err(DaemonError::CaddyAdmin(CaddyAdminError::LoadRejected {
                        status: 422,
                        ..
                    }))
                ),
                "{result:?}"
            );
        };

        if !pending_disable {
            link_project_record(&paths, &peer, "worker-only.test", Some("8.4"))?;
        }
        reject_gateway()?;
        assert_rejected(reconcile_gateway_runtimes(&paths, &listeners).await);
        assert_active_php_route(
            &paths,
            &peer_record,
            worker,
            previous_gateway_hostname,
            Some("worker-only.test"),
        )?;

        link_project_record(&paths, &peer, "old.test", Some("8.4"))?;
        link_project_record(&paths, &claimant, "worker-only.test", Some("8.4"))?;
        let validation_error = if let Some(config_change) = config_change {
            fs::write_sensitive_file(&peer_record.config_path, config_change)?;
            let validation_error = if malformed_env {
                Some(write_malformed_project_env(&peer)?)
            } else if !pending_disable {
                Some(project_config_error(&peer)?)
            } else {
                None
            };
            reject_gateway()?;
            assert_rejected(reconcile().await);
            assert_active_php_route(
                &paths,
                &peer_record,
                worker,
                previous_gateway_hostname,
                None,
            )?;
            assert_active_php_route(
                &paths,
                &claimant_record,
                worker,
                Some("claimant.test"),
                Some("worker-only.test"),
            )?;
            if let Some(validation_error) = validation_error.as_deref() {
                assert_project_error(&paths, &peer_record.id, validation_error)?;
            }
            validation_error
        } else {
            None
        };

        reconcile().await?;
        assert_active_php_route(
            &paths,
            &claimant_record,
            worker,
            Some("worker-only.test"),
            Some("worker-only.test"),
        )?;
        let expected_peer = config_change.is_none().then_some("old.test");
        assert_active_php_route(&paths, &peer_record, worker, expected_peer, expected_peer)?;
        if let Some(validation_error) = validation_error {
            assert_project_error(&paths, &peer_record.id, &validation_error)?;
        }

        runtime_guard.cleanup().await?;
    }

    Ok(())
}

#[tokio::test]
async fn invalid_proxy_projects_keep_only_an_owned_saved_hostname() -> Result<()> {
    let listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let port = pv_fake::port()?;
    let proxy = create_project_with_config(tempdir.path(), "proxy", &format!("proxy: {port}\n"))?;
    let link = LinkProjectInput {
        path: proxy.clone(),
        original_path: proxy.clone(),
        primary_hostname: "proxy.test".to_owned(),
        config_path: proxy.join("pv.yml"),
        desired_php_track: None,
    };
    let mut database = Database::open(&paths)?;
    let project_id = database.link_project(link.clone())?.project.id;
    database.finalize_project_reconciliation(ProjectReconciliationStateInput {
        setup_hook_log: None,
        project_id: project_id.clone(),
        link,
        mode: ProjectMode::Served,
        proxy_port: Some(port),
        php_runtime: None,
        env_status: ProjectEnvObservedStatus::Rendered,
        env_message: None,
        env_warnings: Vec::new(),
    })?;
    seed_runtime_ports(&paths, &mut database, &[])?;
    drop(database);
    reconcile_gateway_runtimes(&paths, &listeners).await?;
    let fragment_path = paths
        .gateway_projects_config_dir()
        .join(format!("{project_id}.Caddyfile"));
    let original = fs::read_to_string(&fragment_path)?;
    assert_eq!(original.lines().next(), Some("proxy.test {"));

    fs::write_sensitive_file(&proxy.join("pv.yml"), "proxy: 0\n")?;
    let validation_error = project_config_error(&proxy)?;
    reconcile_gateway_runtimes(&paths, &listeners).await?;
    assert_eq!(fs::read_to_string(&fragment_path)?, original);
    assert_project_error(&paths, &project_id, &validation_error)?;

    link_project_record(&paths, &proxy, "new-proxy.test", None)?;
    reconcile_gateway_runtimes(&paths, &listeners).await?;
    assert!(!fragment_path.exists());
    assert_project_error(&paths, &project_id, &validation_error)?;

    fs::write_sensitive_file(&proxy.join("pv.yml"), &format!("proxy: {port}\n"))?;
    reconcile_gateway_runtimes(&paths, &listeners).await?;
    assert_eq!(
        fs::read_to_string(&fragment_path)?.lines().next(),
        Some("new-proxy.test {")
    );
    fs::write_sensitive_file(
        &proxy.join("pv.yml"),
        &format!("serve: false\nproxy: {port}\n"),
    )?;
    let validation_error = write_malformed_project_env(&proxy)?;
    link_project_record(&paths, &proxy, "pending-proxy.test", None)?;
    for _ in 0..2 {
        reconcile_gateway_runtimes(&paths, &listeners).await?;
        assert!(!fragment_path.exists());
    }
    assert_project_error(&paths, &project_id, &validation_error)?;

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn hostname_takeover_recovery_does_not_restart_a_retired_gateway_site() -> Result<()> {
    let listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let config = "php: 8.4\nroot: public\n";
    let previous = create_project_with_config(tempdir.path(), "previous", config)?;
    let claimant = create_project_with_config(tempdir.path(), "claimant", "php: 8.5\n")?;
    let peer = create_project_with_config(tempdir.path(), "peer", config)?;
    link_project_record(&paths, &previous, "old.test", Some("8.4"))?;
    link_project_record(&paths, &peer, "peer.test", Some("8.4"))?;
    let worker = ("8.4", pv_fake::port()?);
    let missing_worker = ("8.5", pv_fake::port()?);
    install_route_test_workers(&paths, &BTreeSet::from([worker]))?;
    Database::open(&paths)?.assign_port(
        PortRequest::php_worker("8.5", missing_worker.1, missing_worker.1, missing_worker.1),
        |_| true,
    )?;
    reconcile_gateway_runtimes(&paths, &listeners).await?;
    let gateway_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    let database = Database::open(&paths)?;
    let previous_record = database
        .project_by_path(&previous)?
        .context("previous Project")?;
    let peer_record = database.project_by_path(&peer)?.context("peer Project")?;
    drop(database);
    assert_active_php_route(
        &paths,
        &previous_record,
        worker,
        Some("old.test"),
        Some("old.test"),
    )?;

    stop_recorded_runtime_preserving_files(&paths, &paths.gateway_runtime_metadata()).await?;
    link_project_record(&paths, &previous, "renamed.test", Some("8.4"))?;
    fs::write_sensitive_file(&previous_record.config_path, "php: [\n")?;
    let validation_error = project_config_error(&previous)?;
    let peer_error = write_malformed_project_env(&peer)?;
    link_project_record(&paths, &claimant, "old.test", Some("8.5"))?;
    let failure = reconcile_gateway_runtimes(&paths, &listeners).await;
    assert!(
        matches!(failure, Err(DaemonError::UnexpectedProtocolResponse { .. })),
        "{failure:?}"
    );
    let restarted_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
    assert_ne!(gateway_pid, restarted_pid);
    assert!(process_is_alive(restarted_pid)?);

    let claimant_record = Database::open(&paths)?
        .project_by_path(&claimant)?
        .context("claimant Project")?;
    assert_active_php_route(&paths, &previous_record, worker, None, None)?;
    assert_active_php_route(&paths, &claimant_record, missing_worker, None, None)?;
    assert_active_php_route(
        &paths,
        &peer_record,
        worker,
        Some("peer.test"),
        Some("peer.test"),
    )?;
    assert_project_error(&paths, &previous_record.id, &validation_error)?;
    assert_project_error(&paths, &peer_record.id, &peer_error)?;

    let release = paths.home().join("fake-frankenphp-8.5-release");
    write_fake_frankenphp(&release.join("bin/frankenphp"))?;
    Database::open(&paths)?.record_managed_resource_track_installed(
        "frankenphp",
        "8.5",
        "fake-frankenphp-pv1",
        &release,
    )?;
    reconcile_gateway_runtimes(&paths, &listeners).await?;
    assert_active_php_route(&paths, &previous_record, worker, None, None)?;
    assert_active_php_route(
        &paths,
        &claimant_record,
        missing_worker,
        Some("old.test"),
        Some("old.test"),
    )?;
    assert_active_php_route(
        &paths,
        &peer_record,
        worker,
        Some("peer.test"),
        Some("peer.test"),
    )?;
    assert_project_error(&paths, &previous_record.id, &validation_error)?;
    assert_project_error(&paths, &peer_record.id, &peer_error)?;
    runtime_guard.cleanup().await?;

    Ok(())
}

fn write_malformed_project_env(root: &Utf8Path) -> Result<String> {
    fs::write_sensitive_file(&root.join(".env"), "# >>> PV MANAGED\n")?;
    Ok(DaemonError::from(ConfigError::MalformedManagedEnvBlock {
        reason: "start marker without end marker",
    })
    .to_string())
}

fn install_route_test_workers(paths: &PvPaths, workers: &BTreeSet<(&str, u16)>) -> Result<()> {
    let mut database = Database::open(paths)?;
    for &(track, _) in workers {
        let release = paths
            .home()
            .join(format!("fake-frankenphp-{track}-release"));
        write_fake_frankenphp(&release.join("bin/frankenphp"))?;
        database.record_managed_resource_track_installed(
            "frankenphp",
            track,
            "fake-frankenphp-pv1",
            &release,
        )?;
    }
    seed_runtime_ports(
        paths,
        &mut database,
        &workers.iter().copied().collect::<Vec<_>>(),
    )
}

fn assert_active_php_route(
    paths: &PvPaths,
    project: &ProjectRecord,
    (track, port): (&str, u16),
    gateway_hostname: Option<&str>,
    worker_hostname: Option<&str>,
) -> Result<()> {
    let filename = format!("{}.Caddyfile", project.id);
    let site_header = |directory: Utf8PathBuf| -> Result<Option<String>> {
        let path = directory.join(&filename);
        if !fs::path_entry_exists(&path)? {
            return Ok(None);
        }
        let fragment = fs::read_to_string(&path)?;
        Ok(Some(
            fragment
                .lines()
                .next()
                .context("missing site header")?
                .to_owned(),
        ))
    };
    assert_eq!(
        site_header(paths.gateway_projects_config_dir())?,
        gateway_hostname.map(|hostname| format!("{hostname}, *.{hostname} {{")),
        "{} Gateway site",
        project.slug,
    );
    assert_eq!(
        site_header(paths.worker_projects_config_dir(track))?,
        worker_hostname
            .map(|hostname| format!("http://{hostname}:{port}, http://*.{hostname}:{port} {{")),
        "{} PHP {track} site",
        project.slug,
    );
    Ok(())
}

fn project_config_error(root: &Utf8Path) -> Result<String> {
    let error = ProjectConfigFile::read_from_root(root)
        .err()
        .context("expected invalid config")?;
    Ok(DaemonError::from(error).to_string())
}

fn assert_project_error(paths: &PvPaths, project_id: &str, validation_error: &str) -> Result<()> {
    let observed = Database::open(paths)?
        .project_env_observed_state(project_id)?
        .context("missing Project env observed failure")?;
    assert_eq!(observed.status, ProjectEnvObservedStatus::Failed);
    assert_eq!(observed.message.as_deref(), Some(validation_error));
    Ok(())
}

fn write_saved_php_fragments(
    paths: &PvPaths,
    project: &ProjectRecord,
    runtime_key: &str,
    port: u16,
) -> Result<()> {
    let hostname = project
        .primary_hostname
        .as_deref()
        .context("missing Project hostname")?;
    let filename = format!("{}.Caddyfile", project.id);
    fs::write_sensitive_file(
        &paths.gateway_projects_config_dir().join(&filename),
        &render_gateway_project_config(&GatewayProjectRoute {
            id: project.id.clone(),
            render_config: true,
            primary_hostname: hostname.to_owned(),
            upstream: GatewayUpstream::Php(port),
            access_log_path: paths.gateway_access_log(),
        })?,
    )?;
    fs::write_sensitive_file(
        &paths.worker_projects_config_dir(runtime_key).join(filename),
        &render_php_worker_project_config(
            &PhpWorkerProject {
                primary_hostname: hostname.to_owned(),
                project_root: project.path.clone(),
                root: project.path.join("public"),
            },
            port,
        )?,
    )?;
    Ok(())
}

/// Each site block on a PHP worker, as `<document root>: <site addresses>`, with the root relative
/// to `workspace` and the worker's port left out.
fn worker_sites(
    paths: &PvPaths,
    php_track: &str,
    port: u16,
    workspace: &Utf8Path,
) -> Result<Vec<String>> {
    let mut sites = Vec::new();
    for fragment in fs::read_dir_paths(&paths.worker_projects_config_dir(php_track))? {
        let content = fs::read_to_string(&fragment)?;
        let mut addresses = None;
        for line in content.lines() {
            if let Some(header) = line.strip_suffix(" {") {
                addresses = Some(header.replace(&format!(":{port}"), ""));
            } else if let Some(root) = line.trim().strip_prefix("root * ")
                && let Some(addresses) = &addresses
            {
                let root = root.trim_matches('"');
                let root = root.strip_prefix(&format!("{workspace}/")).unwrap_or(root);
                sites.push(format!("{root}: {addresses}"));
            }
        }
    }
    sites.sort();

    Ok(sites)
}

#[tokio::test]
async fn worker_reconciliation_keeps_accepted_config_and_replaces_unready_worker() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("acme");
    let frankenphp_release = tempdir.path().join("fake-frankenphp-release");
    write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;
    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;

    let ports = available_loopback_ports(4)?;
    let old_worker_port = ports[2];
    let new_worker_port = ports[3];
    let mut database = Database::open(&paths)?;
    let project = database
        .link_project(LinkProjectInput {
            path: project_root.clone(),
            original_path: project_root.clone(),
            primary_hostname: "acme.test".to_owned(),
            config_path: project_root.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &frankenphp_release,
    )?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", old_worker_port)])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let first_worker_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    let fragment_path = paths
        .worker_projects_config_dir("8.4")
        .join(format!("{}.Caddyfile", project.id));
    let previous_fragment = fs::read_to_string(&fragment_path)?;

    let mut database = Database::open(&paths)?;
    database.release_port(PortOwner::PhpWorker {
        php_runtime_key: "8.4".to_owned(),
    })?;
    database.assign_port(
        PortRequest::php_worker("8.4", new_worker_port, new_worker_port, new_worker_port),
        |_port| true,
    )?;
    drop(database);
    // The fake accepts the load without applying it, so the new port never opens.
    pv_fake::write_gateway_control(
        &paths.worker_root_config("8.4"),
        json!({"apply_load": [false]}),
    )?;

    let result = reconcile_past(
        &RUNTIME_RELOAD_READINESS_TIMEOUT,
        daemon::gateway::reconcile_gateway_runtimes(&paths, &gateway_listeners),
    )
    .await?;
    let unready_worker_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    let desired_fragment = fs::read_to_string(&fragment_path)?;
    let load_count = fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len();
    let pending_metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.worker_runtime_metadata("8.4"))?)?;

    let retry = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    let replacement_worker_pid =
        required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    let replacement_metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.worker_runtime_metadata("8.4"))?)?;
    let first_worker_exit = wait_for_process_exit(first_worker_pid).await;

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;

    assert!(
        matches!(&result, Err(DaemonError::ReadinessTimedOut { .. })),
        "{result:?}"
    );
    assert_eq!(unready_worker_pid, first_worker_pid);
    assert_ne!(desired_fragment, previous_fragment);
    assert_eq!(load_count, 1);
    assert_eq!(pending_metadata["replacement_required"], true);
    assert!(pending_metadata["applied_config_fingerprint"].is_null());
    // The next pass replaces the worker instead of loading it again.
    assert_eq!(retry?, GATEWAY_RECONCILIATION_SUMMARY);
    first_worker_exit?;
    assert_ne!(replacement_worker_pid, first_worker_pid);
    assert_ne!(replacement_metadata["replacement_required"], true);
    assert_eq!(
        replacement_metadata["applied_config_fingerprint"],
        pending_metadata["desired_config_fingerprint"]
    );
    assert_eq!(fs::read_to_string(&fragment_path)?, desired_fragment);

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_confirms_reverted_desired_config_without_reload() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let caddy_release = tempdir.path().join("fake-caddy-release");
    write_fake_caddy(&caddy_release.join("bin/caddy"))?;

    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    seed_runtime_ports(&paths, &mut database, &[])?;
    drop(database);

    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let initial_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let mut metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.gateway_runtime_metadata())?)?;
    metadata["desired_config_fingerprint"] = json!("sha256:v1:unapplied");
    fs::write_sensitive_file(
        &paths.gateway_runtime_metadata(),
        &serde_json::to_string(&metadata)?,
    )?;
    let initial_loads = fake_admin_load_bodies(&paths.gateway_root_config())?;

    let result = reconcile_gateway_runtimes(&paths, &gateway_listeners).await;
    let final_gateway_pid = runtime_metadata_pid(&paths.gateway_runtime_metadata())?
        .ok_or_else(|| anyhow::anyhow!("expected gateway runtime metadata"))?;
    let final_metadata: Value =
        serde_json::from_str(&fs::read_to_string(&paths.gateway_runtime_metadata())?)?;
    let final_loads = fake_admin_load_bodies(&paths.gateway_root_config())?;

    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    result?;

    assert_eq!(final_gateway_pid, initial_gateway_pid);
    assert_eq!(final_loads, initial_loads);
    assert_eq!(
        final_metadata["desired_config_fingerprint"],
        final_metadata["applied_config_fingerprint"]
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

fn assert_worker_command(paths: &PvPaths, php_track: &str, expected: &Utf8Path) -> Result<()> {
    let metadata = fs::read_to_string(&paths.worker_runtime_metadata(php_track))?;
    let metadata: serde_json::Value = serde_json::from_str(&metadata)?;

    assert_eq!(metadata["command"], expected.as_str());

    Ok(())
}

#[tokio::test]
async fn runtime_plan_groups_linked_projects_by_php_track() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let acme = tempdir.path().join("acme");
    let other = tempdir.path().join("other/api");

    create_project(
        &acme,
        r#"php: "8.4"
root: public
"#,
    )?;
    create_project(
        &other,
        r#"php: "8.3"
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    database.link_project(LinkProjectInput {
        path: acme.clone(),
        original_path: acme.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: acme.join("pv.yml"),
        desired_php_track: None,
    })?;
    database.link_project(LinkProjectInput {
        path: other.clone(),
        original_path: other.clone(),
        primary_hostname: "other.test".to_owned(),
        config_path: other.join("pv.yml"),
        desired_php_track: None,
    })?;
    seed_stable_runtime_plan_ports(&mut database, &["8.4", "8.3"])?;
    drop(database);

    let plan = build_runtime_plan(&paths)?;

    assert_runtime_plan_snapshot("runtime_plan_groups_linked_projects_by_php_track", plan);

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_plan_excludes_resource_only_project_with_explicit_php() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let served = tempdir.path().join("served");
    let resource_only = tempdir.path().join("resource-only");
    create_project(&served, "php: \"8.4\"\n")?;
    create_project(&resource_only, "serve: false\nphp: \"8.4\"\n")?;

    let mut database = Database::open(&paths)?;
    let served = database
        .link_project(LinkProjectInput {
            path: served.clone(),
            original_path: served.clone(),
            primary_hostname: "served.test".to_owned(),
            config_path: served.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    let resource_only = database
        .link_project_with_mode(
            LinkProjectInput {
                path: resource_only.clone(),
                original_path: resource_only.clone(),
                primary_hostname: "ignored.test".to_owned(),
                config_path: resource_only.join("pv.yml"),
                desired_php_track: Some("8.4".to_owned()),
            },
            ProjectMode::ResourceOnly,
        )?
        .project;
    seed_stable_runtime_plan_ports(&mut database, &["8.4"])?;
    drop(database);

    let plan = build_runtime_plan(&paths)?;
    let project_ids = plan
        .workers
        .iter()
        .flat_map(|worker| worker.projects.iter())
        .map(|project| project.id.as_str())
        .collect::<Vec<_>>();

    assert_eq!(project_ids, [served.id.as_str()]);
    assert!(!project_ids.contains(&resource_only.id.as_str()));

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_plan_holds_a_discovered_worktree_until_its_first_reconciliation() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let source_path = tempdir.path().join("acme");
    let worktree_path = tempdir.path().join("worktrees/feat");
    create_project(&source_path, "php: \"8.4\"\n")?;
    create_project(&worktree_path, "php: \"8.4\"\n")?;

    let mut database = Database::open(&paths)?;
    let source = database
        .link_project(LinkProjectInput {
            path: source_path.clone(),
            original_path: source_path.clone(),
            primary_hostname: "acme.test".to_owned(),
            config_path: source_path.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    let worktree = database.link_discovered_project(LinkDiscoveredProjectInput {
        source_project_id: source.id.clone(),
        worktree_id: "w1".to_owned(),
        worktree_name: "feat".to_owned(),
        path: worktree_path.clone(),
        config_path: worktree_path.join("pv.yml"),
        mode: ProjectMode::Served,
    })?;
    seed_stable_runtime_plan_ports(&mut database, &["8.4"])?;
    drop(database);
    let planned_project_ids = |paths: &PvPaths| -> Result<BTreeSet<String>> {
        Ok(build_runtime_plan(paths)?
            .workers
            .iter()
            .flat_map(|worker| worker.projects.iter())
            .map(|project| project.id.clone())
            .collect())
    };

    let held = planned_project_ids(&paths)?;
    Database::open(&paths)?.finalize_project_reconciliation(ProjectReconciliationStateInput {
        proxy_port: None,
        setup_hook_log: None,
        project_id: worktree.id.clone(),
        link: LinkProjectInput {
            path: worktree_path.clone(),
            original_path: worktree_path.clone(),
            primary_hostname: "acme-feat.test".to_owned(),
            config_path: worktree_path.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        },
        mode: ProjectMode::Served,
        php_runtime: Some(ProjectPhpRuntimeInput {
            track: "8.4".to_owned(),
            requested_extensions: Vec::new(),
            loaded_extensions: Vec::new(),
            ignored_extensions: Vec::new(),
        }),
        env_status: ProjectEnvObservedStatus::Rendered,
        env_message: None,
        env_warnings: Vec::new(),
    })?;
    let released = planned_project_ids(&paths)?;

    assert_eq!(held, BTreeSet::from([source.id.clone()]));
    assert_eq!(released, BTreeSet::from([source.id, worktree.id]));

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_plan_preserves_served_project_while_resource_only_transition_is_pending()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("served");
    create_project(&project_root, "php: \"8.4\"\n")?;

    let mut database = Database::open(&paths)?;
    let project = database
        .link_project(LinkProjectInput {
            path: project_root.clone(),
            original_path: project_root.clone(),
            primary_hostname: "served.test".to_owned(),
            config_path: project_root.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    seed_stable_runtime_plan_ports(&mut database, &["8.4"])?;
    drop(database);
    fs::write_sensitive_file(&project_root.join("pv.yml"), "serve: false\nphp: \"8.4\"\n")?;

    let plan = build_runtime_plan(&paths)?;
    let planned_project = plan
        .workers
        .iter()
        .flat_map(|worker| worker.projects.iter())
        .find(|candidate| candidate.id == project.id)
        .ok_or_else(|| anyhow::anyhow!("expected persisted served Project in runtime plan"))?;

    assert!(!planned_project.render_config);
    assert_eq!(planned_project.primary_hostname, "served.test");

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_runtime_plan_groups_projects_by_php_track_and_extensions() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    for (name, extensions) in [
        ("acme", "redis"),
        ("api", "xdebug, redis, imagick"),
        ("sql", "redis, pdo_sqlsrv"),
    ] {
        let project = create_project_with_config(
            tempdir.path(),
            name,
            &format!("php:\n  version: 8.4\n  extensions: [{extensions}]\n"),
        )?;
        link_project_record(&paths, &project, &format!("{name}.test"), Some("8.4"))?;
    }
    seed_installed_php_with_extensions(&paths, "8.4", &["redis", "xdebug", "pdo_sqlsrv"])?;
    let release = tempdir.path().join("frankenphp-release");
    seed_installed_frankenphp_with_extensions(
        &paths,
        "8.4",
        &release,
        &["redis", "xdebug", "imagick"],
    )?;
    write_fake_frankenphp(&release.join("bin/frankenphp"))?;

    let ports = available_loopback_ports(4)?;
    seed_runtime_ports(
        &paths,
        &mut Database::open(&paths)?,
        &[("8.4+redis", ports[2]), ("8.4+redis+xdebug", ports[3])],
    )?;
    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;

    let plan = build_runtime_plan(&paths)?;
    let workers = plan
        .workers
        .iter()
        .map(|worker| {
            (
                worker.runtime_key.as_str(),
                worker
                    .projects
                    .iter()
                    .map(|project| project.primary_hostname.as_str())
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        workers,
        [
            ("8.4+redis", vec!["acme.test", "sql.test"]),
            ("8.4+redis+xdebug", vec!["api.test"]),
        ]
    );
    assert!(
        !paths
            .worker_runtime_metadata("8.4+pdo_sqlsrv+redis")
            .exists()
    );
    let command = CaddyCliCommand::frankenphp(release.join("bin/frankenphp"));
    let spec = worker_process_spec(&paths, &plan.workers[0], &command, &release)?;
    let (_, overlay) = spec
        .private_environment
        .get("PHP_INI_SCAN_DIR")
        .and_then(|scan_dir| scan_dir.rsplit_once(':'))
        .context("expected a worker extension overlay")?;
    let overlay = Utf8Path::new(overlay);
    let runtime_dir = paths.config().join("php-runtimes/8.4+redis");
    let components = overlay
        .strip_prefix(&runtime_dir)?
        .iter()
        .collect::<Vec<_>>();
    let [digest, "conf.d"] = components.as_slice() else {
        bail!("expected a worker overlay under a digest directory: {overlay}");
    };
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let ini = overlay.join("50-pv-extensions.ini");
    assert_eq!(fs::read_dir_paths(overlay)?, slice::from_ref(&ini));
    assert_eq!(
        fs::read_to_string(&ini)?,
        format!("extension={release}/lib/frankenphp/extensions/redis.so\n"),
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_plan_resolves_latest_php_track_from_cached_manifest() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("latest-project");
    seed_php_manifest(&paths, "8.4")?;
    create_project(
        &project_root,
        r#"php: latest
root: public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "latest.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: None,
    })?;
    seed_stable_runtime_plan_ports(&mut database, &["8.4"])?;
    drop(database);

    let plan = build_runtime_plan(&paths)?;

    assert_runtime_plan_snapshot(
        "runtime_plan_resolves_latest_php_track_from_cached_manifest",
        plan,
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_plan_defaults_root_to_public_directory_without_config() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("configless-project");
    seed_php_manifest(&paths, "8.4")?;
    create_project_without_config(&project_root, true)?;

    let mut database = Database::open(&paths)?;
    database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "configless.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: None,
    })?;
    seed_stable_runtime_plan_ports(&mut database, &["8.4"])?;
    drop(database);

    let plan = build_runtime_plan(&paths)?;

    assert_runtime_plan_snapshot(
        "runtime_plan_defaults_root_to_public_directory_without_config",
        plan,
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_plan_defaults_root_to_project_root_without_public_directory() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("configless-static-project");
    seed_php_manifest(&paths, "8.4")?;
    create_project_without_config(&project_root, false)?;

    let mut database = Database::open(&paths)?;
    database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: project_root.clone(),
        primary_hostname: "static.test".to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: None,
    })?;
    seed_stable_runtime_plan_ports(&mut database, &["8.4"])?;
    drop(database);

    let plan = build_runtime_plan(&paths)?;

    assert_runtime_plan_snapshot(
        "runtime_plan_defaults_root_to_project_root_without_public_directory",
        plan,
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_plan_uses_project_root_not_original_or_config_path() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = tempdir.path().join("canonical-project");
    let original_path = tempdir.path().join("typed-project-path");
    let stored_config_path = tempdir.path().join("stale-config-location/pv.yml");

    create_project(
        &project_root,
        r#"php: "8.4"
root: public
"#,
    )?;
    fs::write_sensitive_file(
        &stored_config_path,
        r#"php: "8.3"
root: other-public
"#,
    )?;

    let mut database = Database::open(&paths)?;
    database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path,
        primary_hostname: "acme.test".to_owned(),
        config_path: stored_config_path,
        desired_php_track: None,
    })?;
    seed_stable_runtime_plan_ports(&mut database, &["8.4"])?;
    drop(database);

    let plan = build_runtime_plan(&paths)?;

    assert_runtime_plan_snapshot(
        "runtime_plan_uses_project_root_not_original_or_config_path",
        plan,
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn gateway_config_validation_failure_preserves_active_config_and_cleans_candidate()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    fs::ensure_layout(&paths)?;
    fs::write_sensitive_file(&paths.gateway_root_config(), "previous config\n")?;
    let mut candidate_path = None;

    let result = promote_validated_config_for_test(
        &paths.gateway_root_config(),
        "new config\n",
        |candidate| {
            candidate_path = Some(candidate.to_path_buf());
            Err(DaemonError::UnexpectedProtocolResponse {
                reason: "validation failed".to_owned(),
            })
        },
    );

    assert!(matches!(
        result,
        Err(DaemonError::UnexpectedProtocolResponse { .. })
    ));
    assert_eq!(
        fs::read_to_string(&paths.gateway_root_config())?,
        "previous config\n"
    );
    let candidate_removed = candidate_path
        .as_ref()
        .is_some_and(|candidate| !candidate.exists());
    assert!(candidate_removed);

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn frankenphp_config_validation_reports_process_failures() -> Result<()> {
    let tempdir = tempdir()?;
    let validator = write_failing_validator(&tempdir.path().join("validator"))?;
    let config_path = tempdir.path().join("Caddyfile");
    fs::write_sensitive_file(&config_path, "invalid config\n")?;

    let result = validate_config(
        &CaddyCliCommand::frankenphp(validator),
        &config_path,
        &BTreeMap::new(),
    )
    .await;

    assert!(matches!(
        result,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason.contains("stdout=validator stdout") && reason.contains("stderr=validator stderr")
    ));

    Ok(())
}

#[tokio::test]
async fn caddy_cli_command_and_process_specs_are_stable() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let gateway_command = CaddyCliCommand::caddy(tempdir.path().join("caddy"));
    let worker_command = CaddyCliCommand::frankenphp(tempdir.path().join("frankenphp"));
    let gateway = gateway_process_spec(&paths, &gateway_command);
    let worker_plan = php_worker_plan("8.4");
    let worker = worker_process_spec(&paths, &worker_plan, &worker_command, tempdir.path())?;

    assert_eq!(
        gateway
            .private_environment
            .get("XDG_CONFIG_HOME")
            .map(String::as_str),
        Some(paths.config().as_str())
    );
    assert_eq!(
        gateway
            .private_environment
            .get("XDG_DATA_HOME")
            .map(String::as_str),
        Some(paths.certificates().as_str())
    );
    assert_eq!(
        worker
            .private_environment
            .get("XDG_CONFIG_HOME")
            .map(String::as_str),
        Some(paths.config().as_str())
    );
    assert_eq!(
        worker
            .private_environment
            .get("XDG_DATA_HOME")
            .map(String::as_str),
        Some(paths.certificates().as_str())
    );
    assert_eq!(gateway.private_environment.get("PHPRC"), None);
    assert_eq!(gateway.private_environment.get("PHP_INI_SCAN_DIR"), None);
    assert_eq!(
        worker.private_environment.get("PHPRC").map(String::as_str),
        Some(paths.resources().join("php/8.4/etc").as_str())
    );
    assert_eq!(
        worker
            .private_environment
            .get("PHP_INI_SCAN_DIR")
            .map(String::as_str),
        Some(paths.resources().join("php/8.4/etc/conf.d").as_str())
    );
    assert_eq!(gateway.resource_name, "caddy");
    assert_eq!(gateway.track, "2");
    assert_eq!(gateway.log_path, paths.gateway_supervisor_log());
    assert_eq!(worker.resource_name, "frankenphp");
    assert_eq!(worker.track, "8.4");

    assert_process_spec_snapshot(
        tempdir.path(),
        (
            gateway_command.validate_arguments(&paths.gateway_root_config()),
            gateway_command.run_arguments(&paths.gateway_root_config()),
            gateway,
            worker,
        ),
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn frankenphp_config_validation_receives_xdg_environment() -> Result<()> {
    let tempdir = tempdir()?;
    let validator = tempdir.path().join("env-validator");
    let config_path = tempdir.path().join("Caddyfile");
    let xdg_config_home = tempdir.path().join("pv-config");
    let xdg_data_home = tempdir.path().join("pv-data");
    let observed_config_home = tempdir.path().join("observed-config-home");
    let observed_data_home = tempdir.path().join("observed-data-home");
    let observed_phprc = tempdir.path().join("observed-phprc");
    let observed_scan_dir = tempdir.path().join("observed-scan-dir");
    fs::write_sensitive_file(
        &validator,
        &format!(
            r#"#!/bin/sh
set -eu
printf '%s' "${{XDG_CONFIG_HOME}}" > {}
printf '%s' "${{XDG_DATA_HOME}}" > {}
printf '%s' "${{PHPRC}}" > {}
printf '%s' "${{PHP_INI_SCAN_DIR}}" > {}
exit 0
"#,
            shell_single_quoted(observed_config_home.as_str()),
            shell_single_quoted(observed_data_home.as_str()),
            shell_single_quoted(observed_phprc.as_str()),
            shell_single_quoted(observed_scan_dir.as_str()),
        ),
    )?;
    set_executable(&validator)?;
    fs::write_sensitive_file(&config_path, "{}\n")?;
    let private_environment = BTreeMap::from([
        (
            "XDG_CONFIG_HOME".to_owned(),
            xdg_config_home.as_str().to_owned(),
        ),
        (
            "XDG_DATA_HOME".to_owned(),
            xdg_data_home.as_str().to_owned(),
        ),
        (
            "PHPRC".to_owned(),
            tempdir.path().join("php/etc").as_str().to_owned(),
        ),
        (
            "PHP_INI_SCAN_DIR".to_owned(),
            tempdir.path().join("php/etc/conf.d").as_str().to_owned(),
        ),
    ]);

    validate_config(
        &CaddyCliCommand::frankenphp(&validator),
        &config_path,
        &private_environment,
    )
    .await?;

    assert_eq!(
        state::testing::read_to_string(&observed_config_home)?,
        xdg_config_home.as_str()
    );
    assert_eq!(
        state::testing::read_to_string(&observed_data_home)?,
        xdg_data_home.as_str()
    );
    assert_eq!(
        state::testing::read_to_string(&observed_phprc)?,
        tempdir.path().join("php/etc").to_string()
    );
    assert_eq!(
        state::testing::read_to_string(&observed_scan_dir)?,
        tempdir.path().join("php/etc/conf.d").to_string()
    );

    Ok(())
}

#[tokio::test]
async fn gateway_config_validation_strips_parent_php_ini_env_when_private_env_omits_it()
-> Result<()> {
    let tempdir = tempdir()?;
    let output = run_ignored_test_with_parent_php_ini_env(
        "gateway_reconciliation::gateway_config_validation_strips_parent_php_ini_env_inner",
        tempdir.path(),
    )?;

    assert_nested_test_succeeded(output)
}

#[tokio::test]
#[ignore]
async fn gateway_config_validation_strips_parent_php_ini_env_inner() -> Result<()> {
    let root = Utf8Path::new(".");
    let validator = root.join("env-validator");
    let config_path = root.join("Caddyfile");
    let observed_phprc = root.join("observed-phprc");
    let observed_scan_dir = root.join("observed-scan-dir");
    fs::write_sensitive_file(
        &validator,
        &format!(
            r#"#!/bin/sh
set -eu
printf '%s' "${{PHPRC-}}" > {}
printf '%s' "${{PHP_INI_SCAN_DIR-}}" > {}
exit 0
"#,
            shell_single_quoted(observed_phprc.as_str()),
            shell_single_quoted(observed_scan_dir.as_str()),
        ),
    )?;
    set_executable(&validator)?;
    fs::write_sensitive_file(&config_path, "{}\n")?;
    let command = CaddyCliCommand::caddy(&validator);
    let paths = PvPaths::for_home(root.join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let private_environment = gateway_process_spec(&paths, &command).private_environment;

    validate_config(&command, &config_path, &private_environment).await?;

    assert_eq!(state::testing::read_to_string(&observed_phprc)?, "");
    assert_eq!(state::testing::read_to_string(&observed_scan_dir)?, "");

    runtime_guard.cleanup().await?;

    Ok(())
}

#[tokio::test]
async fn worker_config_validation_keeps_private_php_ini_env_after_parent_removal() -> Result<()> {
    let tempdir = tempdir()?;
    let output = run_ignored_test_with_parent_php_ini_env(
        "gateway_reconciliation::worker_config_validation_keeps_private_php_ini_env_after_parent_removal_inner",
        tempdir.path(),
    )?;

    assert_nested_test_succeeded(output)
}

#[tokio::test]
#[ignore]
async fn worker_config_validation_keeps_private_php_ini_env_after_parent_removal_inner()
-> Result<()> {
    let root = Utf8Path::new(".");
    let validator = root.join("env-validator");
    let config_path = root.join("Caddyfile");
    let observed_phprc = root.join("observed-phprc");
    let observed_scan_dir = root.join("observed-scan-dir");
    fs::write_sensitive_file(
        &validator,
        &format!(
            r#"#!/bin/sh
set -eu
printf '%s' "${{PHPRC-}}" > {}
printf '%s' "${{PHP_INI_SCAN_DIR-}}" > {}
exit 0
"#,
            shell_single_quoted(observed_phprc.as_str()),
            shell_single_quoted(observed_scan_dir.as_str()),
        ),
    )?;
    set_executable(&validator)?;
    fs::write_sensitive_file(&config_path, "{}\n")?;
    let command = CaddyCliCommand::frankenphp(&validator);
    let paths = PvPaths::for_home(root.join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let expected_phprc = paths.resources().join("php/8.4/etc").to_string();
    let expected_scan_dir = paths.resources().join("php/8.4/etc/conf.d").to_string();
    let worker_plan = php_worker_plan("8.4");
    let private_environment =
        worker_process_spec(&paths, &worker_plan, &command, root)?.private_environment;

    validate_config(&command, &config_path, &private_environment).await?;

    assert_eq!(
        state::testing::read_to_string(&observed_phprc)?,
        expected_phprc
    );
    assert_eq!(
        state::testing::read_to_string(&observed_scan_dir)?,
        expected_scan_dir
    );

    runtime_guard.cleanup().await?;

    Ok(())
}

fn create_project(project_root: &Utf8Path, config_source: &str) -> Result<()> {
    fs::write_sensitive_file(&project_root.join("public/index.php"), "<?php\n")?;
    fs::write_sensitive_file(&project_root.join("pv.yml"), config_source)?;

    Ok(())
}

fn create_project_with_config(
    workspace_root: &Utf8Path,
    project_name: &str,
    config_source: &str,
) -> Result<camino::Utf8PathBuf> {
    let project_root = workspace_root.join(project_name);

    create_project(&project_root, config_source)?;

    Ok(project_root)
}

fn create_project_without_config(project_root: &Utf8Path, public_directory: bool) -> Result<()> {
    let index_path = if public_directory {
        project_root.join("public/index.php")
    } else {
        project_root.join("index.php")
    };
    fs::write_sensitive_file(&index_path, "<?php\n")?;

    Ok(())
}

fn php_worker_plan(runtime_key: &str) -> daemon::gateway::PhpWorkerRuntimePlan {
    daemon::gateway::PhpWorkerRuntimePlan {
        php_track: "8.4".to_owned(),
        runtime_key: runtime_key.to_owned(),
        port: RUNTIME_PORT_FALLBACK_START,
        admin_socket_path: Utf8PathBuf::from("/tmp/pv-worker-admin.sock"),
        projects: Vec::new(),
    }
}

fn write_failing_validator(path: &Utf8Path) -> Result<camino::Utf8PathBuf> {
    fs::write_sensitive_file(
        path,
        "#!/bin/sh\necho validator stdout\necho validator stderr >&2\nexit 42\n",
    )?;
    set_executable(path)?;

    Ok(path.to_path_buf())
}

fn write_failing_config_validator(path: &Utf8Path) -> Result<()> {
    fs::write_sensitive_file(
        path,
        r#"#!/bin/sh
set -eu

if [ "$1" = "validate" ]; then
  echo validation failed >&2
  exit 42
fi

exit 2
"#,
    )?;
    set_executable(path)?;

    Ok(())
}

fn write_hanging_frankenphp_validator(path: &Utf8Path, child_pid_path: &Utf8Path) -> Result<()> {
    fs::write_sensitive_file(
        path,
        &format!(
            r#"#!/bin/sh
set -eu

if [ "$1" = "validate" ]; then
  sleep 150 &
  echo "$!" > {temporary}
  mv {temporary} {published}
  wait "$!"
fi

exit 2
"#,
            temporary = shell_single_quoted(&format!("{child_pid_path}.tmp")),
            published = shell_single_quoted(child_pid_path.as_str()),
        ),
    )?;
    set_executable(path)?;

    Ok(())
}

fn write_fake_frankenphp(path: &Utf8Path) -> Result<()> {
    pv_fake::install(path, Persona::FrankenPhp)?;

    Ok(())
}

fn ensure_fake_caddy(paths: &PvPaths) -> Result<()> {
    let release_path = paths.home().join("fake-caddy-release");
    let executable = release_path.join("bin/caddy");
    let mut database = Database::open(paths)?;
    if database
        .managed_resource_tracks()?
        .iter()
        .any(|record| record.resource_name == "caddy" && record.track == "2")
    {
        return Ok(());
    }

    write_fake_caddy(&executable)?;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &release_path,
    )?;

    Ok(())
}

fn write_fake_caddy(path: &Utf8Path) -> Result<()> {
    pv_fake::install(path, Persona::Caddy)?;

    Ok(())
}

/// Lets a [`write_fast_exit_runtime`] runtime exit once PV has recorded it as started, so it exits
/// while PV waits for it to become ready.
async fn release_fast_exit_runtime(metadata_path: &Utf8Path, go: &Utf8Path) -> Result<()> {
    loop {
        if let Ok(metadata) = fs::read_to_string(metadata_path)
            && serde_json::from_str::<Value>(&metadata)?["replacement_required"] == true
        {
            fs::write_sensitive_file(go, "")?;
            return Ok(());
        }
        clock::poll(Duration::from_millis(5)).await;
    }
}

/// Writes a runtime that exits once `go` exists; see [`release_fast_exit_runtime`].
fn write_fast_exit_runtime(path: &Utf8Path, go: &Utf8Path) -> Result<()> {
    fs::write_sensitive_file(
        path,
        &format!(
            r#"#!/bin/sh
set -eu

if [ "$1" = "validate" ]; then
  exit 0
fi

if [ "$1" = "run" ]; then
  attempt=0
  while [ ! -f '{go}' ]; do
    [ "$attempt" -lt 15000 ] || exit 91
    attempt=$((attempt + 1))
    sleep 0.01
  done
  exit 42
fi

exit 2
"#
        ),
    )?;
    set_executable(path)?;

    Ok(())
}

fn fake_admin_load_bodies(config_path: &Utf8Path) -> Result<Vec<Vec<u8>>> {
    let directory = config_path.parent().unwrap_or_else(|| Utf8Path::new("."));
    let mut paths = fs::read_dir_paths(directory)?
        .into_iter()
        // Skip the fake's in-flight atomic-write temp files, which vanish once renamed.
        .filter(|path| {
            path.file_name().is_some_and(|file_name| {
                file_name.starts_with("fake-admin-load-") && file_name.ends_with(".bin")
            })
        })
        .collect::<Vec<_>>();
    paths.sort_unstable();

    paths.into_iter().map(read_test_bytes).collect()
}

fn fake_validator_spawns(config_path: &Utf8Path) -> Result<usize> {
    let path = config_path
        .parent()
        .unwrap_or_else(|| Utf8Path::new("."))
        .join("fake-validator-spawns.log");
    if !path.exists() {
        return Ok(0);
    }

    Ok(fs::read_to_string(&path)?.lines().count())
}

fn fake_admin_requests(config_path: &Utf8Path) -> Result<Vec<Value>> {
    let path = config_path
        .parent()
        .unwrap_or_else(|| Utf8Path::new("."))
        .join("fake-admin-requests.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }

    fs::read_to_string(&path)?
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn fake_admin_current_bytes(config_path: &Utf8Path) -> Result<Vec<u8>> {
    let path = config_path
        .parent()
        .unwrap_or_else(|| Utf8Path::new("."))
        .join("fake-admin-current.bin");
    read_test_bytes(path)
}

#[expect(
    clippy::disallowed_methods,
    reason = "stateful admin fixture assertions must compare exact request bytes"
)]
fn read_test_bytes(path: Utf8PathBuf) -> Result<Vec<u8>> {
    Ok(std::fs::read(path)?)
}

fn shell_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn run_ignored_test_with_parent_php_ini_env(
    test_name: &str,
    working_dir: &Utf8Path,
) -> Result<Output> {
    let mut command = TestProcessCommand::new(current_test_binary()?);
    command
        .args(["--exact", test_name, "--ignored", "--nocapture"])
        .current_dir(working_dir)
        .env("PHPRC", "parent-phprc")
        .env("PHP_INI_SCAN_DIR", "parent-scan-dir");

    Ok(command.output()?)
}

fn current_test_binary() -> Result<OsString> {
    std::env::args_os()
        .next()
        .ok_or_else(|| anyhow::anyhow!("test binary path was missing"))
}

fn assert_nested_test_succeeded(output: Output) -> Result<()> {
    // A name that matches no test also exits successfully, so the run must report one pass.
    if output.status.success() && String::from_utf8_lossy(&output.stdout).contains(" 1 passed;") {
        return Ok(());
    }

    anyhow::bail!(
        "nested test failed: status={}; stdout={}; stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn seed_stable_runtime_plan_ports(database: &mut Database, php_tracks: &[&str]) -> Result<()> {
    for (index, php_track) in php_tracks.iter().enumerate() {
        let preferred_port = RUNTIME_PORT_FALLBACK_START + u16::try_from(index)?;
        database.assign_port(
            PortRequest::php_worker(
                *php_track,
                preferred_port,
                RUNTIME_PORT_FALLBACK_START,
                RUNTIME_PORT_FALLBACK_END,
            ),
            |_port| true,
        )?;
    }

    Ok(())
}

fn link_project_record(
    paths: &PvPaths,
    project_root: &Utf8Path,
    primary_hostname: &str,
    desired_php_track: Option<&str>,
) -> Result<()> {
    let mut database = Database::open(paths)?;

    database.link_project(LinkProjectInput {
        path: project_root.to_path_buf(),
        original_path: project_root.to_path_buf(),
        primary_hostname: primary_hostname.to_owned(),
        config_path: project_root.join("pv.yml"),
        desired_php_track: desired_php_track.map(str::to_owned),
    })?;

    Ok(())
}

fn seed_installed_php_with_extensions(
    paths: &PvPaths,
    track: &str,
    extensions: &[&str],
) -> Result<camino::Utf8PathBuf> {
    let release = paths
        .home()
        .join(format!("{track}-php-release"))
        .to_path_buf();
    let directory = "lib/php/extensions";
    let metadata = extension_metadata(extensions, directory)?;
    let mut database = Database::open(paths)?;

    fs::write_sensitive_file(&release.join("bin/php"), "#!/bin/sh\n")?;
    fs::write_sensitive_file(&release.join("share/pv/php-extensions.json"), &metadata)?;
    for extension in extensions {
        fs::write_sensitive_file(&release.join(format!("{directory}/{extension}.so")), "")?;
    }
    database.record_managed_resource_track_installed("php", track, "8.4.8-pv1", &release)?;

    Ok(release)
}

fn seed_installed_frankenphp_with_extensions(
    paths: &PvPaths,
    track: &str,
    release: &Utf8Path,
    extensions: &[&str],
) -> Result<()> {
    let directory = "lib/frankenphp/extensions";
    let metadata = extension_metadata(extensions, directory)?;
    let mut database = Database::open(paths)?;

    fs::write_sensitive_file(&release.join("bin/frankenphp"), "#!/bin/sh\n")?;
    fs::write_sensitive_file(&release.join("share/pv/php-extensions.json"), &metadata)?;
    for extension in extensions {
        fs::write_sensitive_file(&release.join(format!("{directory}/{extension}.so")), "")?;
    }
    database.record_managed_resource_track_installed("frankenphp", track, "8.4.8-pv1", release)?;

    Ok(())
}

fn extension_metadata(extensions: &[&str], directory: &str) -> Result<String> {
    let modules = extensions
        .iter()
        .map(|extension| {
            json!({
                "name": extension,
                "load_kind": if *extension == "xdebug" { "zend_extension" } else { "extension" },
                "path": format!("{directory}/{extension}.so"),
            })
        })
        .collect::<Vec<_>>();

    Ok(serde_json::to_string(&modules)?)
}

fn seed_runtime_ports(
    paths: &PvPaths,
    database: &mut Database,
    php_workers: &[(&str, u16)],
) -> Result<()> {
    seed_gateway_test_tls(paths)?;
    for (php_track, port) in php_workers {
        database.assign_port(
            PortRequest::php_worker(*php_track, *port, *port, *port),
            |_port| true,
        )?;
    }

    Ok(())
}

fn seed_gateway_test_tls(paths: &PvPaths) -> Result<()> {
    let local_ca = platform::generate_local_ca()?;
    fs::write_sensitive_file(&paths.ca_certificate(), &local_ca.certificate_pem)?;
    fs::write_sensitive_file(&paths.ca_private_key(), &local_ca.private_key_pem)?;

    Ok(())
}

fn available_loopback_ports(count: usize) -> Result<Vec<u16>> {
    (0..count).map(|_port| pv_fake::port()).collect()
}

async fn wait_for_existing_path_count(paths: &[Utf8PathBuf], expected: usize) -> Result<()> {
    real::timeout(Duration::from_secs(10), async {
        loop {
            let existing = paths.iter().filter(|path| path.exists()).count();
            if existing == expected {
                return;
            }

            clock::poll(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("expected {expected} readiness probes"))?;

    Ok(())
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test deliberately drifts generated config permissions"
)]
fn set_test_mode(path: &Utf8Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(mode);
    std::fs::set_permissions(path, permissions)?;

    Ok(())
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test directly inspects generated config permissions"
)]
fn test_mode(path: &Utf8Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;

    Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture marks fake FrankenPHP validator executable"
)]
fn set_executable(path: &Utf8Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(path, permissions)?;

    Ok(())
}

/// Installs the test monitor PV starts runtimes through, then stops every runtime the test's PV
/// home still runs, as `pv daemon:disable` does. A test that dies first leaves them to the test
/// process's lifeline.
struct GatewayRuntimeGuard {
    paths: PvPaths,
    cleaned: bool,
}

impl GatewayRuntimeGuard {
    fn standard(paths: PvPaths) -> Result<Self> {
        pv_fake::install_monitor(&paths)?;

        Ok(Self {
            paths,
            cleaned: false,
        })
    }

    /// The pid of the runtime recorded at `metadata_path`.
    fn capture(&mut self, metadata_path: Utf8PathBuf) -> Result<u32> {
        let process = ProcessSupervisor::new(self.paths.clone())
            .adopt_recorded(&metadata_path)?
            .ok_or_else(|| anyhow::anyhow!("runtime at {metadata_path} was not adoptable"))?;

        Ok(process.pid())
    }

    async fn cleanup(&mut self) -> Result<()> {
        daemon::stop_recorded_runtimes(self.paths.clone()).await?;
        self.cleaned = true;

        Ok(())
    }
}

impl Drop for GatewayRuntimeGuard {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }

        let paths = &self.paths;
        let cleanup_result = std::thread::scope(|scope| {
            let cleanup_thread = std::thread::Builder::new().spawn_scoped(scope, || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        anyhow::anyhow!("cleanup runtime construction failed: {error}")
                    })?;

                runtime
                    .block_on(daemon::stop_recorded_runtimes(paths.clone()))
                    .map_err(anyhow::Error::from)
            });
            match cleanup_thread {
                Ok(cleanup_thread) => match cleanup_thread.join() {
                    Ok(result) => result.map_err(|error| format!("cleanup failed: {error:#}")),
                    Err(_panic) => Err("cleanup thread panicked".to_owned()),
                },
                Err(error) => Err(format!("cleanup thread construction failed: {error}")),
            }
        });
        if let Err(failure) = cleanup_result {
            report_gateway_cleanup_failure(paths, &failure);
        }
    }
}

fn report_gateway_cleanup_failure(paths: &PvPaths, message: &str) {
    let record = json!({
        "level": "error",
        "target": "gateway_reconciliation",
        "event": "fixture_runtime_cleanup_failed",
        "message": message,
    });
    if let Ok(mut log) = fs::open_append_file(&paths.daemon_log()) {
        let _write_result = log.write_all(format!("{record}\n").as_bytes());
    }
    let _write_result = writeln!(std::io::stderr().lock(), "{record}");
}

/// Stops the runtime whose record is at `metadata_path`, through its monitor, and removes the
/// record.
async fn stop_runtime(metadata_path: &Utf8Path) -> Result<()> {
    let pv_root = metadata_path
        .ancestors()
        .find(|ancestor| ancestor.file_name() == Some(".pv"))
        .ok_or_else(|| anyhow::anyhow!("runtime record is outside a PV home: {metadata_path}"))?;
    let home = pv_root
        .parent()
        .ok_or_else(|| anyhow::anyhow!("PV root has no home directory: {pv_root}"))?;
    ProcessSupervisor::new(PvPaths::for_home(home))
        .stop_subject(metadata_path, StopSignal::Terminate, Duration::from_secs(1))
        .await?;
    fs::remove_file_if_exists(metadata_path)?;

    Ok(())
}

async fn stop_recorded_runtime_preserving_files(
    paths: &PvPaths,
    metadata_path: &Utf8Path,
) -> Result<()> {
    let supervisor = ProcessSupervisor::new(paths.clone());
    let runtime = supervisor
        .adopt_recorded(metadata_path)?
        .ok_or_else(|| anyhow::anyhow!("runtime at {metadata_path} was not adoptable"))?;
    runtime.stop(Duration::from_secs(1)).await?;

    Ok(())
}

async fn wait_for_process_exit(pid: u32) -> Result<()> {
    let raw_pid = i32::try_from(pid)?;
    let process =
        Pid::from_raw(raw_pid).ok_or_else(|| anyhow::anyhow!("invalid process id {pid}"))?;

    for _attempt in 0..50 {
        match test_kill_process(process) {
            Err(rustix::io::Errno::SRCH) => return Ok(()),
            Ok(()) => {}
            Err(error) => bail!("failed to inspect process {pid}: {error}"),
        }

        clock::poll(Duration::from_millis(20)).await;
    }

    Err(anyhow::anyhow!("process {process:?} was still running"))
}

fn metadata_pid(metadata: &serde_json::Value) -> Result<u32> {
    let pid = metadata["pid"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("runtime metadata is missing a numeric pid"))?;

    Ok(u32::try_from(pid)?)
}

fn runtime_metadata_pid(path: &Utf8Path) -> Result<Option<u32>> {
    let Ok(metadata) = fs::read_to_string(path) else {
        return Ok(None);
    };
    let metadata: serde_json::Value = serde_json::from_str(&metadata)?;

    metadata_pid(&metadata).map(Some)
}

fn required_runtime_metadata_pid(path: &Utf8Path) -> Result<u32> {
    runtime_metadata_pid(path)?
        .ok_or_else(|| anyhow::anyhow!("expected runtime metadata at {path}"))
}

fn process_is_alive(pid: u32) -> Result<bool> {
    let raw_pid = i32::try_from(pid)?;
    let process =
        Pid::from_raw(raw_pid).ok_or_else(|| anyhow::anyhow!("invalid process id {pid}"))?;

    match test_kill_process(process) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(error) => bail!("failed to inspect process {pid}: {error}"),
    }
}

fn seed_php_manifest(paths: &PvPaths, default_track: &str) -> Result<()> {
    fs::write_sensitive_file(
        &paths.downloads().join("manifest.json"),
        &json!({
            "schema_version": 1,
            "minimum_pv_version": "0.1.0",
            "resources": [
                {
                    "name": "php",
                    "default_track": default_track,
                    "tracks": [
                        {
                            "name": "8.3",
                            "artifacts": [
                                {
                                    "artifact_version": "8.3.21-pv1",
                                    "upstream_version": "8.3.21",
                                    "pv_build_revision": "pv1",
                                    "platform": "darwin-arm64",
                                    "url": "https://artifacts.example.test/php-8.3.21-pv1-darwin-arm64.tar.gz",
                                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                    "size": 12345,
                                    "published_at": "2026-05-26T14:30:00Z"
                                }
                            ]
                        },
                        {
                            "name": "8.4",
                            "artifacts": [
                                {
                                    "artifact_version": "8.4.8-pv1",
                                    "upstream_version": "8.4.8",
                                    "pv_build_revision": "pv1",
                                    "platform": "darwin-arm64",
                                    "url": "https://artifacts.example.test/php-8.4.8-pv1-darwin-arm64.tar.gz",
                                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                                    "size": 12345,
                                    "published_at": "2026-05-27T14:30:00Z"
                                }
                            ]
                        }
                    ]
                }
            ]
        })
        .to_string(),
    )?;

    Ok(())
}

fn assert_runtime_plan_snapshot(name: &str, plan: daemon::gateway::RuntimePlan) {
    let mut settings = Settings::clone_current();
    settings.add_filter(r#"/[^"]*/\.tmp[A-Za-z0-9._-]+"#, "<tempdir>");
    settings.add_filter(r#"id: "[a-z0-9]{10}""#, r#"id: "<project_id>""#);
    settings.add_filter(r"port: \d+", "port: <port>");
    settings.bind(|| {
        assert_debug_snapshot!(name, plan);
    });
}

fn assert_runtime_states_snapshot(
    name: &str,
    snapshot: Vec<state::RuntimeObservedStateRecord>,
) -> Result<()> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
        Ok::<(), anyhow::Error>(())
    })
}

fn assert_process_spec_snapshot(
    tempdir: &Utf8Path,
    snapshot: (
        Vec<String>,
        Vec<String>,
        daemon::ProcessSpec,
        daemon::ProcessSpec,
    ),
) {
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.bind(|| {
        assert_debug_snapshot!("caddy_cli_command_and_process_specs_are_stable", snapshot);
    });
}

#[tokio::test]
async fn targeted_inspection_promotes_only_recoverable_uncertainty() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    // Allowed: an unprovable active Gateway state promotes once, and System
    // reconciliation repairs it by starting the Gateway.
    {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
        let project_root = create_project_with_config(tempdir.path(), "acme", "php: \"8.4\"\n")?;
        let caddy_release = tempdir.path().join("fake-caddy-release");
        let frankenphp_release = tempdir.path().join("fake-frankenphp-release");
        write_fake_caddy(&caddy_release.join("bin/caddy"))?;
        write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;
        let mut database = Database::open(&paths)?;
        let project = database
            .link_project(LinkProjectInput {
                path: project_root.clone(),
                original_path: project_root.clone(),
                primary_hostname: "acme.test".to_owned(),
                config_path: project_root.join("pv.yml"),
                desired_php_track: Some("8.4".to_owned()),
            })?
            .project;
        database.record_managed_resource_track_installed(
            "caddy",
            "2",
            "fake-caddy-pv1",
            &caddy_release,
        )?;
        database.record_managed_resource_track_installed(
            "frankenphp",
            "8.4",
            "fake-frankenphp-pv1",
            &frankenphp_release,
        )?;
        let ports = available_loopback_ports(3)?;
        seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
        drop(database);

        let summary =
            reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &project.id)
                .await?;
        assert_eq!(summary, GATEWAY_RECONCILIATION_SUMMARY);
        assert!(paths.gateway_runtime_metadata().exists());

        stop_runtime(&paths.gateway_runtime_metadata()).await?;
        stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;
        runtime_guard.cleanup().await?;
    }

    // Denied: invalid target config and a deleted target keep their original
    // typed errors and trigger no System work.
    {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
        let project_root = create_project_with_config(tempdir.path(), "acme", "php: \"8.4\"\n")?;
        let caddy_release = tempdir.path().join("fake-caddy-release");
        let frankenphp_release = tempdir.path().join("fake-frankenphp-release");
        write_fake_caddy(&caddy_release.join("bin/caddy"))?;
        write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;
        let mut database = Database::open(&paths)?;
        let project = database
            .link_project(LinkProjectInput {
                path: project_root.clone(),
                original_path: project_root.clone(),
                primary_hostname: "acme.test".to_owned(),
                config_path: project_root.join("pv.yml"),
                desired_php_track: Some("8.4".to_owned()),
            })?
            .project;
        database.record_managed_resource_track_installed(
            "caddy",
            "2",
            "fake-caddy-pv1",
            &caddy_release,
        )?;
        database.record_managed_resource_track_installed(
            "frankenphp",
            "8.4",
            "fake-frankenphp-pv1",
            &frankenphp_release,
        )?;
        let ports = available_loopback_ports(3)?;
        seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
        drop(database);
        reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
        let gateway_pid = required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?;
        let gateway_loads = fake_admin_load_bodies(&paths.gateway_root_config())?.len();
        let worker_loads = fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len();

        fs::write_sensitive_file(&project_root.join("pv.yml"), "php: [\n")?;
        let invalid =
            reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &project.id)
                .await;
        assert!(
            matches!(invalid, Err(DaemonError::Config(_))),
            "expected the original config error, got {invalid:?}"
        );
        assert_eq!(
            fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
            gateway_loads
        );
        assert_eq!(
            fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len(),
            worker_loads
        );

        let mut database = Database::open(&paths)?;
        database.unlink_project(&project.id)?;
        drop(database);
        let deleted =
            reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &project.id)
                .await;
        assert!(
            matches!(
                deleted,
                Err(DaemonError::State(StateError::ProjectNotFound { .. }))
            ),
            "expected the original not-found error, got {deleted:?}"
        );
        assert_eq!(
            fake_admin_load_bodies(&paths.gateway_root_config())?.len(),
            gateway_loads
        );
        assert_eq!(
            fake_admin_load_bodies(&paths.worker_root_config("8.4"))?.len(),
            worker_loads
        );
        assert_eq!(
            required_runtime_metadata_pid(&paths.gateway_runtime_metadata())?,
            gateway_pid
        );

        stop_runtime(&paths.gateway_runtime_metadata()).await?;
        stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;
        runtime_guard.cleanup().await?;
    }

    Ok(())
}

#[tokio::test]
async fn targeted_reconciliation_reports_alive_unready_worker() -> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let mut runtime_guard = GatewayRuntimeGuard::standard(paths.clone())?;
    let project_root = create_project_with_config(tempdir.path(), "acme", "php: \"8.4\"\n")?;
    let caddy_release = tempdir.path().join("fake-caddy-release");
    let frankenphp_release = tempdir.path().join("fake-frankenphp-release");
    write_fake_caddy(&caddy_release.join("bin/caddy"))?;
    write_fake_frankenphp(&frankenphp_release.join("bin/frankenphp"))?;
    let mut database = Database::open(&paths)?;
    let project = database
        .link_project(LinkProjectInput {
            path: project_root.clone(),
            original_path: project_root.clone(),
            primary_hostname: "acme.test".to_owned(),
            config_path: project_root.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?
        .project;
    database.record_managed_resource_track_installed(
        "caddy",
        "2",
        "fake-caddy-pv1",
        &caddy_release,
    )?;
    database.record_managed_resource_track_installed(
        "frankenphp",
        "8.4",
        "fake-frankenphp-pv1",
        &frankenphp_release,
    )?;
    let ports = available_loopback_ports(3)?;
    seed_runtime_ports(&paths, &mut database, &[("8.4", ports[2])])?;
    drop(database);
    reconcile_gateway_runtimes(&paths, &gateway_listeners).await?;
    let plan = build_runtime_plan(&paths)?;
    let worker = plan.workers.first().context("expected worker")?;
    let command = CaddyCliCommand::frankenphp(frankenphp_release.join("bin/frankenphp"));
    let spec = worker_process_spec(&paths, worker, &command, &frankenphp_release)?;
    let supervisor = ProcessSupervisor::new(paths.clone());
    let original_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    pv_fake::write_gateway_control(
        &paths.worker_root_config("8.4"),
        json!({"stop_service": true}),
    )?;
    real::timeout(Duration::from_secs(5), async {
        loop {
            if TcpStream::connect(("127.0.0.1", ports[2])).await.is_err() {
                return;
            }
            clock::poll(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("worker listener stayed up")?;
    assert!(supervisor.verify_ownership(&spec)?.is_some());
    let result = reconcile_past(
        &RUNTIME_RELOAD_READINESS_TIMEOUT,
        reconcile_project_gateway_runtimes_for_test(&paths, &gateway_listeners, &project.id),
    )
    .await?;
    let still_owned = supervisor.verify_ownership(&spec)?.is_some();
    let still_unready = TcpStream::connect(("127.0.0.1", ports[2])).await.is_err();
    let final_pid = required_runtime_metadata_pid(&paths.worker_runtime_metadata("8.4"))?;
    stop_runtime(&paths.gateway_runtime_metadata()).await?;
    stop_runtime(&paths.worker_runtime_metadata("8.4")).await?;
    let worker_status = Database::open(&paths)?
        .runtime_observed_states()?
        .into_iter()
        .find(|record| matches!(&record.subject, RuntimeSubject::PhpWorker { php_track } if php_track == "8.4"))
        .map(|record| record.status);
    assert!(
        matches!(&result, Err(DaemonError::ReadinessTimedOut { .. })),
        "{result:?}"
    );
    assert_debug_snapshot!((still_owned, still_unready, original_pid == final_pid, worker_status), @r"
    (
        true,
        true,
        true,
        Some(
            Failed,
        ),
    )
    ");
    runtime_guard.cleanup().await?;

    Ok(())
}
