use crate::catalog_resource;
use crate::daemon_fixture::{
    advance_to_health_recovery, seed_foundation_caddy, seed_foundation_caddy_with, seed_frankenphp,
    seed_php_cli, seed_php_pair, seed_worker_port, start_without_adapters, wait_for_finished_job,
    wait_for_jobs,
};
use crate::host::{
    RuntimeGuard, poll_until, process_is_alive, reconcile_installed_gateway,
    reconciliation_phase_events, runtime_metadata, runtime_pid, timestamp_settings,
    wait_for_process_exit, wait_until,
};
use crate::shell_single_quoted;
use anyhow::{Context, Error, Result, bail, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use config::{ConfigError, ProjectConfigFile};
use daemon::gateway::{
    CONFIG_VALIDATION_TIMEOUT, GATEWAY_CERTIFICATE_GRACE, ProjectGatewayOutcome,
    RUNTIME_ADMIN_READINESS_TIMEOUT, RUNTIME_RELOAD_READINESS_TIMEOUT,
    RUNTIME_START_READINESS_TIMEOUT, build_runtime_plan, gateway_process_spec,
    reconcile_project_gateway_runtimes, validate_config, worker_process_spec,
};
use daemon::gateway_config::{GatewayUpstream, render_gateway_project_config};
use daemon::opcache::FORGET_PROJECTS_TIMEOUT;
use daemon::{
    CADDY_ADMIN_REQUEST_TIMEOUT, CaddyAdminError, DaemonError, GatewayListenerHolder,
    ReconciliationPhaseLog, supervisor,
};
use insta::{Settings, assert_debug_snapshot};
use platform::clock::{self, Limit, real};
use pv_fake::{
    FakeSettings, GatewayListeners, GatewayRequest, Persona, gateway_requests, write_fixture,
};
use pv_fs::{file_mode, set_mode};
use resources::testing::manifest_with_resources;
use resources::{PHP_TRACK_DEFAULT_INI, ResourcesError, php_track_defaults};
use serde_json::json;
use state::testing::{
    execute, project_input, relink_input, rendered_project, resource_only_input, test_database,
    test_home, worktree_input,
};
use state::{
    Database, JobDiagnosticSubject, JobStatus, LinkProjectInput, PortAssignment, PortOwner,
    PortRequest, ProjectEnvObservedStatus, ProjectMode, ProjectReconciliationStateInput,
    ProjectRecord, PvPaths, RUNTIME_PORTS, ResourceTrack, RuntimeObservedStatus, RuntimeSubject,
    StateError, fs, php_runtime_input,
};
use std::assert_matches;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::future::Future;
use std::io::Write;
use std::slice;
use std::time::{Duration, UNIX_EPOCH};
use tokio::net::TcpStream;

const GATEWAY_RECONCILIATION_SUMMARY: &str = "Gateway runtime reconciled";

struct TestProjects {
    database: Database,
    directory: Utf8TempDir,
}

impl TestProjects {
    fn new() -> Result<(Self, PvPaths)> {
        let (directory, paths, database) = test_database()?;
        Ok((
            Self {
                database,
                directory,
            },
            paths,
        ))
    }

    fn link_with_extensions(
        &mut self,
        name: &str,
        track: &str,
        extensions: &str,
    ) -> Result<ProjectRecord> {
        let config = format!("php:\n  version: \"{track}\"\n  extensions: [{extensions}]\n");
        self.link(name, &format!("{name}.test"), Some(track), &config)
    }

    fn install_route_worker(&mut self, track: &str) -> Result<u16> {
        self.install_worker(track, &format!("fake-frankenphp-{track}-pv1"))?;
        seed_worker_port(&mut self.database, track)
    }

    fn assert_error(&self, project_id: &str, validation_error: &str) -> Result<()> {
        let observed = self
            .database
            .project_env_observed_state(project_id)?
            .context("missing Project env observed failure")?;
        assert_eq!(observed.status, ProjectEnvObservedStatus::Failed);
        assert_eq!(observed.message.as_deref(), Some(validation_error));
        Ok(())
    }

    fn status(&self, subject: RuntimeSubject) -> Result<Option<RuntimeObservedStatus>> {
        Ok(subject.status_in(&self.database.runtime_observed_states()?))
    }

    fn link(
        &mut self,
        name: &str,
        hostname: &str,
        track: Option<&str>,
        config: &str,
    ) -> Result<ProjectRecord> {
        let root = create_project(self.directory.path(), name, config)?;
        Ok(self
            .database
            .link_project(project_input(&root, hostname, track))?
            .project)
    }

    fn rename(&mut self, project: &ProjectRecord, hostname: &str) -> Result<ProjectRecord> {
        let linked = self.database.link_project(relink_input(
            project,
            Some(hostname),
            project.php_runtime.track.as_deref(),
        ))?;
        Ok(linked.project)
    }

    fn install_worker(&mut self, track: &str, version: &str) -> Result<Utf8PathBuf> {
        let release = self.directory.path().join(version);
        let executable = release.join("bin/frankenphp");
        pv_fake::install(&executable, Persona::FrankenPhp)?;
        self.database.record_managed_resource_track_installed(
            "frankenphp",
            track,
            version,
            &release,
        )?;
        Ok(executable)
    }

    fn seed_php_project(&mut self, track: Option<&str>) -> Result<(ProjectRecord, u16)> {
        let project = self.link("acme", "acme.test", track, "php: \"8.4\"\nroot: public\n")?;
        self.install_worker("8.4", "fake-frankenphp-pv1")?;
        Ok((project, seed_worker_port(&mut self.database, "8.4")?))
    }

    fn separate_tracks(&mut self) -> Result<(ProjectRecord, ProjectRecord)> {
        let (acme, _) = self.seed_php_project(Some("8.4"))?;
        let other = self.link(
            "other",
            "other.test",
            Some("8.3"),
            "php: \"8.3\"\nroot: public\n",
        )?;
        self.install_worker("8.3", "fake-frankenphp-83-pv1")?;
        seed_worker_port(&mut self.database, "8.3")?;
        Ok((acme, other))
    }

    fn seed_project_move(&mut self) -> Result<(ProjectRecord, ProjectRecord, u16)> {
        let moving = self.link("moving", "acme.test", Some("8.4"), "php: '8.4'\n")?;
        let peer = self.link("peer", "api.acme.test", Some("8.4"), "php: '8.4'\n")?;
        self.install_worker("8.4", "fake-84-pv1")?;
        let source_port = seed_worker_port(&mut self.database, "8.4")?;
        seed_worker_port(&mut self.database, "8.5")?;
        Ok((moving, peer, source_port))
    }
}

struct TestGateway {
    paths: PvPaths,
    listeners: GatewayListenerHolder,
    caddy: Utf8PathBuf,
    guard: RuntimeGuard,
}

impl TestGateway {
    fn home() -> Result<(TestProjects, PvPaths, Self)> {
        let listeners = crate::host::test_gateway_listeners()?;
        let (projects, paths) = TestProjects::new()?;
        let guard = RuntimeGuard::new(&paths)?;
        let caddy = seed_foundation_caddy(&paths)?.executable().to_path_buf();
        Ok((
            projects,
            paths.clone(),
            Self {
                paths,
                listeners,
                caddy,
                guard,
            },
        ))
    }

    async fn reconcile(&self) -> daemon::Result<String> {
        reconcile_installed_gateway(&self.paths, &self.listeners).await
    }

    async fn target_project(&self, id: &str) -> daemon::Result<ProjectGatewayOutcome> {
        let log = ReconciliationPhaseLog::new(
            &self.paths,
            "targeted-gateway-test",
            "reconcile",
            &format!("project:{id}"),
        );
        reconcile_project_gateway_runtimes(&self.paths, &self.listeners, id, &log).await
    }

    async fn reconcile_project(&self, id: &str) -> daemon::Result<()> {
        assert_matches!(
            self.target_project(id).await?,
            ProjectGatewayOutcome::Evaluated(_) | ProjectGatewayOutcome::Unchanged(_),
            "unexpected promotion for {id}"
        );
        Ok(())
    }

    async fn reconcile_promoted_project(&self, id: &str) -> daemon::Result<String> {
        assert_matches!(
            self.target_project(id).await?,
            ProjectGatewayOutcome::PromoteSystem,
            "expected system reconciliation for {id}"
        );
        reconcile_installed_gateway(&self.paths, &self.listeners).await
    }

    fn pid(&self) -> Result<u32> {
        runtime_pid(&self.paths.gateway_runtime_metadata())
    }

    fn worker_pid(&self, track: &str) -> Result<u32> {
        runtime_pid(&self.paths.worker_runtime_metadata(track))
    }

    fn roots(&self, track: &str) -> [Utf8PathBuf; 2] {
        [
            self.paths.gateway_root_config(),
            self.paths.worker_root_config(track),
        ]
    }

    fn fragment(&self, project: &ProjectRecord) -> Utf8PathBuf {
        self.paths
            .gateway_projects_config_dir()
            .join(format!("{}.Caddyfile", project.id))
    }

    fn configs(
        &self,
        track: &str,
        project: &ProjectRecord,
    ) -> Result<BTreeMap<Utf8PathBuf, String>> {
        self.roots(track)
            .into_iter()
            .chain([self.fragment(project)])
            .map(|path| Ok((path.clone(), fs::read_to_string(&path)?)))
            .collect()
    }

    async fn reject_load<T: Debug>(
        &self,
        reconcile: impl Future<Output = daemon::Result<T>>,
    ) -> Result<()> {
        pv_fake::write_gateway_control(
            &self.paths.gateway_root_config(),
            json!({"load_statuses": [422]}),
        )?;
        assert_matches!(
            reconcile.await,
            Err(DaemonError::CaddyAdmin(CaddyAdminError::LoadRejected {
                status: 422,
                ..
            }))
        );
        Ok(())
    }

    fn assert_route(
        &self,
        project: &ProjectRecord,
        port: u16,
        hostname: Option<&str>,
    ) -> Result<()> {
        // Renderer snapshots pin the syntax. Check every byte applied for the expected
        // owner, port and document root.
        let path = self.fragment(project);
        if let Some(hostname) = hostname {
            let root = project.path.join("public");
            let upstream = GatewayUpstream::Php(port);
            assert_eq!(
                fs::read_to_string(&path)?,
                render_gateway_project_config(&self.paths, hostname, &root, upstream)?,
                "{path}"
            );
        } else {
            assert!(!fs::path_entry_exists(&path)?, "{path}");
        }
        Ok(())
    }

    fn load_count(&self) -> Result<usize> {
        Ok(recorded_loads(&self.paths.gateway_root_config())?.len())
    }

    fn worker_load_count(&self, track: &str) -> Result<usize> {
        Ok(recorded_loads(&self.paths.worker_root_config(track))?.len())
    }
}

fn readiness_marker(paths: &PvPaths, key: &str, suffix: &str) -> Utf8PathBuf {
    let root = paths.worker_root_config(key);
    Utf8PathBuf::from(format!("{root}.readiness-{suffix}"))
}

/// Runs `reconciliation` on the fake clock, moving the clock past `limit` once PV waits on it.
async fn reconcile_past<T>(limit: &Limit, reconciliation: impl Future<Output = T>) -> Result<T> {
    let clock = platform::clock::install_fake_for_test();
    let (result, ()) = tokio::try_join!(async { Ok::<_, Error>(reconciliation.await) }, async {
        Ok(clock.advance_when_waiting(limit).await?)
    })?;

    Ok(result)
}

async fn with_php_restart_daemon(
    checks: impl AsyncFnOnce(&PvPaths, &mut Database, &Utf8Path) -> Result<()>,
) -> Result<()> {
    let (mut projects, paths) = TestProjects::new()?;
    let mut guard = RuntimeGuard::new(&paths)?;
    for (track, extensions) in [("8.3", &[][..]), ("8.4", &["redis"][..]), ("8.5", &[][..])] {
        seed_php_pair(&paths, track, extensions)?;
    }
    for (project, track, extensions) in [
        ("base", "8.4", ""),
        ("extended", "8.4", "redis"),
        ("other", "8.5", ""),
    ] {
        projects.link_with_extensions(project, track, extensions)?;
    }
    for key in ["8.4", "8.4+redis", "8.5"] {
        seed_worker_port(&mut projects.database, key)?;
    }
    let host = crate::host::test_host()?;
    seed_foundation_caddy(&paths)?;
    let daemon = start_without_adapters(&paths, host).await?;
    let readiness_gate = readiness_marker(&paths, "8.5", "gate");
    let mut settings = Settings::clone_current();
    settings.add_filter(projects.directory.path().as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    let _settings = settings.bind_to_scope();
    let result = async {
        let startup = wait_for_jobs(&paths, 1, |job| {
            job.kind == "reconcile" && job.status != JobStatus::Running
        })
        .await?;
        ensure!(startup.status == JobStatus::Succeeded, "{startup:?}");
        checks(&paths, &mut projects.database, &readiness_gate).await
    }
    .await;
    let release = fs::remove_file_if_exists(&readiness_gate);
    let shutdown = daemon.shutdown().await;
    let cleanup = guard.cleanup().await;
    result?;
    release?;
    shutdown?;
    cleanup
}

#[tokio::test]
async fn php_restart_replaces_only_workers_on_the_requested_track() -> Result<()> {
    let _clock = clock::install_fake_for_test();
    with_php_restart_daemon(async |paths, database, _| {
        let capture_workers = || -> Result<Vec<_>> {
            ["8.4", "8.4+redis", "8.5"]
                .into_iter()
                .map(|key| runtime_pid(&paths.worker_runtime_metadata(key)))
                .collect()
        };
        let original_workers = capture_workers()?;
        let gateway_pid = runtime_pid(&paths.gateway_runtime_metadata())?;
        let gateway_config = fake_admin_current_bytes(&paths.gateway_root_config())?;
        let gateway_loads = recorded_loads(&paths.gateway_root_config())?;
        let assigned_ports = database.assigned_ports()?;
        let restart = async |track: &str| {
            daemon::run_job(paths, "restart", &format!("resource:php:{track}"), &mut ()).await
        };

        let Err(no_workers) = restart("8.3").await else {
            bail!("no worker runs on PHP 8.3");
        };
        assert_matches!(&no_workers, DaemonError::DaemonRejected { .. });
        assert!(
            database
                .recent_jobs()?
                .iter()
                .all(|job| job.kind != "restart")
        );

        let defaults = php_track_defaults(paths, "8.4")?;
        write_fixture(&defaults.php_ini, "memory_limit = 768M\n")?;
        write_fixture(
            &defaults.conf_dir.join("extra.ini"),
            "display_errors = On\n",
        )?;
        let completed = restart("8.4").await?;
        let replacement_workers = capture_workers()?;
        assert_ne!(replacement_workers[0], original_workers[0]);
        assert_ne!(replacement_workers[1], original_workers[1]);
        assert_eq!(replacement_workers[2], original_workers[2]);
        assert_eq!(assigned_ports, database.assigned_ports()?);
        assert_eq!(
            gateway_config,
            fake_admin_current_bytes(&paths.gateway_root_config())?
        );

        let readiness_failure = readiness_marker(paths, "8.4", "fail");
        write_fixture(&readiness_failure, "")?;
        let Err(failure) = restart("8.4").await else {
            bail!("the base worker exited during readiness");
        };
        assert_matches!(&failure, DaemonError::DaemonRejected { .. });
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
            runtime_pid(&paths.worker_runtime_metadata("8.4+redis"))?,
            replacement_workers[1]
        );
        assert_eq!(
            runtime_pid(&paths.worker_runtime_metadata("8.5"))?,
            original_workers[2]
        );
        assert_eq!(runtime_pid(&paths.gateway_runtime_metadata())?, gateway_pid);
        assert_eq!(
            gateway_config,
            fake_admin_current_bytes(&paths.gateway_root_config())?
        );
        assert_eq!(gateway_loads, recorded_loads(&paths.gateway_root_config())?);
        assert_eq!(assigned_ports, database.assigned_ports()?);

        let unresolved = database.unresolved_job_failures()?;
        assert_eq!(unresolved.len(), 1);
        assert_eq!(
            unresolved[0].subject,
            JobDiagnosticSubject::Resource(ResourceTrack::new("php", "8.4"))
        );

        fs::remove_file(&readiness_failure)?;
        let reconciliation_id = daemon::submit_job(paths, "reconcile", "system").await?;
        let recovered = wait_for_finished_job(paths, &reconciliation_id).await?;
        assert_eq!(recovered.status, JobStatus::Succeeded, "{recovered:?}");
        assert_eq!(
            database
                .job(&jobs[0].id)?
                .context("missing failed restart")?
                .status,
            JobStatus::Failed
        );
        assert!(database.unresolved_job_failures()?.is_empty());

        assert_debug_snapshot!((
            no_workers.to_string(),
            completed.summary,
            failure.to_string()
        ));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn php_restart_refuses_a_pending_worker_configuration_change() -> Result<()> {
    let clock = clock::install_fake_for_test();
    with_php_restart_daemon(async |paths, database, _| {
        let project = database
            .projects()?
            .into_iter()
            .find(|project| project.primary_hostname.as_deref() == Some("extended.test"))
            .context("missing extended Project")?;
        let runtime_key = "8.4+redis";
        let worker_config = paths.worker_root_config(runtime_key);
        let worker_metadata = paths.worker_runtime_metadata(runtime_key);
        let worker_pid = runtime_pid(&worker_metadata)?;
        let previous_config = fs::read_to_string(&worker_config)?;
        move_worker_port(database, runtime_key)?;
        pv_fake::write_gateway_control(&worker_config, json!({"load_statuses": [422]}))?;
        let reconciliation_id = daemon::submit_job(paths, "reconcile", "system").await?;
        let rejected = wait_for_finished_job(paths, &reconciliation_id).await?;
        assert_eq!(rejected.status, JobStatus::Failed, "{rejected:?}");
        assert_eq!(fs::read_to_string(&worker_config)?, previous_config);
        assert_eq!(recorded_loads(&worker_config)?.len(), 1);

        let refusal = daemon::submit_job(paths, "restart", "resource:php:8.4").await;
        let Err(DaemonError::DaemonRejected { message }) = refusal else {
            bail!("expected the daemon to refuse the PHP restart, got {refusal:?}");
        };
        assert_debug_snapshot!(message, @r#""A configuration change for PHP track 8.4 workers has not been applied yet. See `pv status`.""#);
        assert!(database.recent_jobs()?.iter().all(|job| job.kind != "restart"));

        pv_fake::write_gateway_control(&worker_config, json!({"load_statuses": [200]}))?;
        advance_to_health_recovery(clock).await?;
        let scope = format!("project:{}", project.id);
        let recovered = wait_for_jobs(paths, 1, |job| {
            job.scope == scope && job.status != JobStatus::Running
        }).await?;
        assert_eq!(recovered.status, JobStatus::Succeeded, "{recovered:?}");
        assert_eq!(recorded_loads(&worker_config)?.len(), 2);
        assert_ne!(fs::read_to_string(&worker_config)?, previous_config);
        assert_eq!(runtime_pid(&worker_metadata)?, worker_pid);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn php_restart_refuses_or_skips_a_pair_pending_removal() -> Result<()> {
    let _clock = clock::install_fake_for_test();
    with_php_restart_daemon(async |paths, database, readiness_gate| {
        let workers = ["8.4", "8.4+redis"].map(|key| paths.worker_runtime_metadata(key));
        let original_pids = workers.iter().map(|path| runtime_pid(path))
            .collect::<Result<Vec<_>>>()?;
        write_fixture(readiness_gate, "")?;
        let blocker_id = daemon::submit_job(paths, "restart", "resource:php:8.5").await?;
        let pending_id = daemon::submit_job(paths, "restart", "resource:php:8.4").await?;
        assert_eq!(
            database.job(&blocker_id)?.context("missing blocking restart")?.status,
            JobStatus::Running
        );
        database.record_managed_resource_tracks_removal_intent(
            &["php", "frankenphp"].map(|name| ResourceTrack::new(name, "8.4")),
            false,
            true,
        )?;
        fs::remove_file(readiness_gate)?;
        let blocker = wait_for_finished_job(paths, &blocker_id).await?;
        assert_eq!(blocker.status, JobStatus::Succeeded, "{blocker:?}");
        let skipped = wait_for_finished_job(paths, &pending_id).await?;
        let refusal = daemon::submit_job(paths, "restart", "resource:php:8.4").await;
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
            assert_eq!(runtime_pid(worker)?, original_pid);
            assert!(process_is_alive(original_pid)?);
        }
        for subject in [
            RuntimeSubject::php_worker("8.4"),
            RuntimeSubject::php_worker("8.4+redis"),
        ] {
            assert_eq!(subject.status_in(&runtime_states), Some(RuntimeObservedStatus::Running), "{runtime_states:?}");
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn forced_php_uninstall_stops_every_worker_and_keeps_other_projects_serving() -> Result<()> {
    with_php_restart_daemon(async |paths, database, _| {
        let removed = ["8.4", "8.4+redis"];
        let pids = removed
            .map(|key| runtime_pid(&paths.worker_runtime_metadata(key)))
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        let unaffected = paths.worker_runtime_metadata("8.5");
        let unaffected_pid = runtime_pid(&unaffected)?;
        let project = |slug: &str| -> Result<_> {
            database
                .projects()?
                .into_iter()
                .find(|project| project.slug == slug)
                .context("missing Project")
        };
        let (base, other) = (project("base")?, project("other")?);
        for file in [
            php_track_defaults(paths, "8.4")?.php_ini,
            paths
                .resource_track_dir("php", "8.4")
                .join("releases/8.4.8-pv1/bin/php"),
            paths
                .resource_track_dir("composer", "2")
                .join("releases/2.8.0-pv1/composer.phar"),
            paths.composer().join("auth.json"),
            paths
                .logs()
                .join("workers/php-8.4-20260101-000000-000.log"),
            paths.logs().join("workers/.php-8.4.log.rotating"),
            paths
                .logs()
                .join("workers/php-8.4+redis-20260101-000000-000.log"),
            paths
                .config()
                .join("php-runtimes/8.4+redis/digest/conf.d/50-pv-extensions.ini"),
        ] {
            write_fixture(&file, "")?;
        }
        // Archives can outlive their log.
        fs::remove_file(&paths.worker_log("8.4"))?;
        database.record_managed_resource_tracks_removal_intent(
            &[
                ResourceTrack::new("php", "8.4"),
                ResourceTrack::new("frankenphp", "8.4"),
                ResourceTrack::new("composer", "2"),
            ],
            true,
            true,
        )?;

        // While another worker's failure keeps the Gateway on its old configuration, that still
        // routes to the removed track.
        let executable = database
            .managed_resource_track("frankenphp", "8.5")?
            .current_artifact_path
            .context("missing FrankenPHP release")?
            .join("bin/frankenphp");
        let hidden = executable.with_extension("hidden");
        fs::rename(&executable, &hidden)?;
        let job = daemon::submit_job(paths, "reconcile", "system").await?;
        wait_for_finished_job(paths, &job).await?;
        for &pid in &pids {
            assert!(process_is_alive(pid)?);
        }
        fs::rename(&hidden, &executable)?;

        let job = daemon::submit_job(paths, "reconcile", "system").await?;
        let job = wait_for_finished_job(paths, &job).await?;
        for pid in pids {
            assert!(!process_is_alive(pid)?);
        }
        let mut left = Vec::new();
        for directory in [
            paths.resources().join("php"),
            paths.resources().join("frankenphp"),
            paths.resources().join("composer"),
            paths.composer().to_path_buf(),
            paths.logs().join("workers"),
            paths.config().join("php-runtimes"),
            paths.gateway_projects_config_dir(),
        ] {
            for path in fs::read_dir_paths(&directory)? {
                left.push(
                    path.strip_prefix(paths.root())?
                        .as_str()
                        .replace(&other.id, "<other>"),
                );
            }
        }
        left.sort();
        let base_state = database
            .project_env_observed_state(&base.id)?
            .map(|state| state.message);
        assert_debug_snapshot!((job.error, base_state, left), @r#"
        (
            Some(
                "System reconciliation failed: Managed Resource default installs failed: frankenphp 8.4: Managed Resource runtime `frankenphp` track `8.4` is marked removed; base.test: Project application stopped after resource installation failed; extended.test: Project application stopped after resource installation failed",
            ),
            Some(
                Some(
                    "Managed Resource runtime `php` track `8.4` is marked removed",
                ),
            ),
            [
                "config/gateway/projects/<other>.Caddyfile",
                "logs/workers/php-8.5.log",
                "resources/php/8.5",
            ],
        )
        "#);

        // The shell still points other Composer installations at this directory. A finished prune
        // must not delete what they write there.
        let auth = paths.composer().join("auth.json");
        write_fixture(&auth, "")?;
        let job = daemon::submit_job(paths, "reconcile", "system").await?;
        wait_for_finished_job(paths, &job).await?;
        assert!(fs::path_is_file(&auth)?);

        // A later change to an unaffected Project doesn't need the uninstalled track.
        daemon::run_job(
            paths,
            "reconcile",
            &format!("project:{}", other.id),
            &mut (),
        )
        .await?;
        assert_eq!(runtime_pid(&unaffected)?, unaffected_pid);
        assert!(process_is_alive(unaffected_pid)?);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn gateway_reconciliation_stops_before_workers_if_caddy_two_is_missing_or_invalid()
-> Result<()> {
    let listeners = crate::host::test_gateway_listeners()?;
    let (mut projects, paths) = TestProjects::new()?;
    let mut guard = RuntimeGuard::new(&paths)?;
    projects.install_worker("8.4", "fake-frankenphp-pv1")?;
    pv_fake::seed_local_ca(&paths)?;
    let assert_stopped = || {
        assert!(!paths.gateway_runtime_metadata().exists());
        assert!(!paths.worker_runtime_metadata("8.4").exists());
    };

    let summary = reconcile_installed_gateway(&paths, &listeners).await?;
    assert_eq!(summary, "Gateway runtime skipped; Caddy is not installed");
    assert_stopped();

    // An invalid install of the supported track must not fall back to Caddy 3.
    for (track, version) in [("3", "fake-caddy-3-pv1"), ("2", "invalid-caddy-2-pv1")] {
        let release = projects.directory.path().join(version);
        if track == "3" {
            pv_fake::install(&release.join("bin/caddy"), Persona::Caddy)?;
        }
        projects
            .database
            .record_managed_resource_track_installed("caddy", track, version, &release)?;
    }
    assert_matches!(
        reconcile_installed_gateway(&paths, &listeners).await,
        Err(DaemonError::Resources(ResourcesError::InvalidArtifactLayout { resource, .. }))
            if resource == "caddy"
    );
    assert_stopped();
    guard.cleanup().await
}

type FreshStartupFailure = fn(&daemon::Result<String>) -> bool;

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
        let (_tempdir, paths, mut runtime_guard) = RuntimeGuard::home()?;
        let previous_root_config = "previous gateway config\n";
        seed_foundation_caddy_with(
            &paths,
            FakeSettings {
                gateway_listeners: fake_listeners,
                ..FakeSettings::default()
            },
        )?;
        write_fixture(&paths.gateway_root_config(), previous_root_config)?;

        let result = reconcile_past(
            limit,
            reconcile_installed_gateway(&paths, &gateway_listeners),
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

// Caddy 2.11 records the certificate name in the error prefix on a failed attempt.
fn certificate_retry(host: &str) -> serde_json::Value {
    // The fake clock jumps over the grace period. Put the event within it.
    let at = clock::system_time() + GATEWAY_CERTIFICATE_GRACE.duration() / 2;
    json!({
        "ts": at.duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
        "level":"error", "logger":"tls.obtain", "msg":"will retry", "attempt":1,
        "error":format!("[{host}] Obtain: saving assets: permission denied"), "retrying_in":60,
    })
}

#[tokio::test]
async fn fresh_gateway_reloads_only_for_failed_issuance_that_cannot_retry_in_time() -> Result<()> {
    let health = "pv.test";
    let clock = clock::install_fake_for_test();
    let mut replay = certificate_retry(health);
    replay["ts"] = json!(0);
    let issued = json!({
        "level":"info","logger":"tls.obtain","msg":"certificate obtained successfully",
        "identifier":health,
    });
    for (name, remaining, expected_loads) in [
        ("quiet", None, 0),
        ("replayed", None, 0),
        ("short retry", None, 0),
        ("delayed admin", Some(Duration::from_secs(14)), 0),
        ("time to finish", Some(Duration::from_millis(250)), 0),
        ("time only to start", Some(Duration::from_millis(5)), 1),
        ("renewal", None, 0),
        ("busy", None, 0),
        ("other site", None, 0),
        ("truncated", None, 0),
        ("already issued", None, 0),
    ] {
        let mut retry = certificate_retry(health);
        if let Some(remaining) = remaining {
            // Both timers run for one minute. The time between the error and admin
            // readiness is how much time Caddy has to finish after its retry starts.
            let at = clock::system_time() + CADDY_ADMIN_REQUEST_TIMEOUT.duration() - remaining;
            retry["ts"] = json!(at.duration_since(UNIX_EPOCH)?.as_secs_f64());
        }
        match name {
            "short retry" => retry["retrying_in"] = json!(2),
            "renewal" => retry["logger"] = json!("tls.renew"),
            "other site" => retry = certificate_retry("other.test"),
            _ => {}
        }
        let records = match name {
            "quiet" => String::new(),
            "replayed" => format!("{replay}\n"),
            "truncated" => retry.to_string(),
            "already issued" => format!("{retry}\n{issued}\n"),
            _ => format!("{retry}\n"),
        };
        let (_projects, paths, mut gateway) = TestGateway::home()?;
        let root = paths.gateway_root_config();
        pv_fake::write_gateway_control(&root, json!({"certificate_pending": true}))?;
        let gate = Utf8PathBuf::from(format!("{root}.readiness-gate"));
        if remaining.is_some() {
            write_fixture(&gate, "")?;
        }
        // A real error from an earlier start must not count, even on an otherwise quiet log.
        let mut log = fs::open_private_append_file(&paths.gateway_error_log())?;
        writeln!(log, "{}", certificate_retry(health))?;
        tokio::try_join!(
            async { Ok::<_, Error>(gateway.reconcile().await?) },
            async {
                if remaining.is_some() {
                    // Caddy started its retry timer before the first admin probe completed.
                    clock
                        .advance_when_waiting(&CADDY_ADMIN_REQUEST_TIMEOUT)
                        .await?;
                    fs::remove_file(&gate)?;
                }
                wait_until(Duration::from_secs(5), async || {
                    Ok(clock.is_waiting(&GATEWAY_CERTIFICATE_GRACE))
                })
                .await?;
                log.write_all(records.as_bytes())?;
                log.set_modified(if name == "busy" {
                    // Another site is still issuing at the end of the grace period.
                    clock::system_time() + GATEWAY_CERTIFICATE_GRACE.duration()
                } else {
                    clock::system_time()
                })?;
                clock
                    .advance_when_waiting(&GATEWAY_CERTIFICATE_GRACE)
                    .await?;
                // Advancing cancels the probe in flight, and the fake can record its request late.
                // The third new request proves that a whole probe ran after the grace period.
                let before = gateway_requests(&root)?.len();
                wait_until(Duration::from_secs(5), async || {
                    Ok(gateway_requests(&root)?.len() >= before + 3)
                })
                .await?;
                pv_fake::write_gateway_control(&root, json!({}))
            }
        )?;
        assert_eq!(gateway.load_count()?, expected_loads, "{name}");
        gateway.guard.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn fresh_gateway_retries_stalled_certificate_issuance_once() -> Result<()> {
    for (status, issued) in [(200, true), (200, false), (422, false)] {
        let (_projects, paths, mut gateway) = TestGateway::home()?;
        let root = paths.gateway_root_config();
        pv_fake::write_gateway_control(
            &root,
            json!({"certificate_pending": true, "load_statuses": [status], "apply_load": [issued]}),
        )?;
        let clock = clock::install_fake_for_test();
        let (result, (pid, config)) =
            tokio::try_join!(async { Ok::<_, Error>(gateway.reconcile().await) }, async {
                wait_until(Duration::from_secs(5), async || {
                    Ok(clock.is_waiting(&GATEWAY_CERTIFICATE_GRACE))
                })
                .await?;
                let pid = gateway.pid()?;
                let config = fs::read_to_string(&root)?;
                let mut log = fs::open_private_append_file(&paths.gateway_error_log())?;
                writeln!(log, "{}", certificate_retry("pv.test"))?;
                log.set_modified(clock::system_time())?;
                clock
                    .advance_when_waiting(&GATEWAY_CERTIFICATE_GRACE)
                    .await?;
                if status == 200 && !issued {
                    clock
                        .advance_when_waiting(&RUNTIME_RELOAD_READINESS_TIMEOUT)
                        .await?;
                }
                Ok((pid, config))
            })?;
        if issued {
            assert_eq!(result?, GATEWAY_RECONCILIATION_SUMMARY);
            let metadata = runtime_metadata(&paths.gateway_runtime_metadata())?;
            gateway.reconcile().await?;
            assert_eq!(gateway.pid()?, pid);
            assert_ne!(metadata["replacement_required"], true);
            assert!(metadata["applied_config_fingerprint"].is_string());
        } else {
            if status == 422 {
                assert_matches!(
                    result,
                    Err(DaemonError::CaddyAdmin(CaddyAdminError::LoadRejected {
                        status: 422,
                        ..
                    }))
                );
            } else {
                assert_matches!(result, Err(DaemonError::ReadinessTimedOut { .. }));
            }
            assert!(!paths.gateway_runtime_metadata().exists());
            assert!(!root.exists());
            wait_for_process_exit(pid).await?;
        }
        let loads = recorded_loads(&root)?;
        assert_eq!(loads.len(), 1);
        assert_eq!(loads[0].body, config);
        gateway.guard.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_recovers_after_bounded_worker_wave_is_cancelled() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    seed_php_pair(&paths, "8.4", &["apcu", "redis", "xdebug"])?;
    let keys = [
        "8.4",
        "8.4+apcu",
        "8.4+redis",
        "8.4+redis+xdebug",
        "8.4+xdebug",
    ];
    for (name, extensions) in [
        ("acme", ""),
        ("api.acme", "redis"),
        ("broken", "xdebug"),
        ("changed.acme", "apcu"),
        ("other", "redis, xdebug"),
    ] {
        projects.link_with_extensions(name, "8.4", extensions)?;
    }
    for key in keys {
        seed_worker_port(&mut projects.database, key)?;
    }
    let gates = keys.map(|key| readiness_marker(&paths, key, "gate"));
    let probes = keys.map(|key| readiness_marker(&paths, key, "probed"));
    for gate in &gates {
        write_fixture(gate, "wait\n")?;
    }

    let inspect = async {
        wait_for_existing_path_count(&probes, 4).await?;
        ensure!(
            keys[..4]
                .iter()
                .all(|runtime_key| paths.worker_runtime_metadata(runtime_key).exists()),
            "first worker wave did not publish all runtime records"
        );
        ensure!(
            !paths.worker_runtime_metadata(keys[4]).exists(),
            "fifth worker started before a first-wave slot opened"
        );
        ensure!(!probes[4].exists(), "fifth worker probed too early");
        ensure!(
            !paths.gateway_runtime_metadata().exists(),
            "Gateway started before workers"
        );
        fs::remove_file(&gates[0])?;
        wait_for_existing_path_count(&probes, 5).await?;
        keys.iter()
            .enumerate()
            .map(|(index, key)| checked_pid(&paths.worker_runtime_metadata(key), index == 0))
            .collect::<Result<Vec<_>>>()
    };
    // Finishing inspection drops the reconciliation future while four workers are gated.
    let worker_pids = tokio::select! {
        result = gateway.reconcile() => bail!("reconciliation finished with workers still gated: {result:#?}"),
        result = inspect => result?,
    };
    for gate in gates.iter().skip(1) {
        fs::remove_file(gate)?;
    }
    assert!(!paths.gateway_runtime_metadata().exists());

    let summary = real::timeout(Duration::from_secs(10), gateway.reconcile())
        .await
        .context("cancelled worker readiness reconciliation did not recover")??;
    assert_eq!(summary, GATEWAY_RECONCILIATION_SUMMARY);
    for (index, (key, pid)) in keys.iter().zip(worker_pids).enumerate() {
        let recovered = checked_pid(&paths.worker_runtime_metadata(key), true)?;
        assert_eq!(
            recovered == pid,
            index == 0,
            "unexpected pid reuse for {key}: {pid} -> {recovered}"
        );
    }
    gateway.guard.cleanup().await
}

fn checked_pid(path: &Utf8Path, applied: bool) -> Result<u32> {
    let metadata = runtime_metadata(path)?;
    if applied {
        ensure!(metadata["replacement_required"] != true);
        ensure!(metadata["applied_config_fingerprint"].is_string());
    } else {
        ensure!(metadata["replacement_required"] == true);
        ensure!(metadata["applied_config_fingerprint"].is_null());
    }
    Ok(serde_json::from_value(metadata["pid"].clone())?)
}

#[tokio::test]
async fn runtime_move_accepts_prior_proof_after_artifact_change() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (moving, _, _) = projects.seed_project_move()?;
    projects.install_worker("8.5", "fake-85-pv1")?;
    gateway.reconcile().await?;
    let gateway_fragment = gateway.fragment(&moving);
    let previous_gateway = fs::read_to_string(&gateway_fragment)?;

    projects.install_worker("8.4", "fake-84b-pv1")?;
    write_fixture(&moving.config_path, "php: \"8.5\"\n")?;

    gateway.reconcile().await?;
    assert!(process_is_alive(gateway.worker_pid("8.4")?)?);
    assert!(process_is_alive(gateway.worker_pid("8.5")?)?);
    assert_ne!(fs::read_to_string(&gateway_fragment)?, previous_gateway);
    assert!(process_is_alive(runtime_pid(
        &paths.gateway_runtime_metadata()
    )?)?);

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn gateway_runtime_move_to_a_missing_track_keeps_the_source() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (moving, peer, source_port) = projects.seed_project_move()?;
    gateway.reconcile().await?;
    let source_pid = gateway.worker_pid("8.4")?;
    let gateway_fragment = gateway.fragment(&moving);
    let previous_gateway = format!(
        "# preserved source site\n{}",
        fs::read_to_string(&gateway_fragment)?
    );
    write_fixture(&gateway_fragment, &previous_gateway)?;
    write_fixture(&moving.config_path, "php: [\n")?;
    let validation_error = project_config_error(&moving.path)?;
    gateway.reconcile().await?;
    assert_eq!(fs::read_to_string(&gateway_fragment)?, previous_gateway);
    projects.assert_error(&moving.id, &validation_error)?;
    write_fixture(&moving.config_path, "php: \"8.5\"\n")?;

    assert_matches!(
        gateway.reconcile().await,
        Err(DaemonError::UnexpectedProtocolResponse { .. })
    );
    assert_eq!(fs::read_to_string(&gateway_fragment)?, previous_gateway);
    assert!(process_is_alive(source_pid)?);
    projects.assert_error(&moving.id, &validation_error)?;
    gateway.assert_route(&peer, source_port, Some("api.acme.test"))?;
    assert!(!paths.worker_config_dir("8.5").exists());

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn failed_worker_readiness_does_not_cancel_siblings_or_reload_gateway() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let track = "8.4";
    let base_record = projects.link(
        "base",
        "acme.test",
        Some(track),
        "php:\n  version: \"8.4\"\n",
    )?;
    let peer_record = projects.link("peer", "old.acme.test", Some(track), "php: \"8.4\"\n")?;
    seed_php_pair(&paths, track, &["redis", "xdebug"])?;

    let base_runtime_key = state::php_runtime_key(track, &[])?;
    let redis_runtime_key = state::php_runtime_key(track, &["redis".to_owned()])?;
    let xdebug_runtime_key = state::php_runtime_key(track, &["xdebug".to_owned()])?;
    for key in [&base_runtime_key, &redis_runtime_key, &xdebug_runtime_key] {
        seed_worker_port(&mut projects.database, key)?;
    }

    gateway.reconcile().await?;
    let gateway_pid = gateway.pid()?;
    let base_worker_pid = gateway.worker_pid(&base_runtime_key)?;
    let gateway_root = fs_err::read(paths.gateway_root_config())?;
    let gateway_load_count = gateway.load_count()?;

    let sites = || -> Result<_> {
        Ok([
            fs::read_to_string(&gateway.fragment(&base_record))?,
            fs::read_to_string(&gateway.fragment(&peer_record))?,
        ])
    };
    let old_sites = sites()?;
    write_fixture(
        &base_record.config_path,
        "php:\n  version: \"8.4\"\n  extensions: [xdebug]\n",
    )?;
    projects.rename(&peer_record, "new.acme.test")?;
    for (extension, hostname) in [("redis", "api.acme.test"), ("xdebug", "other.test")] {
        let config = format!("php:\n  version: \"8.4\"\n  extensions: [{extension}]\n");
        projects.link(extension, hostname, Some(track), &config)?;
    }
    let redis_failure_marker = readiness_marker(&paths, &redis_runtime_key, "fail");
    write_fixture(&redis_failure_marker, "fail\n")?;

    let xdebug_gate = readiness_marker(&paths, &xdebug_runtime_key, "gate");
    let xdebug_probe = readiness_marker(&paths, &xdebug_runtime_key, "probed");
    write_fixture(&xdebug_gate, "wait\n")?;
    let release_sibling_after_failure = async {
        poll_until(
            Duration::from_secs(5),
            Duration::from_millis(5),
            async || {
                let status = projects.status(RuntimeSubject::php_worker(&redis_runtime_key))?;
                Ok(
                    (status == Some(RuntimeObservedStatus::Failed) && xdebug_probe.exists())
                        .then_some(()),
                )
            },
        )
        .await
        .context("failing sibling did not finish while xdebug was gated")?;
        Ok::<_, Error>(fs::remove_file(&xdebug_gate)?)
    };
    let (result, release_result) =
        tokio::join!(gateway.reconcile(), release_sibling_after_failure,);
    release_result?;
    assert_matches!(
        &result,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason.contains(&format!("php-worker-{redis_runtime_key}"))
    );
    assert!(!paths.worker_runtime_metadata(&redis_runtime_key).exists());
    assert_eq!(
        projects.status(RuntimeSubject::php_worker(&redis_runtime_key))?,
        Some(RuntimeObservedStatus::Failed)
    );
    let xdebug_worker_pid = checked_pid(&paths.worker_runtime_metadata(&xdebug_runtime_key), true)?;
    assert_eq!(
        projects.status(RuntimeSubject::php_worker(&xdebug_runtime_key))?,
        Some(RuntimeObservedStatus::Running)
    );
    for pid in [gateway_pid, base_worker_pid, xdebug_worker_pid] {
        assert!(process_is_alive(pid)?, "PID {pid}");
    }
    assert_eq!(gateway.pid()?, gateway_pid);
    assert_eq!(fs_err::read(paths.gateway_root_config())?, gateway_root);
    assert_eq!(gateway.load_count()?, gateway_load_count);
    assert_eq!(sites()?, old_sites);

    stop_recorded_runtime_preserving_files(&paths, &paths.gateway_runtime_metadata()).await?;
    let verified_gateway_root = fs::read_to_string(&paths.gateway_root_config())?;
    write_fixture(
        &paths.gateway_root_config(),
        &format!("{verified_gateway_root}# unverified change\n"),
    )?;
    assert_matches!(
        gateway.reconcile().await,
        Err(DaemonError::UnexpectedProtocolResponse { .. })
    );
    wait_for_process_exit(gateway_pid).await?;
    // A failed worker with unprovable prior bytes and no live Gateway restarts the Gateway
    // from the desired plan instead of leaving it dead; the tampered bytes are never loaded.
    let restarted_gateway_pid = gateway.pid()?;
    assert_ne!(restarted_gateway_pid, gateway_pid);
    assert!(process_is_alive(restarted_gateway_pid)?);
    assert!(!fs::read_to_string(&paths.gateway_root_config())?.contains("# unverified change"));
    let assert_switched = || -> Result<()> {
        let [base, peer] = sites()?;
        let xdebug_port =
            PortAssignment::worker_port(&projects.database.assigned_ports()?, &xdebug_runtime_key)
                .context("missing xdebug worker port")?;
        assert!(base.contains(&format!("127.0.0.1:{xdebug_port}")));
        assert!(!peer.contains("old.acme.test"));
        assert!(peer.contains("new.acme.test"));
        Ok(())
    };
    assert_switched()?;

    write_fixture(&paths.gateway_root_config(), &verified_gateway_root)?;
    assert_matches!(
        gateway.reconcile().await,
        Err(DaemonError::UnexpectedProtocolResponse { .. })
    );
    let recovered_gateway_pid = gateway.pid()?;
    assert_ne!(recovered_gateway_pid, gateway_pid);
    assert!(process_is_alive(recovered_gateway_pid)?);
    assert_eq!(
        fs::read_to_string(&paths.gateway_root_config())?,
        verified_gateway_root
    );
    assert_eq!(gateway.worker_pid(&xdebug_runtime_key)?, xdebug_worker_pid);
    assert_eq!(
        projects.status(RuntimeSubject::Gateway)?,
        Some(RuntimeObservedStatus::Running)
    );

    fs::remove_file(&redis_failure_marker)?;
    gateway.reconcile().await?;
    assert_switched()?;
    assert!(process_is_alive(base_worker_pid)?);
    assert_eq!(gateway.worker_pid(&xdebug_runtime_key)?, xdebug_worker_pid);

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn fresh_runtime_exit_is_reported_before_the_readiness_timeout() -> Result<()> {
    for runtime in ["gateway", "php-worker-8.4"] {
        let (mut projects, paths, mut gateway) = TestGateway::home()?;
        let (root, metadata) = if runtime == "gateway" {
            (
                paths.gateway_root_config(),
                paths.gateway_runtime_metadata(),
            )
        } else {
            projects.seed_php_project(Some("8.4"))?;
            (
                paths.worker_root_config("8.4"),
                paths.worker_runtime_metadata("8.4"),
            )
        };

        // The first admin probe comes after PV has recorded the runtime as started.
        write_fixture(&Utf8PathBuf::from(format!("{root}.readiness-fail")), "")?;
        let result = real::timeout(Duration::from_secs(5), gateway.reconcile())
            .await
            .with_context(|| format!("PV kept waiting for readiness after {runtime} exited"))?;
        let Err(DaemonError::UnexpectedProtocolResponse { reason }) = result else {
            bail!("unexpected {runtime} exit result: {result:?}");
        };
        assert_eq!(
            reason,
            format!("runtime `{runtime}` exited before readiness was verified")
        );
        assert!(
            gateway_requests(&root)?
                .iter()
                .any(|request| request.path == "/config/")
        );
        assert!(!metadata.exists(), "{runtime}");
        assert!(!paths.gateway_runtime_metadata().exists(), "{runtime}");
        gateway.guard.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_restores_generated_files_after_env_only_edit() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (project, _) = projects.seed_php_project(Some("8.4"))?;

    gateway.reconcile().await?;
    let pids = || -> Result<_> {
        Ok([
            checked_pid(&paths.gateway_runtime_metadata(), true)?,
            checked_pid(&paths.worker_runtime_metadata("8.4"), true)?,
        ])
    };
    let initial_pids = pids()?;
    let roots = gateway.roots("8.4");
    let validations = roots.each_ref().map(|root| fake_validator_spawns(root));
    let sentinel = paths.gateway_projects_config_dir().join("notes.txt");
    write_fixture(&sentinel, "preserve me\n")?;
    let generated = gateway.configs("8.4", &project)?;
    for path in generated.keys() {
        set_mode(path, 0o644)?;
        set_mode(path.parent().unwrap(), 0o755)?;
    }
    write_failing_validator(&gateway.caddy)?;
    assert_eq!(gateway.reconcile().await?, GATEWAY_RECONCILIATION_SUMMARY);
    assert_eq!(pids()?, initial_pids);
    for (path, original) in &generated {
        assert_eq!(&fs::read_to_string(path)?, original, "{path}");
        assert_eq!(file_mode(path)?, 0o600);
        assert_eq!(file_mode(path.parent().unwrap())?, 0o700);
    }
    assert_eq!(fs_err::read(sentinel)?, b"preserve me\n");

    write_fixture(
        &project.config_path,
        r#"php: "8.4"
root: public
env:
  APP_URL: "${url}"
"#,
    )?;

    gateway.reconcile().await?;
    assert_eq!(pids()?, initial_pids);
    for path in generated.keys() {
        write_fixture(path, "# externally edited generated file\n")?;
    }
    let defaults = php_track_defaults(&paths, "8.4")?;
    fs::remove_file(&defaults.php_ini)?;
    fs::delete_dir_all(&defaults.conf_dir)?;

    gateway.reconcile().await?;
    assert_eq!(pids()?, initial_pids);
    assert_eq!(
        fs::read_to_string(&defaults.php_ini)?,
        PHP_TRACK_DEFAULT_INI
    );
    assert!(fs::path_is_directory(&defaults.conf_dir)?);
    fs::remove_file_if_exists(&defaults.php_ini)?;
    fs::ensure_user_dir(&defaults.php_ini)?;
    let invalid_defaults_result = gateway.reconcile().await;

    for (root, count) in roots.iter().zip(validations) {
        assert_eq!(fake_validator_spawns(root)?, count?);
        assert!(recorded_loads(root)?.is_empty());
    }
    assert_eq!(gateway.configs("8.4", &project)?, generated);
    let Err(DaemonError::State(StateError::Filesystem { path, .. })) = invalid_defaults_result
    else {
        bail!("expected invalid PHP defaults path, got {invalid_defaults_result:?}");
    };
    assert_eq!(path, defaults.php_ini);
    assert_eq!(
        projects.status(RuntimeSubject::php_worker("8.4"))?,
        Some(RuntimeObservedStatus::Failed)
    );

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn targeted_project_reconciliation_never_reloads_a_running_worker() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (acme, _) = projects.seed_php_project(Some("8.4"))?;
    let other = projects.link("other", "other.test", Some("8.4"), "php: \"8.4\"\n")?;
    let unrelated = projects.link("api", "api.acme.test", Some("8.3"), "php: \"8.3\"\n")?;
    projects.install_route_worker("8.3")?;
    projects.install_worker("8.5", "fake-frankenphp-8.5-pv1")?;

    gateway
        .reconcile()
        .await
        .context("start initial targeted-reconciliation runtimes")?;
    let peer_state = || -> Result<_> {
        Ok((
            gateway.pid()?,
            gateway.worker_pid("8.3")?,
            gateway.worker_pid("8.4")?,
            gateway_requests(&paths.worker_root_config("8.3"))?,
            recorded_loads(&paths.worker_root_config("8.4"))?,
            fs::read_to_string(&gateway.fragment(&unrelated))?,
            fs::read_to_string(&gateway.fragment(&other))?,
        ))
    };
    let peers = peer_state()?;
    let gateway_loads = gateway.load_count()?;
    let assert_gateway_loads = |delta: usize| -> Result<()> {
        assert_eq!(peer_state()?, peers);
        assert_eq!(gateway.load_count()?, gateway_loads + delta);
        Ok(())
    };

    let assert_recovered = |database: &Database| -> Result<()> {
        let states = database.runtime_observed_states()?;
        for subject in [
            RuntimeSubject::Gateway,
            RuntimeSubject::php_worker("8.4"),
            RuntimeSubject::php_worker("8.3"),
        ] {
            let state = subject
                .observation_in(&states)
                .context("missing runtime observation")?;
            assert_eq!(state.status, RuntimeObservedStatus::Running);
            assert_eq!(
                state.message.as_deref(),
                Some(GATEWAY_RECONCILIATION_SUMMARY)
            );
        }
        Ok(())
    };
    assert_recovered(&projects.database)?;
    for subject in [RuntimeSubject::Gateway, RuntimeSubject::php_worker("8.4")] {
        projects.database.record_runtime_observed_snapshot(
            subject,
            RuntimeObservedStatus::Failed,
            Some("previous readiness failure"),
        )?;
    }

    write_fixture(&unrelated.config_path, "php: [\n")?;
    write_fixture(
        &acme.config_path,
        r#"php: "8.4"
root: public
env:
  APP_URL: "${url}"
"#,
    )?;
    gateway.reconcile_project(&acme.id).await?;

    assert_gateway_loads(0)?;
    assert_recovered(&projects.database)?;

    write_fixture(&acme.path.join("web/index.php"), "<?php\n")?;
    write_fixture(&acme.config_path, "php: \"8.4\"\nroot: web\n")?;
    gateway.reconcile_project(&acme.id).await?;

    assert_gateway_loads(1)?;

    projects.rename(&acme, "www.acme.test")?;
    gateway.reconcile_project(&acme.id).await?;

    assert_gateway_loads(2)?;

    write_fixture(&acme.config_path, "php: \"8.5\"\nroot: web\n")?;
    // System reconciliation releases undesired workers' assignments. Seed the new
    // worker's test port at the transition, rather than racing other tests for 45000.
    seed_worker_port(&mut projects.database, "8.5")?;
    projects
        .database
        .replace_project_php_runtime(&acme.id, &php_runtime_input("8.5", &[]))?;
    gateway
        .reconcile_project(&acme.id)
        .await
        .context("switch the target Project to PHP 8.5")?;

    assert_gateway_loads(3)?;
    assert!(paths.worker_runtime_metadata("8.5").exists());

    let original_key = fs::read_to_string(&paths.ca_intermediate_key())?;
    write_fixture(&paths.ca_intermediate_key(), "invalid replacement key\n")?;
    write_failing_validator(&gateway.caddy)?;
    assert_matches!(
        gateway.reconcile_project(&acme.id).await,
        Err(DaemonError::Platform(
            platform::PlatformError::LocalCaUnavailable { .. }
        )),
        "expected to reject a broken signing key before loading Caddy"
    );
    write_fixture(&paths.ca_intermediate_key(), &original_key)?;
    pv_fake::install(&gateway.caddy, Persona::Caddy)?;
    write_fixture(&unrelated.config_path, "php: \"8.3\"\n")?;

    write_fixture(&acme.config_path, "serve: false\nphp: \"8.5\"\n")?;
    projects
        .database
        .link_project(relink_input(&acme, None, Some("8.5")))?;
    // A missing site means the files no longer prove what the Gateway runs.
    fs::remove_file(&gateway.fragment(&acme))?;
    gateway.reconcile_promoted_project(&acme.id).await?;
    assert_eq!(gateway.load_count()?, gateway_loads + 4);
    assert!(!paths.worker_runtime_metadata("8.5").exists());
    assert!(!gateway.fragment(&acme).exists());
    write_fixture(&acme.config_path, "php: \"8.5\"\n")?;
    // Stopping the undemanded worker releases its seeded port. Seed a fresh one instead of
    // racing parallel tests on defaults.
    seed_worker_port(&mut projects.database, "8.5")?;
    projects
        .database
        .link_project(relink_input(&acme, Some("acme.test"), Some("8.5")))?;
    gateway
        .reconcile()
        .await
        .context("restore the served Project after stopping its PHP 8.5 worker")?;
    assert!(gateway.fragment(&acme).exists());

    projects.database.record_runtime_observed_snapshot(
        RuntimeSubject::php_worker("8.3"),
        RuntimeObservedStatus::Failed,
        Some("stale worker cleanup failed"),
    )?;
    gateway.reconcile_promoted_project(&acme.id).await?;
    assert_eq!(
        projects.status(RuntimeSubject::php_worker("8.3"))?,
        Some(RuntimeObservedStatus::Running)
    );

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn targeted_project_reconciliation_preserves_old_route_until_new_worker_is_ready()
-> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (project, old_port) = projects.seed_php_project(Some("8.4"))?;
    let worker = projects.install_worker("8.5", "fake-8.5")?;
    write_fixture(
        &worker,
        "#!/bin/sh\nif [ \"$1\" = validate ]; then exit 0; fi\nexit 1\n",
    )?;
    set_mode(&worker, 0o700)?;

    gateway.reconcile().await?;
    let gateway_pid = gateway.pid()?;
    let old_worker_pid = gateway.worker_pid("8.4")?;
    let roots = || {
        gateway
            .roots("8.4")
            .into_iter()
            .map(|root| fs::read_to_string(&root))
            .collect::<Result<Vec<_>, _>>()
    };
    let old_roots = roots()?;
    let gateway_loads = gateway.load_count()?;

    write_fixture(&project.config_path, "php: \"8.5\"\nroot: public\n")?;
    let new_port = seed_worker_port(&mut projects.database, "8.5")?;
    projects
        .database
        .replace_project_php_runtime(&project.id, &php_runtime_input("8.5", &[]))?;
    assert_matches!(
        gateway.reconcile_project(&project.id).await,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason == "runtime `php-worker-8.5` exited before readiness was verified"
    );
    assert!(process_is_alive(gateway_pid)?);
    assert!(process_is_alive(old_worker_pid)?);
    assert_eq!(roots()?, old_roots);
    gateway.assert_route(&project, old_port, Some("acme.test"))?;
    assert_eq!(gateway.load_count()?, gateway_loads);
    assert!(!paths.worker_runtime_metadata("8.5").exists());

    pv_fake::install(&worker, Persona::FrankenPhp)?;
    gateway
        .reconcile_promoted_project(&project.id)
        .await
        .context("retrying PHP runtime transition")?;

    assert_eq!(gateway.pid()?, gateway_pid);
    assert!(paths.worker_runtime_metadata("8.5").exists());
    wait_for_process_exit(old_worker_pid).await?;
    assert!(!paths.worker_runtime_metadata("8.4").exists());

    let new_worker_pid = gateway.worker_pid("8.5")?;
    // Invalid config after a switch must keep the committed track.
    write_fixture(&project.config_path, "php: [\n")?;
    gateway.reconcile().await?;
    projects.assert_error(&project.id, &project_config_error(&project.path)?)?;
    gateway.assert_route(&project, new_port, Some("acme.test"))?;
    assert_eq!(gateway.worker_pid("8.5")?, new_worker_pid);
    assert!(process_is_alive(new_worker_pid)?);
    assert!(!paths.worker_runtime_metadata("8.4").exists());

    write_fixture(&project.config_path, "serve: false\nphp: \"8.5\"\n")?;
    projects
        .database
        .link_project(relink_input(&project, None, Some("8.5")))?;
    gateway
        .reject_load(gateway.reconcile_project(&project.id))
        .await?;
    gateway.assert_route(&project, new_port, Some("acme.test"))?;
    assert!(process_is_alive(new_worker_pid)?);

    gateway
        .reconcile_project(&project.id)
        .await
        .context("retrying resource-only transition")?;

    gateway.assert_route(&project, new_port, None)?;
    wait_for_process_exit(new_worker_pid).await?;
    assert!(!paths.worker_runtime_metadata("8.5").exists());

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn gateway_reconciliation_reloads_only_if_the_applied_fingerprint_is_missing() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    projects.install_worker("8.4", "fake-frankenphp-pv1")?;
    assert_eq!(gateway.reconcile().await?, GATEWAY_RECONCILIATION_SUMMARY);
    assert!(!paths.worker_runtime_metadata("8.4").exists());
    let pid = gateway.pid()?;
    let record = paths.gateway_runtime_metadata();
    let root = paths.gateway_root_config();
    let validations = fake_validator_spawns(&root)?;
    let mut metadata = runtime_metadata(&record)?;
    let applied = metadata["applied_config_fingerprint"].clone();
    assert!(applied.is_string());

    // Reverting an unapplied change needs no validation or load.
    metadata["desired_config_fingerprint"] = json!("sha256:v1:unapplied");
    write_fixture(&record, &serde_json::to_string(&metadata)?)?;
    gateway.reconcile().await?;
    metadata = runtime_metadata(&record)?;
    assert_eq!(gateway.pid()?, pid);
    assert_eq!(gateway.load_count()?, 0);
    assert_eq!(fake_validator_spawns(&root)?, validations);
    assert_eq!(metadata["desired_config_fingerprint"], applied);
    assert_eq!(metadata["applied_config_fingerprint"], applied);

    // Without proof of what is running the same config must be applied again.
    metadata
        .as_object_mut()
        .unwrap()
        .remove("applied_config_fingerprint");
    write_fixture(&record, &serde_json::to_string(&metadata)?)?;
    gateway.reconcile().await?;
    assert_eq!(gateway.pid()?, pid);
    assert_eq!(fake_validator_spawns(&root)?, validations + 1);
    assert_eq!(gateway.load_count()?, 1);
    let metadata = runtime_metadata(&record)?;
    assert_eq!(metadata["applied_config_fingerprint"], applied);
    assert_ne!(metadata["replacement_required"], true);

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn ca_rotation_replaces_only_the_gateway_and_reuses_the_new_chain() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let track = "8.4";
    projects.install_route_worker(track)?;
    projects.link("app", "app.test", Some(track), "php: \"8.4\"\n")?;
    gateway.reconcile().await?;
    let first = gateway.pid()?;
    let worker = gateway.worker_pid(track)?;
    let storage = |fingerprint: &str| paths.certificates().join(format!("caddy-{fingerprint}"));
    let old = storage(&platform::LocalCa::read(&paths)?.metadata.fingerprint);
    write_fixture(
        &old.join("pki/authorities/local/intermediate.key"),
        "retired issuer",
    )?;
    let unrelated = storage(&"1".repeat(64)).join("notes");
    write_fixture(&unrelated, "preserve")?;
    let link = storage(&"2".repeat(64));
    fs::symlink_file(&old, &link)?;
    gateway.reconcile().await?;
    assert!(old.exists());

    let ca = pv_fake::seed_local_ca(&paths)?;
    let current = storage(&ca.metadata.fingerprint);
    fs::ensure_user_dir(&current.join("certificates/local"))?;
    write_fixture(&current.join("keep"), "current")?;
    fs::remove_file(&paths.ca_intermediate_key())?;
    assert!(gateway.reconcile().await.is_err());
    assert!(old.exists());

    ca.write(&paths)?;
    gateway.reconcile().await?;
    assert!(!old.exists());
    assert_eq!(fs::read_link(&link)?, old);
    assert!(unrelated.exists());
    assert!(current.join("keep").exists());
    let replacement = gateway.pid()?;
    assert_ne!(first, replacement);
    assert_eq!(worker, gateway.worker_pid(track)?);
    assert_eq!(
        runtime_metadata(&paths.gateway_runtime_metadata())?["config_fingerprint"],
        ca.metadata.fingerprint
    );
    gateway.reconcile().await?;
    assert_eq!(replacement, gateway.pid()?);
    assert_eq!(gateway.load_count()?, 0);
    gateway.guard.cleanup().await
}

#[tokio::test]
async fn gateway_reconciliation_validates_changed_or_missing_ca_key() -> Result<()> {
    let (projects, paths, mut gateway) = TestGateway::home()?;
    let root = paths.gateway_root_config();
    let record = paths.gateway_runtime_metadata();
    gateway.reconcile().await?;
    let initial = runtime_metadata(&record)?;
    assert!(initial["applied_config_fingerprint"].is_string());
    let initial_root = fs_err::read(&root)?;
    let initial_current = fake_admin_current_bytes(&root)?;
    let initial_certificate = fs_err::read(paths.ca_certificate())?;
    let assert_unchanged = || -> Result<()> {
        let metadata = runtime_metadata(&record)?;
        assert_eq!(metadata["pid"], initial["pid"]);
        assert_eq!(
            metadata["applied_config_fingerprint"],
            initial["applied_config_fingerprint"]
        );
        assert_ne!(metadata["replacement_required"], true);
        assert_eq!(fs_err::read(&root)?, initial_root);
        assert_eq!(fake_admin_current_bytes(&root)?, initial_current);
        assert_eq!(fs_err::read(paths.ca_certificate())?, initial_certificate);
        assert_eq!(gateway.load_count()?, 0);
        Ok(())
    };

    write_failing_validator(&gateway.caddy)?;
    assert_eq!(gateway.reconcile().await?, GATEWAY_RECONCILIATION_SUMMARY);
    assert_unchanged()?;

    for replacement in [Some("invalid replacement key\n"), None] {
        if let Some(replacement) = replacement {
            write_fixture(&paths.ca_intermediate_key(), replacement)?;
        } else {
            fs::remove_file(&paths.ca_intermediate_key())?;
        }
        let result = gateway.reconcile().await;
        assert_matches!(
            result,
            Err(DaemonError::Platform(
                platform::PlatformError::LocalCaUnavailable { .. }
            ))
        );
        assert_eq!(
            projects.status(RuntimeSubject::Gateway)?,
            Some(RuntimeObservedStatus::Failed)
        );
        assert_unchanged()?;
    }

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn gateway_reconciliation_replaces_legacy_admin_off_process_before_admin_contact()
-> Result<()> {
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let (tempdir, paths, mut runtime_guard) = RuntimeGuard::home()?;
    seed_foundation_caddy(&paths)?;
    let legacy_release = tempdir.path().join("fake-caddy-legacy-release");
    let legacy_executable = legacy_release.join("bin/caddy");

    pv_fake::install(&legacy_executable, Persona::Caddy)?;

    let http_port = pv_fake::port()?;
    write_fixture(
        &paths.gateway_root_config(),
        &format!("{{\n    admin off\n    http_port {}\n}}\n", http_port),
    )?;
    let mut legacy_spec = gateway_process_spec(&paths, &legacy_executable)?;
    legacy_spec.resource_name = "gateway".to_owned();
    legacy_spec.track = "core".to_owned();
    let legacy_process = supervisor::start(&paths, &legacy_spec).await?;
    assert!(
        supervisor::adopt_recorded(&paths, &paths.gateway_runtime_metadata(),)?.is_some(),
        "legacy fixture must be adoptable before reconciliation"
    );

    let summary = reconcile_installed_gateway(&paths, &gateway_listeners).await?;
    assert_eq!(summary, GATEWAY_RECONCILIATION_SUMMARY);
    wait_until(Duration::from_secs(1), async || {
        Ok(legacy_process.has_exited()?)
    })
    .await
    .context("legacy Gateway was not reaped after replacement")?;

    let replacement_pid = runtime_pid(&paths.gateway_runtime_metadata())?;
    let root_config = fs::read_to_string(&paths.gateway_root_config())?;
    assert!(root_config.contains(&format!(
        "admin \"unix/{}|0600\"",
        paths.gateway_admin_socket()
    )));
    assert!(!root_config.contains("admin off"));

    reconcile_installed_gateway(&paths, &gateway_listeners).await?;
    let stable_pid = runtime_pid(&paths.gateway_runtime_metadata())?;
    assert_eq!(stable_pid, replacement_pid);

    runtime_guard.cleanup().await
}

#[tokio::test]
async fn gateway_reconciliation_replaces_a_dead_process_or_lost_record() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    projects.install_worker("8.3", "fake-frankenphp-83-pv1")?;
    projects.seed_php_project(None)?;
    assert_eq!(gateway.reconcile().await?, GATEWAY_RECONCILIATION_SUMMARY);
    let metadata = paths.gateway_runtime_metadata();
    assert!(!paths.worker_runtime_metadata("8.3").exists());
    assert_eq!(
        runtime_metadata(&paths.worker_runtime_metadata("8.4"))?["command"],
        projects
            .directory
            .path()
            .join("fake-frankenphp-pv1/bin/frankenphp")
            .as_str()
    );
    let snapshot = projects.database.runtime_observed_states()?;
    timestamp_settings().bind(|| {
        assert_debug_snapshot!(
            "gateway_reconciliation_starts_gateway_and_one_worker_per_php_track",
            snapshot
        )
    });

    for lose_record in [false, true] {
        let pid = gateway.pid()?;
        let process =
            supervisor::adopt_recorded(&paths, &metadata)?.context("gateway is not adoptable")?;
        assert_eq!(process.pid(), pid);
        if lose_record {
            // A cancelled start can leave PV's own monitor holding the listeners.
            fs::remove_file(&metadata)?;
        } else {
            process.stop(Duration::from_secs(1)).await?;
        }
        assert_eq!(gateway.reconcile().await?, GATEWAY_RECONCILIATION_SUMMARY);
        assert_ne!(gateway.pid()?, pid);
        assert!(!process_is_alive(pid)?);
    }

    // After a computer restart, another program can have the pid in the Gateway's record.
    let monitor_record = paths.monitor_dir("gateway").join("monitor.json");
    let mut monitor = runtime_metadata(&monitor_record)?;
    let mut runtime = runtime_metadata(&metadata)?;
    supervisor::stop_subject(&paths, &metadata).await?;
    monitor["boot_session_id"] = json!("00000000-0000-0000-0000-000000000001");
    runtime["pid"] = json!(std::process::id());
    write_fixture(&monitor_record, &monitor.to_string())?;
    write_fixture(&metadata, &runtime.to_string())?;
    assert_eq!(gateway.reconcile().await?, GATEWAY_RECONCILIATION_SUMMARY);
    assert_ne!(gateway.pid()?, std::process::id());
    gateway.guard.cleanup().await
}

#[tokio::test]
async fn validation_stops_the_process_group_on_exit_timeout_and_cancellation() -> Result<()> {
    enum Finish {
        Exit,
        Timeout,
        Cancel,
    }
    let clock = clock::install_fake_for_test();
    for finish in [Finish::Exit, Finish::Timeout, Finish::Cancel] {
        let (directory, paths) = test_home()?;
        let spec = worker_process_spec(&paths, &php_worker_plan("8.4"), directory.path())?;
        let validator = &spec.command;
        let pids = directory.path().join("validator.pids");
        let config = directory.path().join("Caddyfile");

        // Unlike pv-fake's descendant, this one outlives its parent and retains both output pipes.
        let action = match finish {
            Finish::Exit => "exit 0",
            Finish::Timeout | Finish::Cancel => r#"wait "$!""#,
        };
        write_fixture(
            validator,
            &format!(
                r#"#!/bin/sh
set -eu
test "$1" = validate
sleep 150 &
echo "$$ $!" > {temporary}
mv {temporary} {published}
{action}
"#,
                temporary = shell_single_quoted(&format!("{pids}.tmp")),
                published = shell_single_quoted(pids.as_str()),
            ),
        )?;
        set_mode(validator, 0o700)?;
        write_fixture(&config, "{}\n")?;
        {
            let validation = validate_config(&paths, &spec, &config);
            tokio::pin!(validation);
            if matches!(finish, Finish::Exit) {
                real::timeout(Duration::from_secs(5), validation).await??;
            } else {
                tokio::select! {
                    result = &mut validation => bail!("validator finished early: {result:?}"),
                    ready = wait_for_existing_path_count(slice::from_ref(&pids), 1) => ready?,
                }
                if matches!(finish, Finish::Timeout) {
                    clock
                        .advance_when_waiting(&CONFIG_VALIDATION_TIMEOUT)
                        .await?;
                    assert_matches!(
                        validation.await,
                        Err(DaemonError::ProtocolTimedOut {
                            phase: "FrankenPHP config validation"
                        })
                    );
                }
                // The cancellation case drops the pending validation future here.
            }
        }
        let pids = state::fs::read_to_string(&pids)?;
        let (leader, descendant) = pids
            .trim()
            .split_once(' ')
            .context("validator process IDs")?;
        wait_for_process_exit(leader.parse()?).await?;
        wait_for_process_exit(descendant.parse()?).await?;
    }
    Ok(())
}

#[tokio::test]
async fn retired_worker_cleanup_removes_runtime_identity() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (project, surviving_project) = projects.separate_tracks()?;
    gateway.reconcile().await?;
    let retiring_worker_pid = gateway.worker_pid("8.4")?;
    let surviving_worker_pid = gateway.worker_pid("8.3")?;
    assert!(process_is_alive(surviving_worker_pid)?);
    let retiring_worker_config_dir = paths.worker_config_dir("8.4");

    execute(
        &mut projects.database,
        "DELETE FROM managed_resource_tracks WHERE resource_name = 'frankenphp' AND track = '8.4'",
        [],
    )?;
    projects.database.unlink_project(&project.id)?;

    gateway.reconcile().await?;

    wait_for_process_exit(retiring_worker_pid).await?;
    gateway.reconcile_project(&surviving_project.id).await?;
    let events = reconciliation_phase_events(&paths, "targeted-gateway-test")?;
    let phases = events
        .iter()
        .map(|event| {
            (
                event["phase"].as_str().unwrap(),
                event["subject"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        phases,
        [
            ("workers", "target_project"),
            ("gateway", "target_project"),
            ("workers", "stale_workers")
        ]
    );

    assert!(!process_is_alive(retiring_worker_pid)?);
    assert!(!paths.worker_runtime_metadata("8.4").exists());
    assert!(!paths.worker_admin_socket("8.4").exists());
    assert!(!retiring_worker_config_dir.exists());

    assert_eq!(
        PortAssignment::worker_port(&projects.database.assigned_ports()?, "8.4"),
        None
    );

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn gateway_reconciliation_preserves_project_fragments_for_invalid_project_config()
-> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (project, worker_port) = projects.seed_php_project(Some("8.4"))?;

    // Only the previously served Project has a route to preserve.
    let broken = projects.link("broken", "broken.test", Some("8.4"), "php: [\n")?;
    gateway.reconcile().await?;
    gateway.assert_route(&project, worker_port, Some("acme.test"))?;
    gateway.assert_route(&broken, worker_port, None)?;
    projects.assert_error(&broken.id, &project_config_error(&broken.path)?)?;
    projects.database.unlink_project(&broken.id)?;

    let fragment_path = gateway.fragment(&project);
    let fragment = fs::read_to_string(&fragment_path)?;

    write_fixture(&project.config_path, "php: [\n")?;
    let validation_error = project_config_error(&project.path)?;

    gateway.reconcile().await?;
    gateway.assert_route(&project, worker_port, Some("acme.test"))?;
    projects.assert_error(&project.id, &validation_error)?;
    let gateway_root_config = fs::read_to_string(&paths.gateway_root_config())?;
    assert!(gateway_root_config.contains("import "));
    assert!(!gateway_root_config.contains("PV Gateway is running"));

    // Leading comments leave the site intact, and saved binds are normalised. A rejected load
    // restores the exact bytes.
    let edited = format!(
        "# edited\n{}",
        fragment.replace("bind fd/4", "bind 127.0.0.1 ::1")
    );
    write_fixture(&fragment_path, &edited)?;
    gateway.reject_load(gateway.reconcile()).await?;
    assert_eq!(fs::read_to_string(&fragment_path)?, edited);
    let gateway_loads = gateway.load_count()?;
    for unreadable in [false, true] {
        if unreadable {
            fs::remove_file(&project.config_path)?;
            fs::ensure_user_dir(&project.config_path)?;
        }
        gateway.reconcile().await?;
        assert_eq!(gateway.load_count()?, gateway_loads + 1);
        assert_eq!(
            fs::read_to_string(&fragment_path)?,
            format!("# edited\n{fragment}")
        );
    }
    assert_eq!(gateway.worker_load_count("8.4")?, 0);
    fs::delete_dir_all(&project.config_path)?;
    write_fixture(&project.config_path, "php: [\n")?;
    let site_body = fragment
        .strip_suffix("}\n")
        .context("missing site closing brace")?;
    for (case, unrecognised) in [
        (
            "extra address",
            fragment.replace(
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
            fragment.replace("        format json", "        format json # comment"),
        ),
        (
            "tokens after opening brace",
            fragment.replace("    bind fd/4", "    bind fd/4 { extra"),
        ),
    ] {
        projects
            .database
            .assign_port(PortRequest::php_worker("8.4", worker_port), |_| true)?;
        write_fixture(&fragment_path, &unrecognised)?;
        gateway.reconcile().await?;

        assert!(!fs::path_entry_exists(&fragment_path)?, "retained {case}");
        projects.assert_error(&project.id, &validation_error)?;
    }

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn gateway_reconciliation_recovers_peer_with_a_stale_persisted_extension() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let sql_project = projects.link(
        "sql",
        "sql.test",
        Some("8.4"),
        "php:\n  version: 8.4\n  extensions: [redis, pdo_sqlsrv]\n",
    )?;
    let peer_project = projects.link("peer", "peer.test", Some("8.3"), "php: 8.3\n")?;
    seed_php_cli(&paths, "8.4", &["redis", "pdo_sqlsrv"])?;
    let sql_release = projects.directory.path().join("old-frankenphp-84-release");
    seed_frankenphp(&paths, "8.4", &sql_release, &["redis", "pdo_sqlsrv"])?;
    let peer_release = projects.directory.path().join("frankenphp-83-release");
    seed_frankenphp(&paths, "8.3", &peer_release, &[])?;

    let sql_runtime_key = "8.4+pdo_sqlsrv+redis";
    projects.database.replace_project_php_runtime(
        &sql_project.id,
        &php_runtime_input("8.4", &["redis", "pdo_sqlsrv"]),
    )?;
    seed_worker_port(&mut projects.database, sql_runtime_key)?;
    seed_worker_port(&mut projects.database, "8.3")?;

    gateway.reconcile().await?;
    let sql_metadata = paths.worker_runtime_metadata(sql_runtime_key);
    let peer_metadata = paths.worker_runtime_metadata("8.3");
    assert!(process_is_alive(runtime_pid(&sql_metadata)?)?);
    let peer_pid = runtime_pid(&peer_metadata)?;
    let sql_route = paths
        .gateway_projects_config_dir()
        .join(format!("{}.Caddyfile", sql_project.id));
    let saved_route = fs::read_to_string(&sql_route)?;

    write_fixture(&sql_project.config_path, "php: [\n")?;
    let new_release = projects.directory.path().join("new-frankenphp-84-release");
    seed_frankenphp(&paths, "8.4", &new_release, &["redis"])?;
    stop_recorded_runtime_preserving_files(&paths, &peer_metadata).await?;

    gateway.reconcile_promoted_project(&peer_project.id).await?;

    let restarted_peer = runtime_pid(&peer_metadata)?;
    assert_ne!(restarted_peer, peer_pid);
    assert!(process_is_alive(restarted_peer)?);
    assert!(process_is_alive(runtime_pid(&sql_metadata)?)?);
    assert_eq!(fs::read_to_string(&sql_route)?, saved_route);

    // The Project's switch to another track failed, so only its saved route uses this one. That
    // still protects the track, unless the uninstall is forced.
    projects
        .database
        .replace_project_php_runtime(&sql_project.id, &php_runtime_input("8.3", &[]))?;
    let removed = [ResourceTrack::new("frankenphp", "8.4")];
    projects
        .database
        .record_managed_resource_tracks_removal_intent(&removed, false, false)?;
    gateway.reconcile().await?;
    assert!(process_is_alive(runtime_pid(&sql_metadata)?)?);
    assert_eq!(fs::read_to_string(&sql_route)?, saved_route);

    projects
        .database
        .record_managed_resource_tracks_removal_intent(&removed, false, true)?;
    stop_recorded_runtime_preserving_files(&paths, &peer_metadata).await?;
    gateway.reconcile_promoted_project(&peer_project.id).await?;
    let peer_after_removal = runtime_pid(&peer_metadata)?;
    assert_ne!(peer_after_removal, restarted_peer);
    assert!(process_is_alive(peer_after_removal)?);
    assert!(!fs::path_entry_exists(&sql_route)?);
    assert!(!fs::path_entry_exists(&sql_metadata)?);
    gateway.guard.cleanup().await
}

#[test]
fn gateway_runtime_plan_preserves_a_stale_extension_key_without_saved_fragments() -> Result<()> {
    let (mut projects, paths) = TestProjects::new()?;
    let linked = projects.link("acme", "acme.test", Some("8.4"), "php: [\n")?;
    let project = projects
        .database
        .replace_project_php_runtime(&linked.id, &php_runtime_input("8.4", &["redis"]))?;
    seed_php_cli(&paths, "8.4", &["redis"])?;
    let release = projects.directory.path().join("frankenphp-release");
    seed_frankenphp(&paths, "8.4", &release, &[])?;
    let validation_error = project_config_error(&project.path)?;

    // Without a saved route, the invalid Project has no worker to reconstruct.
    assert!(build_runtime_plan(&paths)?.workers.is_empty());
    projects.assert_error(&project.id, &validation_error)?;

    // A valid config waiting to be applied still runs on the persisted runtime.
    write_fixture(&project.config_path, "serve: false\n")?;
    let plan = build_runtime_plan(&paths)?;
    assert_eq!(plan.workers.len(), 1);
    let worker = &plan.workers["8.4+redis"];
    assert_eq!(worker.runtime_key, "8.4+redis");
    let spec = worker_process_spec(&paths, worker, &release)?;
    assert_eq!(
        spec.private_environment
            .get("PHP_INI_SCAN_DIR")
            .map(String::as_str),
        Some(php_track_defaults(&paths, "8.4")?.conf_dir.as_str()),
    );

    write_fixture(
        &release.join("share/pv/php-extensions.json"),
        "invalid JSON",
    )?;
    assert_matches!(
        worker_process_spec(&paths, worker, &release),
        Err(DaemonError::Resources(ResourcesError::InvalidArtifactLayout { resource, .. }))
            if resource == "frankenphp"
    );

    Ok(())
}

#[test]
fn gateway_runtime_plan_recovers_a_preserved_route_without_metadata() -> Result<()> {
    let (mut projects, paths) = TestProjects::new()?;
    let project = projects.link("acme", "acme.test", Some("8.4"), "php: [\n")?;
    let port = seed_worker_port(&mut projects.database, "8.4")?;
    pv_fake::seed_local_ca(&paths)?;
    let hostname = project.served_hostname()?;
    let root = project.path.join("public");
    write_fixture(
        &paths
            .gateway_projects_config_dir()
            .join(format!("{}.Caddyfile", project.id)),
        &render_gateway_project_config(&paths, hostname, &root, GatewayUpstream::Php(port))?,
    )?;

    let plan = build_runtime_plan(&paths)?;
    let worker = &plan.workers["8.4"];
    let [planned_project] = worker.projects.as_slice() else {
        bail!("expected only the preserved Project: {plan:#?}");
    };

    assert_eq!(worker.runtime_key, "8.4");
    assert_eq!(planned_project.id, project.id);
    assert!(!planned_project.render_config);

    Ok(())
}

#[tokio::test]
async fn gateway_reconciliation_preserves_active_fragments_when_validation_fails() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    projects.seed_php_project(Some("8.4"))?;
    let fake_frankenphp = projects
        .directory
        .path()
        .join("fake-frankenphp-pv1/bin/frankenphp");

    gateway.reconcile().await?;
    let config = || fs::read_to_string(&paths.worker_root_config("8.4"));
    let active = config()?;

    // Failed validation must leave both the live tree and its directory entries intact.
    let worker_files = || -> Result<_> {
        Ok(fs::read_dir_paths(&paths.worker_config_dir("8.4"))?
            .into_iter()
            .collect::<BTreeSet<_>>())
    };
    let before = worker_files()?;
    write_failing_validator(&fake_frankenphp)?;
    move_worker_port(&mut projects.database, "8.4")?;

    assert_matches!(
        gateway.reconcile().await,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason.contains("FrankenPHP config validation failed")
    );
    assert_eq!(worker_files()?, before);
    assert_eq!(config()?, active);

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn gateway_reconciliation_loads_exact_gateway_and_worker_roots_without_restarting()
-> Result<()> {
    let (mut projects, _, mut gateway) = TestGateway::home()?;
    let (project, _) = projects.separate_tracks()?;
    gateway.reconcile().await?;
    let pids = || -> Result<_> {
        Ok([
            gateway.pid()?,
            gateway.worker_pid("8.4")?,
            gateway.worker_pid("8.3")?,
        ])
    };
    let initial_pids = pids()?;

    // A new hostname only concerns the Gateway.
    projects.rename(&project, "changed.acme.test")?;
    gateway.reconcile().await?;
    assert_eq!(gateway.load_count()?, 1);
    assert_eq!(gateway.worker_load_count("8.4")?, 0);

    let port = move_worker_port(&mut projects.database, "8.4")?;
    gateway.reconcile().await?;
    gateway.assert_route(&project, port, Some("changed.acme.test"))?;

    assert_eq!(pids()?, initial_pids);
    assert_eq!(gateway.worker_load_count("8.3")?, 0);
    for (root, load_count) in gateway.roots("8.4").into_iter().zip([2, 1]) {
        let loads = recorded_loads(&root)?;
        assert_eq!(loads.len(), load_count, "{loads:?}");
        let load = loads.last().context("missing load")?;
        assert_eq!(load.status, 200);
        assert_eq!(load.body, fs::read_to_string(&root)?);
        assert!(load.body.ends_with('\n'));
        let requests = gateway_requests(&root)?;
        assert!(
            requests
                .iter()
                .any(|request| request.method == "GET" && request.path == "/config/")
        );
    }

    gateway.guard.cleanup().await
}

/// A worker answers 404 for a folder without a marker, and must not serve the folder of a Project that
/// left it.
#[tokio::test]
async fn served_folder_markers_follow_the_gateway_routes() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (acme, other) = projects.separate_tracks()?;
    let ports = projects.database.assigned_ports()?;
    let port = |track| PortAssignment::worker_port(&ports, track).context("missing worker port");
    let (acme_port, other_port) = (port("8.4")?, port("8.3")?);
    let marker = |port, project: &ProjectRecord, root: &str| -> Result<Utf8PathBuf> {
        Ok(paths
            .worker_served_dir(port)
            .join(project.path.strip_prefix("/")?)
            .join(root)
            .join(".pv-served"))
    };
    let public = marker(acme_port, &acme, "public")?;
    let peer = marker(other_port, &other, "public")?;
    gateway.reconcile().await?;
    let markers = || files_in(&paths.served());
    assert_eq!(markers()?, BTreeSet::from([public.clone(), peer.clone()]));

    // Either kind of pass puts lost markers back, without loading the Gateway.
    for targeted in [true, false] {
        fs::delete_dir_all(&paths.served())?;
        if targeted {
            gateway.reconcile_project(&acme.id).await?;
        } else {
            gateway.reconcile().await?;
        }
        assert_eq!(markers()?, BTreeSet::from([public.clone(), peer.clone()]));
    }
    assert_eq!(gateway.load_count()?, 0);

    // The previous route keeps working until the Gateway has switched. `.` is no part of the path, and
    // the marker is at the folder's real name, not at the escaped one in the Gateway's config.
    let odd = r#"w {env.HOME} {$HOME} \{ "é" "#;
    let web = marker(acme_port, &acme, odd)?;
    write_fixture(&acme.path.join(odd).join("index.php"), "<?php\n")?;
    write_fixture(
        &acme.config_path,
        &format!("php: '8.4'\nroot: './{odd}/.'\n"),
    )?;
    gateway
        .reject_load(gateway.reconcile_project(&acme.id))
        .await?;
    assert_eq!(
        markers()?,
        BTreeSet::from([public, web.clone(), peer.clone()])
    );
    gateway.reconcile_project(&acme.id).await?;
    assert_eq!(markers()?, BTreeSet::from([web.clone(), peer.clone()]));

    // A Project with a broken config keeps its last route, so it keeps its marker.
    write_fixture(&acme.config_path, "php: [\n")?;
    fs::delete_dir_all(&paths.served())?;
    gateway.reconcile().await?;
    assert_eq!(markers()?, BTreeSet::from([web.clone(), peer.clone()]));

    // So does one whose new document root is too long for a marker. No other Project notices.
    // Short steps, because the document root itself has to stay within the limit.
    let mut long = Utf8PathBuf::new();
    let too_long = loop {
        long.push("d".repeat(20));
        fs::ensure_user_dir(&acme.path.join(&long))?;
        let marker = marker(*RUNTIME_PORTS.end(), &acme, long.as_str())?;
        if let Err(error) = fs::path_entry_exists(&marker) {
            break format!("state error: {error}");
        }
    };
    write_fixture(&acme.config_path, &format!("php: '8.4'\nroot: {long}\n"))?;
    gateway.reconcile().await?;
    projects.assert_error(&acme.id, &too_long)?;
    assert_eq!(markers()?, BTreeSet::from([web, peer]));

    // Without its marker a Project can't be served, so PV doesn't route to it.
    let loads = gateway.load_count()?;
    write_fixture(&acme.config_path, "php: '8.4'\nroot: public\n")?;
    fs::delete_dir_all(&paths.worker_served_dir(acme_port))?;
    write_fixture(&paths.worker_served_dir(acme_port), "")?;
    assert_matches!(
        gateway.reconcile().await,
        Err(DaemonError::ProjectReconciliation { project_label, .. }) if project_label == "acme.test"
    );
    assert_eq!(gateway.load_count()?, loads);

    projects.database.unlink_project(&acme.id)?;
    projects.database.unlink_project(&other.id)?;
    gateway.reconcile().await?;
    assert_eq!(fs::read_dir_paths(&paths.served())?, [""; 0]);
    gateway.guard.cleanup().await
}

#[tokio::test]
async fn hostname_takeover_between_projects_on_one_worker_reconciles() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let config = "php: '8.4'\nroot: public\n";
    let parent = projects.link("parent", "laravel.test", Some("8.4"), config)?;
    let child = projects.link("child", "api.laravel.test", Some("8.4"), config)?;
    let worker = projects.install_route_worker("8.4")?;
    gateway.reconcile().await?;
    let sites = || fs::read_dir_paths(&paths.gateway_projects_config_dir());

    // Caddy rejects duplicate site addresses, even while two Projects swap names.
    projects.rename(&parent, "swap.test")?;
    projects.rename(&child, "laravel.test")?;
    projects.rename(&parent, "api.laravel.test")?;
    gateway.reconcile().await?;
    gateway.assert_route(&parent, worker, Some("api.laravel.test"))?;
    gateway.assert_route(&child, worker, Some("laravel.test"))?;
    assert_eq!(sites()?.len(), 2);

    projects.database.unlink_project(&child.id)?;
    projects.rename(&parent, "laravel.test")?;
    gateway.reconcile().await?;
    gateway.assert_route(&parent, worker, Some("laravel.test"))?;
    gateway.assert_route(&child, worker, None)?;
    assert_eq!(sites()?.len(), 1);
    gateway.guard.cleanup().await
}

/// Their files would otherwise stay in the worker's OPcache until PHP restarts.
#[tokio::test]
async fn worker_forgets_only_the_projects_that_leave_it() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let config = "php: '8.4'\n";
    let app = projects.link("app", "app.test", Some("8.4"), config)?;
    let nested = projects.link("app/nested", "nested.test", Some("8.4"), config)?;
    let sibling = projects.link("app2", "app2.test", Some("8.4"), config)?;
    let folder = |project: &ProjectRecord| format!("{}/", project.path);
    projects.install_route_worker("8.4")?;
    projects.install_route_worker("8.5")?;
    gateway.reconcile().await?;
    let worker_config = paths.worker_root_config("8.4");
    let calls = |track| -> Result<Vec<(u16, serde_json::Value)>> {
        gateway_requests(&paths.worker_root_config(track))?
            .iter()
            .filter(|request| request.path.ends_with(".php"))
            .map(|request| Ok((request.status, serde_json::from_str(&request.body)?)))
            .collect()
    };

    // A new Project, a new hostname and a new document root take nothing off the worker.
    projects.link("late", "late.test", Some("8.4"), config)?;
    projects.rename(&sibling, "renamed.test")?;
    write_fixture(&nested.path.join("web/index.php"), "<?php\n")?;
    write_fixture(&nested.config_path, "php: '8.4'\nroot: web\n")?;
    gateway.reconcile().await?;
    assert_eq!(calls("8.4")?, []);

    projects.database.unlink_project(&app.id)?;
    gateway.reconcile().await?;
    let mut expected = vec![(
        200,
        json!([{"folder": folder(&app), "keep": [folder(&nested)]}]),
    )];
    assert_eq!(calls("8.4")?, expected);

    // The worker's answer never fails the pass, and no later pass repeats the call.
    let worker_pid = gateway.worker_pid("8.4")?;
    pv_fake::write_gateway_control(&worker_config, json!({"php_status": 500}))?;
    write_fixture(&nested.config_path, "php: '8.5'\nroot: web\n")?;
    projects
        .database
        .replace_project_php_runtime(&nested.id, &php_runtime_input("8.5", &[]))?;
    gateway.reconcile_project(&nested.id).await?;
    gateway.reconcile().await?;
    expected.push((500, json!([{"folder": folder(&nested), "keep": []}])));
    assert_eq!(calls("8.4")?, expected);

    pv_fake::write_gateway_control(&worker_config, json!({"php_hangs": true}))?;
    projects.database.unlink_project(&sibling.id)?;
    expected.push((200, json!([{"folder": folder(&sibling), "keep": []}])));
    let clock = clock::install_fake_for_test();
    tokio::try_join!(async { Ok(gateway.reconcile().await?) }, async {
        wait_until(Duration::from_secs(5), async || {
            Ok(calls("8.4")? == expected)
        })
        .await?;
        Ok::<_, Error>(clock.advance_when_waiting(&FORGET_PROJECTS_TIMEOUT).await?)
    })?;
    assert_eq!(calls("8.5")?, []);
    // The worker serves PV's own script only during a call, even one that got no answer.
    let scripts = paths.worker_scripts();
    let markers = files_in(&paths.served())?;
    assert!(
        !markers
            .iter()
            .any(|marker| marker.as_str().contains(scripts.as_str())),
        "{markers:?}"
    );
    assert_eq!(gateway.worker_pid("8.4")?, worker_pid);
    assert_eq!(gateway.worker_load_count("8.4")?, 0);
    gateway.guard.cleanup().await
}

#[tokio::test]
async fn hostname_takeover_retires_an_invalid_projects_saved_route() -> Result<()> {
    for peer_track in ["8.4", "8.5"] {
        let (mut projects, paths, mut gateway) = TestGateway::home()?;
        let parent_config = "php: 8.4\nroot: public\n";
        let parent = projects.link("parent", "old.test", Some("8.4"), parent_config)?;
        let peer = projects.link(
            "peer",
            "peer.test",
            Some(peer_track),
            &format!("php: {peer_track}\nroot: public\n"),
        )?;
        let other = projects.link("other", "other.test", Some("8.4"), parent_config)?;
        let parent_worker = projects.install_route_worker("8.4")?;
        let peer_worker = if peer_track == "8.4" {
            parent_worker
        } else {
            projects.install_route_worker(peer_track)?
        };
        gateway.reconcile().await?;

        let assert_routes = |parent_name, peer_name, other_name| {
            gateway.assert_route(&parent, parent_worker, parent_name)?;
            gateway.assert_route(&peer, peer_worker, Some(peer_name))?;
            gateway.assert_route(&other, parent_worker, Some(other_name))
        };

        let validation_error = if peer_track == "8.4" {
            write_fixture(&parent.config_path, "php: [\n")?;
            project_config_error(&parent.path)?
        } else {
            write_malformed_project_env(&parent.path)?
        };
        projects.rename(&peer, "child.old.test")?;
        gateway.reconcile().await?;
        assert_routes(Some("old.test"), "child.old.test", "other.test")?;
        projects.assert_error(&parent.id, &validation_error)?;

        projects.rename(&parent, "new.test")?;
        projects.rename(&peer, "old.test")?;
        projects.rename(&other, "next.test")?;
        gateway.reconcile().await?;
        assert_routes(None, "old.test", "next.test")?;
        projects.assert_error(&parent.id, &validation_error)?;

        fs::remove_file_if_exists(&parent.path.join(".env"))?;
        write_fixture(&parent.config_path, parent_config)?;
        gateway.reconcile().await?;
        assert_routes(Some("new.test"), "old.test", "next.test")?;

        let load_history = || {
            [
                paths.gateway_root_config(),
                paths.worker_root_config("8.4"),
                paths.worker_root_config(peer_track),
            ]
            .iter()
            .map(|root| recorded_loads(root))
            .collect::<Result<Vec<_>>>()
        };
        let loads = load_history()?;
        gateway.reconcile().await?;
        assert_eq!(load_history()?, loads);

        // Retire a stale route even when no Project claims the released hostname.
        projects.rename(&parent, "unclaimed.test")?;
        write_fixture(&parent.config_path, "php: [\n")?;
        let validation_error = project_config_error(&parent.path)?;
        gateway.reconcile().await?;
        assert_routes(None, "old.test", "next.test")?;
        projects.assert_error(&parent.id, &validation_error)?;

        gateway.guard.cleanup().await?;
    }

    Ok(())
}

#[tokio::test]
async fn hostname_takeover_recovers_after_gateway_rejection() -> Result<()> {
    let disabled = "serve: false\nphp: 8.4\n";
    for (targeted, config_change, malformed_env) in [
        (true, None, false),
        (false, None, false),
        (false, Some("php: [\n"), false),
        (false, Some(disabled), true),
        (false, Some(disabled), false),
    ] {
        let (mut projects, _, mut gateway) = TestGateway::home()?;
        let config = "php: 8.4\nroot: public\n";
        let pending_disable = config_change == Some(disabled);
        let previous_gateway_hostname = (!pending_disable).then_some("old.test");
        let previous_peer = previous_gateway_hostname
            .map(|hostname| projects.link("peer", hostname, Some("8.4"), config))
            .transpose()?;
        let claimant = projects.link("claimant", "claimant.test", Some("8.4"), config)?;
        let worker = projects.install_route_worker("8.4")?;

        gateway.reconcile().await?;
        let peer = if let Some(peer) = previous_peer {
            projects.rename(&peer, "pending.test")?
        } else {
            projects.link("peer", "pending.test", Some("8.4"), config)?
        };
        let reconcile = || async {
            if targeted {
                gateway.reconcile_project(&claimant.id).await
            } else {
                gateway.reconcile().await.map(drop)
            }
        };
        // The peer is linked under a new hostname before its first Gateway load, or
        // still owns its old site. Either case requires applying more than the claimant.
        gateway
            .reject_load(gateway.reconcile_promoted_project(&claimant.id))
            .await?;
        gateway.assert_route(&peer, worker, previous_gateway_hostname)?;

        projects.rename(&peer, "old.test")?;
        projects.rename(&claimant, "pending.test")?;
        let validation_error = if let Some(config_change) = config_change {
            write_fixture(&peer.config_path, config_change)?;
            let validation_error = if malformed_env {
                Some(write_malformed_project_env(&peer.path)?)
            } else if !pending_disable {
                Some(project_config_error(&peer.path)?)
            } else {
                None
            };
            gateway.reject_load(reconcile()).await?;
            gateway.assert_route(&peer, worker, previous_gateway_hostname)?;
            gateway.assert_route(&claimant, worker, Some("claimant.test"))?;
            if let Some(validation_error) = validation_error.as_deref() {
                projects.assert_error(&peer.id, validation_error)?;
            }
            validation_error
        } else {
            None
        };

        reconcile().await?;
        gateway.assert_route(&claimant, worker, Some("pending.test"))?;
        gateway.assert_route(&peer, worker, previous_gateway_hostname)?;
        if let Some(validation_error) = validation_error {
            projects.assert_error(&peer.id, &validation_error)?;
        }

        gateway.guard.cleanup().await?;
    }

    Ok(())
}

#[tokio::test]
async fn invalid_proxy_projects_keep_only_an_owned_saved_hostname() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let port = pv_fake::port()?;
    let project = projects.link("proxy", "proxy.test", None, &format!("proxy: {port}\n"))?;
    let project_id = &project.id;
    projects
        .database
        .finalize_project_reconciliation(ProjectReconciliationStateInput {
            proxy_port: Some(port),
            ..rendered_project(&project, ProjectMode::Served)
        })?;
    gateway.reconcile().await?;
    let fragment_path = paths
        .gateway_projects_config_dir()
        .join(format!("{project_id}.Caddyfile"));
    let original = fs::read_to_string(&fragment_path)?;
    assert_eq!(original.lines().next(), Some("proxy.test {"));

    write_fixture(&project.config_path, "proxy: 0\n")?;
    let validation_error = project_config_error(&project.path)?;
    gateway.reconcile().await?;
    assert_eq!(fs::read_to_string(&fragment_path)?, original);
    projects.assert_error(project_id, &validation_error)?;

    projects.rename(&project, "new-proxy.test")?;
    gateway.reconcile().await?;
    assert!(!fragment_path.exists());
    projects.assert_error(project_id, &validation_error)?;

    write_fixture(&project.config_path, &format!("proxy: {port}\n"))?;
    gateway.reconcile().await?;
    assert_eq!(
        fs::read_to_string(&fragment_path)?.lines().next(),
        Some("new-proxy.test {")
    );
    write_fixture(
        &project.config_path,
        &format!("serve: false\nproxy: {port}\n"),
    )?;
    let validation_error = write_malformed_project_env(&project.path)?;
    projects.rename(&project, "pending-proxy.test")?;
    for _ in 0..2 {
        gateway.reconcile().await?;
        assert!(!fragment_path.exists());
    }
    projects.assert_error(project_id, &validation_error)?;

    gateway.guard.cleanup().await
}

#[tokio::test]
async fn hostname_takeover_recovery_does_not_restart_a_retired_gateway_site() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let config = "php: 8.4\nroot: public\n";
    let previous = projects.link("previous", "old.test", Some("8.4"), config)?;
    let peer = projects.link("peer", "peer.test", Some("8.4"), config)?;
    let worker = projects.install_route_worker("8.4")?;
    let missing_worker = pv_fake::port()?;

    projects
        .database
        .assign_port(PortRequest::php_worker("8.5", missing_worker), |_| true)?;
    gateway.reconcile().await?;
    let gateway_pid = gateway.pid()?;
    gateway.assert_route(&previous, worker, Some("old.test"))?;

    stop_recorded_runtime_preserving_files(&paths, &paths.gateway_runtime_metadata()).await?;
    let replacement = pv_fake::seed_local_ca(&paths)?;
    projects.rename(&previous, "renamed.test")?;
    write_fixture(&previous.config_path, "php: [\n")?;
    let validation_error = project_config_error(&previous.path)?;
    let peer_error = write_malformed_project_env(&peer.path)?;
    let claimant = projects.link("claimant", "old.test", Some("8.5"), "php: 8.5\n")?;
    let failure = gateway.reconcile().await;
    assert_matches!(failure, Err(DaemonError::UnexpectedProtocolResponse { .. }));
    let restarted_pid = gateway.pid()?;
    assert_ne!(gateway_pid, restarted_pid);
    assert!(process_is_alive(restarted_pid)?);
    assert_eq!(
        runtime_metadata(&paths.gateway_runtime_metadata())?["config_fingerprint"],
        replacement.metadata.fingerprint
    );

    let check_routes = |projects: &TestProjects, hostname| -> Result<()> {
        gateway.assert_route(&previous, worker, None)?;
        gateway.assert_route(&claimant, missing_worker, hostname)?;
        gateway.assert_route(&peer, worker, Some("peer.test"))?;
        projects.assert_error(&previous.id, &validation_error)?;
        projects.assert_error(&peer.id, &peer_error)?;
        Ok(())
    };
    check_routes(&projects, None)?;

    projects.install_worker("8.5", "fake-frankenphp-8.5-pv1")?;
    gateway.reconcile().await?;
    check_routes(&projects, Some("old.test"))?;
    gateway.guard.cleanup().await
}

fn write_malformed_project_env(root: &Utf8Path) -> Result<String> {
    write_fixture(&root.join(".env"), "# >>> PV MANAGED\n")?;
    Ok(DaemonError::from(ConfigError::MalformedManagedEnvBlock {
        reason: "start marker without end marker",
    })
    .to_string())
}

fn project_config_error(root: &Utf8Path) -> Result<String> {
    let error = ProjectConfigFile::read_from_root(root)
        .err()
        .context("expected invalid config")?;
    Ok(DaemonError::from(error).to_string())
}

#[tokio::test]
async fn worker_reconciliation_keeps_accepted_config_and_replaces_unready_worker() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    projects.seed_php_project(Some("8.4"))?;
    let new_worker_port = pv_fake::port()?;
    gateway.reconcile().await?;
    let first_worker_pid = gateway.worker_pid("8.4")?;
    let worker_config = paths.worker_root_config("8.4");
    let previous_config = fs::read_to_string(&worker_config)?;

    projects.database.release_port(PortOwner::PhpWorker {
        php_runtime_key: "8.4".to_owned(),
    })?;
    projects
        .database
        .assign_port(PortRequest::php_worker("8.4", new_worker_port), |_port| {
            true
        })?;
    // The fake accepts the load without applying it, so the new port never opens.
    pv_fake::write_gateway_control(&worker_config, json!({"apply_load": [false]}))?;

    let result = reconcile_past(&RUNTIME_RELOAD_READINESS_TIMEOUT, gateway.reconcile()).await?;
    let unready_worker_pid = gateway.worker_pid("8.4")?;
    let desired_config = fs::read_to_string(&worker_config)?;
    let loads = recorded_loads(&worker_config)?;
    let pending_metadata = runtime_metadata(&paths.worker_runtime_metadata("8.4"))?;

    let retry = gateway.reconcile().await;
    let replacement_worker_pid = gateway.worker_pid("8.4")?;
    let replacement_metadata = runtime_metadata(&paths.worker_runtime_metadata("8.4"))?;
    let first_worker_exit = wait_for_process_exit(first_worker_pid).await;

    assert_matches!(&result, Err(DaemonError::ReadinessTimedOut { .. }));
    assert_eq!(unready_worker_pid, first_worker_pid);
    assert_ne!(desired_config, previous_config);
    assert_eq!(loads.len(), 1);
    assert_eq!(pending_metadata["replacement_required"], true);
    assert!(pending_metadata["applied_config_fingerprint"].is_null());
    // The next pass replaces the worker instead of loading it again.
    assert_eq!(retry?, GATEWAY_RECONCILIATION_SUMMARY);
    assert_eq!(recorded_loads(&worker_config)?, loads);
    first_worker_exit?;
    assert_ne!(replacement_worker_pid, first_worker_pid);
    assert_ne!(replacement_metadata["replacement_required"], true);
    assert_eq!(
        replacement_metadata["applied_config_fingerprint"],
        pending_metadata["desired_config_fingerprint"]
    );
    assert_eq!(fs::read_to_string(&worker_config)?, desired_config);

    gateway.guard.cleanup().await
}

#[test]
fn runtime_plan_groups_linked_projects_by_php_track() -> Result<()> {
    let (tempdir, paths, mut database) = test_database()?;
    let acme = create_project(tempdir.path(), "acme", "php: '8.4'\nroot: public\n")?;
    let other = create_project(tempdir.path(), "other/api", "php: '8.3'\nroot: public\n")?;

    // Both the PHP track and the document root must come from the canonical checkout.
    let stale = tempdir.path().join("stale-config-location/pv.yml");
    write_fixture(&stale, "php: '8.3'\nroot: other-public\n")?;
    database.link_project(LinkProjectInput {
        original_path: tempdir.path().join("typed-project-path"),
        config_path: stale,
        ..project_input(&acme, "acme.test", None)
    })?;
    database.link_project(project_input(&other, "other.test", None))?;
    seed_worker_port(&mut database, "8.4")?;
    seed_worker_port(&mut database, "8.3")?;

    assert_runtime_plan_snapshot(
        "runtime_plan_groups_linked_projects_by_php_track",
        build_runtime_plan(&paths)?,
    );
    Ok(())
}

#[test]
fn runtime_plan_keeps_a_served_project_until_its_resource_only_transition_commits() -> Result<()> {
    let (tempdir, paths, mut database) = test_database()?;
    let disabled = "serve: false\nphp: '8.4'\n";
    let root = create_project(tempdir.path(), "served", "php: '8.4'\n")?;
    let resource_only = create_project(tempdir.path(), "resource-only", disabled)?;
    let served = database
        .link_project(project_input(&root, "served.test", Some("8.4")))?
        .project;
    database.link_project(resource_only_input(&resource_only, Some("8.4")))?;
    seed_worker_port(&mut database, "8.4")?;

    for pending in [false, true] {
        if pending {
            write_fixture(&served.config_path, disabled)?;
        }
        let plan = build_runtime_plan(&paths)?;
        assert_eq!(plan.workers.len(), 1);
        let worker = &plan.workers["8.4"];
        let [project] = worker.projects.as_slice() else {
            bail!("only the served project belongs in the plan: {plan:#?}");
        };
        assert_eq!(project.id, served.id);
        assert_eq!(project.primary_hostname, "served.test");
        assert_eq!(project.render_config, !pending);
    }
    Ok(())
}

#[test]
fn runtime_plan_holds_a_discovered_worktree_until_its_first_reconciliation() -> Result<()> {
    let (tempdir, paths, mut database) = test_database()?;
    let config = "php: '8.4'\n";
    let root = create_project(tempdir.path(), "acme", config)?;
    let checkout = create_project(tempdir.path(), "worktrees/feat", config)?;
    // The source selects PHP from config. Only the worktree will have a recorded track.
    let source = database
        .link_project(project_input(&root, "acme.test", None))?
        .project;
    seed_worker_port(&mut database, "8.4")?;
    let before = build_runtime_plan(&paths)?;
    assert!(!source.is_held());
    assert_eq!(before.workers["8.4"].projects[0].id, source.id);

    let input = worktree_input(&source, "w1", &checkout, ProjectMode::Served);
    let worktree = database.link_discovered_project(input)?;
    assert_eq!(build_runtime_plan(&paths)?, before);

    let apply = ProjectReconciliationStateInput {
        php_runtime: Some(php_runtime_input("8.4", &[])),
        ..rendered_project(&worktree, ProjectMode::Served)
    };
    // A terminal relink during this apply records the track without releasing the worktree.
    let hostname = "renamed.test";
    let mut relink = relink_input(&worktree, Some(hostname), Some("8.4"));
    relink.original_path = tempdir.path().join("worktree-alias");
    database.link_project(relink)?;
    let worktree = database.require_project(&worktree.id)?;
    assert_eq!(worktree.php_runtime.track.as_deref(), Some("8.4"));
    assert!(worktree.is_held());
    assert!(!database.php_runtime_is_demanded("8.4")?);
    assert_eq!(build_runtime_plan(&paths)?, before);

    for _ in 0..2 {
        let (applied, setup_job) = database.finalize_project_reconciliation(apply.clone())?;
        assert_eq!(applied.original_path, worktree.original_path);
        assert!(setup_job.is_none());
        assert!(!applied.is_held());
        assert!(database.php_runtime_is_demanded("8.4")?);
        let plan = build_runtime_plan(&paths)?;
        assert_eq!(plan.workers.len(), 1);
        let projects = &plan.workers["8.4"].projects;
        assert_eq!(projects.len(), 2);
        assert_eq!(
            projects
                .iter()
                .map(|project| (&project.id, project.primary_hostname.as_str()))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([(&source.id, "acme.test"), (&worktree.id, hostname)])
        );
    }
    Ok(())
}

#[tokio::test]
async fn gateway_runtime_plan_groups_projects_by_php_track_and_extensions() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    for (name, extensions) in [
        ("acme", "redis"),
        ("api", "xdebug, redis, imagick"),
        ("sql", "redis, pdo_sqlsrv"),
    ] {
        projects.link_with_extensions(name, "8.4", extensions)?;
    }
    seed_worker_port(&mut projects.database, "8.4+redis")?;
    seed_worker_port(&mut projects.database, "8.4+redis+xdebug")?;
    seed_php_cli(&paths, "8.4", &["redis", "xdebug", "pdo_sqlsrv"])?;
    let release = projects.directory.path().join("frankenphp-release");
    seed_frankenphp(&paths, "8.4", &release, &["redis", "xdebug", "imagick"])?;

    gateway.reconcile().await?;

    let plan = build_runtime_plan(&paths)?;
    let workers = plan
        .workers
        .values()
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
    let spec = worker_process_spec(&paths, &plan.workers["8.4+redis"], &release)?;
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

    gateway.guard.cleanup().await
}

#[test]
fn runtime_plan_resolves_cached_php_default_and_document_roots() -> Result<()> {
    let (tempdir, paths, mut database) = test_database()?;
    let php = catalog_resource("php", "8.4", &[("8.3", "8.3.21-pv1"), ("8.4", "8.4.8-pv1")]);
    write_fixture(
        &paths.downloads().join("manifest.json"),
        &manifest_with_resources(&[php]),
    )?;

    let latest = create_project(
        tempdir.path(),
        "latest-project",
        "php: latest\nroot: public\n",
    )?;
    database.link_project(project_input(&latest, "latest.test", None))?;
    // PV checks `app/web`, because `..` leaves the folder the link points to. Removing `link/..` by
    // name would serve `web`, which leads out of the Project.
    let linked = create_project(tempdir.path(), "linked-project", "root: link/../web\n")?;
    for directory in ["app/current", "app/web"] {
        fs::ensure_user_dir(&linked.join(directory))?;
    }
    fs::symlink_file(Utf8Path::new("app/current"), &linked.join("link"))?;
    fs::symlink_file(tempdir.path(), &linked.join("web"))?;
    database.link_project(project_input(&linked, "linked.test", None))?;
    for (name, hostname, index) in [
        ("configless-project", "configless.test", "public/index.php"),
        ("configless-static-project", "static.test", "index.php"),
    ] {
        let root = tempdir.path().join(name);
        write_fixture(&root.join(index), "<?php\n")?;
        database.link_project(project_input(&root, hostname, None))?;
    }
    seed_worker_port(&mut database, "8.4")?;
    assert_runtime_plan_snapshot(
        "runtime_plan_resolves_cached_php_default_and_document_roots",
        build_runtime_plan(&paths)?,
    );
    Ok(())
}

#[tokio::test]
async fn frankenphp_config_validation_reports_process_failures() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let spec = worker_process_spec(&paths, &php_worker_plan("8.4"), tempdir.path())?;
    write_failing_validator(&spec.command)?;
    write_fixture(&spec.config_path, "invalid config\n")?;
    assert_matches!(
        validate_config(&paths, &spec, &spec.config_path).await,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason.contains("stdout=validator stdout") && reason.contains("stderr=validator stderr")
    );

    Ok(())
}

#[test]
fn caddy_cli_command_and_process_specs_are_stable() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    pv_fake::seed_local_ca(&paths)?;
    let gateway = gateway_process_spec(&paths, &tempdir.path().join("caddy"))?;
    let worker = worker_process_spec(&paths, &php_worker_plan("8.4"), tempdir.path())?;
    // ProcessSpec redacts values. The validation test below observes both XDG and PHP paths.
    assert_eq!(
        gateway.private_environment["PV_GATEWAY_LISTENERS"],
        "fd:3,4"
    );
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.path().as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.add_filter(r"[a-f0-9]{64}", "<fingerprint>");
    let snapshot = (gateway, worker);
    settings.bind(|| assert_debug_snapshot!(snapshot));
    Ok(())
}

#[test]
fn validation_uses_private_xdg_and_php_environment() -> Result<()> {
    crate::run_with_parent_php_ini_env("gateway_reconciliation::validation_environment_inner")
}

#[tokio::test]
#[ignore]
async fn validation_environment_inner() -> Result<()> {
    let root = Utf8Path::new(".");
    let validator = root.join("bin/frankenphp");
    let config_path = root.join("Caddyfile");
    write_fixture(
        &validator,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$@" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "${PHPRC-}" "${PHP_INI_SCAN_DIR-}" > observed
"#,
    )?;
    set_mode(&validator, 0o700)?;
    write_fixture(&config_path, "{}\n")?;

    let paths = PvPaths::for_home(root.join("home"));
    let php = paths.resources().join("php/8.4/etc");
    let scan_dir = php.join("conf.d");
    pv_fake::seed_local_ca(&paths)?;
    let observed = root.join("observed");
    for (spec, phprc, ini_scan_dir) in [
        (gateway_process_spec(&paths, &validator)?, "", ""),
        (
            worker_process_spec(&paths, &php_worker_plan("8.4"), root)?,
            php.as_str(),
            scan_dir.as_str(),
        ),
    ] {
        validate_config(&paths, &spec, &config_path).await?;
        assert_eq!(
            fs::read_to_string(&observed)?.lines().collect::<Vec<_>>(),
            [
                "validate",
                "--config",
                config_path.as_str(),
                "--adapter",
                "caddyfile",
                paths.config().as_str(),
                paths.certificates().as_str(),
                phprc,
                ini_scan_dir
            ],
        );
        fs::remove_file(&observed)?;
    }
    Ok(())
}

fn create_project(root: &Utf8Path, name: &str, config: &str) -> Result<Utf8PathBuf> {
    let project = root.join(name);
    write_fixture(&project.join("public/index.php"), "<?php\n")?;
    write_fixture(&project.join("pv.yml"), config)?;
    Ok(project)
}

fn php_worker_plan(runtime_key: &str) -> daemon::gateway::PhpWorkerRuntimePlan {
    daemon::gateway::PhpWorkerRuntimePlan {
        php_track: "8.4".to_owned(),
        runtime_key: runtime_key.to_owned(),
        port: *RUNTIME_PORTS.start(),
        projects: Vec::new(),
    }
}

/// Every worker config names its port, so this gives the worker a new config.
fn move_worker_port(database: &mut Database, runtime_key: &str) -> Result<u16> {
    let port = pv_fake::port()?;
    database.release_port(PortOwner::PhpWorker {
        php_runtime_key: runtime_key.to_owned(),
    })?;
    database.assign_port(PortRequest::php_worker(runtime_key, port), |_| true)?;
    Ok(port)
}

fn files_in(directory: &Utf8Path) -> Result<BTreeSet<Utf8PathBuf>> {
    let mut files = BTreeSet::new();
    for path in fs::read_dir_paths(directory)? {
        if fs::path_is_directory(&path)? {
            files.extend(files_in(&path)?);
        } else {
            files.insert(path);
        }
    }
    Ok(files)
}

fn write_failing_validator(path: &Utf8Path) -> Result<()> {
    write_fixture(
        path,
        "#!/bin/sh\necho validator stdout\necho validator stderr >&2\nexit 42\n",
    )?;
    set_mode(path, 0o700)?;

    Ok(())
}

fn recorded_loads(config_path: &Utf8Path) -> Result<Vec<GatewayRequest>> {
    Ok(gateway_requests(config_path)?
        .into_iter()
        .filter(|request| request.method == "POST" && request.path == "/load")
        .collect())
}

fn fake_validator_spawns(config_path: &Utf8Path) -> Result<usize> {
    let path = config_path.with_file_name("fake-validator-spawns.log");
    Ok(fs::read_optional_to_string(&path)?
        .unwrap_or_default()
        .lines()
        .count())
}

fn fake_admin_current_bytes(config_path: &Utf8Path) -> Result<Vec<u8>> {
    let path = config_path.with_file_name("fake-admin-current.bin");
    Ok(fs_err::read(path)?)
}

async fn wait_for_existing_path_count(paths: &[Utf8PathBuf], expected: usize) -> Result<()> {
    wait_until(Duration::from_secs(10), async || {
        Ok(paths.iter().filter(|path| path.exists()).count() == expected)
    })
    .await
    .with_context(|| format!("expected {expected} readiness probes"))
}

async fn stop_recorded_runtime_preserving_files(
    paths: &PvPaths,
    metadata_path: &Utf8Path,
) -> Result<()> {
    let runtime = supervisor::adopt_recorded(paths, metadata_path)?
        .ok_or_else(|| anyhow::anyhow!("runtime at {metadata_path} was not adoptable"))?;
    runtime.stop(Duration::from_secs(1)).await?;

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

#[tokio::test]
async fn targeted_inspection_promotes_only_recoverable_uncertainty() -> Result<()> {
    let (mut projects, _, mut gateway) = TestGateway::home()?;
    let (project, _) = projects.seed_php_project(Some("8.4"))?;
    // An unprovable active Gateway requires a System pass.
    assert_eq!(
        gateway.reconcile_promoted_project(&project.id).await?,
        GATEWAY_RECONCILIATION_SUMMARY
    );
    let pid = gateway.pid()?;
    let loads = (gateway.load_count()?, gateway.worker_load_count("8.4")?);

    // Invalid and deleted projects keep their typed errors without reloading.
    write_fixture(&project.config_path, "php: [\n")?;
    let invalid = gateway.reconcile_project(&project.id).await;
    assert_matches!(invalid, Err(DaemonError::Config(_)));
    assert_eq!(
        (gateway.load_count()?, gateway.worker_load_count("8.4")?),
        loads
    );

    projects.database.unlink_project(&project.id)?;
    assert_matches!(
        gateway.reconcile_project(&project.id).await,
        Err(DaemonError::State(StateError::ProjectNotFound { .. }))
    );
    assert_eq!(
        (gateway.load_count()?, gateway.worker_load_count("8.4")?),
        loads
    );
    assert_eq!(gateway.pid()?, pid);
    gateway.guard.cleanup().await
}

#[tokio::test]
async fn targeted_reconciliation_reports_alive_unready_worker() -> Result<()> {
    let (mut projects, paths, mut gateway) = TestGateway::home()?;
    let (project, worker_port) = projects.seed_php_project(Some("8.4"))?;
    let frankenphp_release = projects.directory.path().join("fake-frankenphp-pv1");
    gateway.reconcile().await?;
    let plan = build_runtime_plan(&paths)?;
    let worker = &plan.workers["8.4"];
    let spec = worker_process_spec(&paths, worker, &frankenphp_release)?;
    let original_pid = gateway.worker_pid("8.4")?;
    pv_fake::write_gateway_control(
        &paths.worker_root_config("8.4"),
        json!({"stop_service": true}),
    )?;
    wait_until(Duration::from_secs(5), async || {
        Ok(TcpStream::connect(("127.0.0.1", worker_port))
            .await
            .is_err())
    })
    .await
    .context("worker listener stayed up")?;
    assert!(supervisor::verify_ownership(&paths, &spec)?.is_some());
    let result = reconcile_past(
        &RUNTIME_RELOAD_READINESS_TIMEOUT,
        gateway.reconcile_project(&project.id),
    )
    .await?;
    let still_owned = supervisor::verify_ownership(&paths, &spec)?.is_some();
    let still_unready = TcpStream::connect(("127.0.0.1", worker_port))
        .await
        .is_err();
    let final_pid = gateway.worker_pid("8.4")?;
    let worker_status = projects.status(RuntimeSubject::php_worker("8.4"))?;
    assert_matches!(&result, Err(DaemonError::ReadinessTimedOut { .. }));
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
    gateway.guard.cleanup().await
}
