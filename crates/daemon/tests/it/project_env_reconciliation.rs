use pv_fs::{file_mode, set_mode};
use std::future::Future;
use std::time::Duration;

use crate::catalog_resource;
use crate::daemon_fixture::{
    JOB_STATUS_WAIT_TIMEOUT, job_request, request_lines, seed_foundation_caddy, shutdown_after,
    start_daemon, wait_for_health_scan, wait_for_jobs, wait_for_scope, with_daemon,
};
use crate::host::{
    install_postgres_fakes, link_named_project, link_project, poll_until, read_dotenv,
    read_optional_dotenv, timestamp_settings, write_project_certificate, write_project_config,
};
use anyhow::{Context, Result};
use camino::Utf8Path;
use camino_tempfile::Utf8TempDir;
use config::ProjectConfigFile;
use insta::{Settings, assert_debug_snapshot, assert_snapshot};
use platform::ProjectCertificate;
use platform::clock;
use pv_fake::{FakeSettings, Persona, write_fixture};
use resources::testing::{manifest_with_resources, write_php_extensions};
use serde_json::Value;
use state::fs::{read_dir_paths, read_to_string};
use state::testing::{env_context, project_input, relink_input, resource_only_input, test_home};
use state::{
    Database, JobRecord, JobStatus, LinkProjectInput, PortRequest, ProjectEnvObservedStatus,
    ProjectMode, ProjectRecord, PvPaths, ResourceTrack, StateError,
};

const POSTGRES_ALLOCATION: &str = r#"postgres:
  version: "8.0"
  allocations:
    app-db:
      env:
        DB_DATABASE: "${database}"
"#;

const POSTGRES_HOST: &str = r#"postgres:
  version: "8.0"
  env:
    DB_HOST: "${host}"
"#;

#[tokio::test]
async fn proxy_project_persists_last_valid_port_and_releases_it_when_disabled() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let port = pv_fake::port()?;
    let valid_config = format!("proxy: {port}\nenv:\n  APP_URL: \"${{url}}\"\n");
    let project = link_project(
        &paths,
        &tempdir.path().join("app"),
        "api.laravel.test",
        &valid_config,
    )?;
    run_project_reconciliation(&paths, &project).await?;
    let mut database = Database::open(&paths)?;
    let applied = || database.require_project(&project.id);
    let initial = applied()?;
    assert_eq!(initial.proxy_port, Some(port));
    assert_eq!(initial.php_runtime.track, None);
    assert_eq!(
        read_optional_dotenv(&project)?.as_deref(),
        Some("# >>> PV MANAGED\nAPP_URL=https://api.laravel.test\n# <<< PV MANAGED\n")
    );

    write_project_config(&project, "proxy: 0\n")?;
    run_project_reconciliation(&paths, &project).await?;
    assert_eq!(applied()?.proxy_port, Some(port));
    assert_eq!(
        database
            .project_env_observed_state(&project.id)?
            .context("missing env status")?
            .status,
        ProjectEnvObservedStatus::Failed
    );

    let sibling = link_named_project(&paths, tempdir.path(), "sibling", &valid_config)?;
    run_project_reconciliation(&paths, &sibling).await?;
    assert!(matches!(
        database.validate_project_proxy_port(&sibling.id, port),
        Err(StateError::ProjectProxyPortCollision { port: used, .. }) if used == port
    ));
    assert_eq!(database.require_project(&sibling.id)?.proxy_port, None);

    write_project_config(&project, &format!("serve: false\n{valid_config}"))?;
    run_project_reconciliation(&paths, &project).await?;
    let disabled = applied()?;
    assert_eq!(disabled.mode, ProjectMode::ResourceOnly);
    assert_eq!(disabled.proxy_port, None);
    run_project_reconciliation(&paths, &sibling).await?;
    assert_eq!(
        database.require_project(&sibling.id)?.proxy_port,
        Some(port)
    );

    let request = PortRequest::php_worker("8.4", port);
    assert!(matches!(
        database.assign_port(request, |_| true),
        Err(StateError::NoAvailablePort { .. })
    ));
    assert!(matches!(
        database.validate_project_proxy_port(&sibling.id, 80),
        Err(StateError::ProjectProxyPortReserved { port: 80, .. })
    ));

    Ok(())
}

#[tokio::test]
async fn resource_only_project_uses_custom_env_file_and_no_php_worker() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let project_path = tempdir.path().join("Resource Project");
    state::fs::ensure_user_dir(&project_path.join("config"))?;
    let project = link_resource_only_project(
        &paths,
        &project_path,
        r#"serve: false
env_file: config/development.env
php: "8.4"
env:
  APP_NAME: resource-project
  APP_URL: "${url}"
postgres:
  version: "8.0"
  env:
    RESOURCE_URL: "${url}"
  allocations:
    app-db:
      env:
        DATABASE_URL: "${url}"
"#,
    )?;
    seed_postgres_context(&paths, &project)?;
    {
        let mut database = Database::open(&paths)?;
        database.reconcile_allocation_env(
            &database.resource_allocations(&project.id, "postgres")?[0],
            &env_context(&[
                ("database", "acme_test_app_db"),
                (
                    "url",
                    "postgres://root:secret@127.0.0.1:3306/acme_test_app_db",
                ),
            ]),
        )?;
    }

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let reconciled = database.require_project(&project.id)?;
    let runtime_plan = daemon::gateway::build_runtime_plan(&paths)?;
    let custom_env = read_to_string(&project.path.join("config/development.env"))?;

    assert!(runtime_plan.workers.is_empty());
    assert!(!state::fs::path_entry_exists(&project.path.join(".env"))?);
    assert!(!state::fs::path_entry_exists(
        &paths.project_tls_certificate(&project.id)
    )?);
    assert_eq!(
        custom_env,
        "# >>> PV MANAGED\nAPP_NAME=resource-project\nDATABASE_URL=postgres://root:secret@127.0.0.1:3306/acme_test_app_db\nRESOURCE_URL=postgres://root:secret@127.0.0.1:3306\n# <<< PV MANAGED\n"
    );

    let _settings = project_settings(&project).bind_to_scope();
    assert_debug_snapshot!((
        lines,
        reconciled,
        database.project_env_observed_state(&project.id)?,
    ));
    Ok(())
}

#[tokio::test]
async fn failed_mode_transition_after_preflight_preserves_the_previous_mode() -> Result<()> {
    for (mode, previous_hostname) in [
        (ProjectMode::Served, Some("acme.test")),
        (ProjectMode::ResourceOnly, None),
    ] {
        let (tempdir, paths) = test_home()?;
        let path = tempdir.path().join("project");
        let (project, next) = match previous_hostname {
            Some(hostname) => (
                link_project(&paths, &path, hostname, "")?,
                format!("serve: false\n{POSTGRES_ALLOCATION}"),
            ),
            None => (
                link_resource_only_project(&paths, &path, "serve: false\n")?,
                POSTGRES_ALLOCATION.to_owned(),
            ),
        };
        write_project_config(&project, &next)?;
        let lines = run_project_reconciliation(&paths, &project).await?;
        let database = Database::open(&paths)?;
        let reconciled = database.require_project(&project.id)?;
        assert!(!lines.is_empty());
        assert_eq!(latest_job(&database, &project)?.status, JobStatus::Failed);
        assert_eq!(reconciled.mode, mode);
        assert_eq!(reconciled.primary_hostname.as_deref(), previous_hostname);
    }

    Ok(())
}

#[tokio::test]
async fn failed_transition_after_php_resolution_preserves_served_runtime() -> Result<()> {
    let (_tempdir, paths, project) = linked_project("php: \"8.4\"\n")?;
    run_project_reconciliation(&paths, &project).await?;
    let locked_directory = project.path.join("locked");
    state::fs::ensure_user_dir(&locked_directory)?;
    set_mode(&locked_directory, 0o500)?;
    write_project_config(
        &project,
        r#"serve: false
php: "8.3"
env_file: locked/.env
env:
  APP_NAME: acme
"#,
    )?;

    let result = run_project_reconciliation(&paths, &project).await;
    set_mode(&locked_directory, 0o700)?;
    assert!(!result?.is_empty());
    let database = Database::open(&paths)?;
    let reconciled = database.require_project(&project.id)?;
    assert_eq!(latest_job(&database, &project)?.status, JobStatus::Failed);
    assert_eq!(reconciled.mode, ProjectMode::Served);
    assert_eq!(reconciled.php_runtime.track.as_deref(), Some("8.4"));

    Ok(())
}

#[tokio::test]
async fn root_only_env_rendering_writes_dotenv_and_records_rendered_state() -> Result<()> {
    let (_tempdir, paths, project) = linked_project(
        r#"env:
  APP_URL: "${url}"
  APP_NAME: acme
  VITE_DEV_SERVER_KEY: "${tls.key}"
  VITE_DEV_SERVER_CERT: "${tls.cert}"
  PV_TLS_CA: "${tls.ca}"
"#,
    )?;
    let local_ca = pv_fake::seed_local_ca(&paths)?;
    write_project_certificate(&paths, &project, &local_ca, 365)?;

    assert_env_reconciliation(
        &paths,
        &project,
        "root_only_env_rendering_writes_dotenv_and_records_rendered_state",
    )
    .await?;
    assert_eq!(project_jobs(&Database::open(&paths)?, &project)?.count(), 1);
    let certificate = read_project_tls_files(&paths, &project)?;
    assert!(certificate.matches("acme.test", &local_ca));
    // A new `.env` holds secrets, so only its owner may read it.
    assert_eq!(file_mode(&project.path.join(".env"))?, 0o600);

    Ok(())
}

#[tokio::test]
async fn changing_env_file_leaves_the_previous_managed_block_untouched() -> Result<()> {
    let (_tempdir, paths, project) = linked_project("env:\n  APP_NAME: first\n")?;

    run_project_reconciliation(&paths, &project).await?;
    let original_env = read_dotenv(&project)?;
    write_project_config(&project, "env_file: .env.local\nenv:\n  APP_NAME: second\n")?;
    run_project_reconciliation(&paths, &project).await?;
    let alternate_env = read_to_string(&project.path.join(".env.local"))?;

    assert_eq!(read_dotenv(&project)?, original_env);
    assert_eq!(
        original_env,
        "# >>> PV MANAGED\nAPP_NAME=first\n# <<< PV MANAGED\n"
    );
    assert_eq!(
        alternate_env,
        "# >>> PV MANAGED\nAPP_NAME=second\n# <<< PV MANAGED\n"
    );

    Ok(())
}

/// `pv unlink` clears the managed block itself, so a reconciliation that already passed the point
/// where it read the Project must not write the block back.
#[tokio::test]
async fn a_running_reconciliation_leaves_dotenv_alone_once_the_project_is_unlinked() -> Result<()> {
    let (_tempdir, paths, project) = linked_project("serve: false\n")?;
    let release = paths.resources().join("postgres/18/releases/18.0-pv1");
    install_postgres_fakes(&release, Persona::Postgres)?;
    let resume = paths.home().join("resume-initdb");
    let initdb = pv_fake::install_with_settings(
        &release.join("bin/initdb"),
        Persona::Initdb,
        FakeSettings {
            start_hold_until: Some(resume.clone()),
            ..FakeSettings::default()
        },
    )?;
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed("postgres", "18", "18.0-pv1", &release)?;
    pv_fake::seed_resource_port(&mut database, "postgres", "18", "postgres")?;
    seed_foundation_caddy(&paths)?;
    let daemon = start_daemon(&paths).await?;
    shutdown_after(daemon, &paths, async {
        wait_for_scope(&paths, 1, "system", JobStatus::Succeeded).await?;
        write_project_config(
            &project,
            "serve: false\nenv:\n  APP_NAME: acme\npostgres:\n  version: '18'\n",
        )?;
        write_fixture(&project.path.join(".env"), "APP_NAME=user\n")?;
        let scope = format!("project:{}", project.id);
        daemon::submit_job(&paths, "reconcile", &scope).await?;
        initdb.wait_for_hold(&resume).await?;
        database.unlink_project(&project.id)?;
        write_fixture(&resume, "release\n")?;
        wait_for_jobs(&paths, 1, |job| {
            job.scope == scope && job.status != JobStatus::Running
        })
        .await?;
        assert_eq!(read_dotenv(&project)?, "APP_NAME=user\n");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn tls_placeholders_generate_and_refresh_primary_hostname_certificate() -> Result<()> {
    let (_tempdir, paths, project) = linked_project(
        r#"env:
  VITE_DEV_SERVER_KEY: "${tls.key}"
  VITE_DEV_SERVER_CERT: "${tls.cert}"
"#,
    )?;
    let local_ca = pv_fake::seed_local_ca(&paths)?;

    run_project_reconciliation(&paths, &project).await?;
    let initial = read_project_tls_files(&paths, &project)?;
    assert_eq!(
        initial
            .certificate_pem
            .matches("-----BEGIN CERTIFICATE-----")
            .count(),
        2
    );
    assert!(initial.matches("acme.test", &local_ca));

    run_project_reconciliation(&paths, &project).await?;
    assert_eq!(initial, read_project_tls_files(&paths, &project)?);

    let renamed_project = update_project_primary_hostname(&paths, &project, "renamed.test")?;
    run_project_reconciliation(&paths, &renamed_project).await?;
    let renamed = read_project_tls_files(&paths, &renamed_project)?;
    assert_ne!(renamed.certificate_pem, initial.certificate_pem);
    assert!(renamed.matches("renamed.test", &local_ca));
    assert!(!renamed.matches("acme.test", &local_ca));

    let rotated = pv_fake::seed_local_ca(&paths)?;
    run_project_reconciliation(&paths, &renamed_project).await?;
    let refreshed = read_project_tls_files(&paths, &renamed_project)?;
    assert!(refreshed.matches("renamed.test", &rotated));
    assert!(!refreshed.matches("renamed.test", &local_ca));

    Ok(())
}

#[tokio::test]
async fn disabling_serving_retains_tls_files_without_refreshing_them() -> Result<()> {
    let (_tempdir, paths, project) =
        linked_project("env:\n  VITE_DEV_SERVER_CERT: \"${tls.cert}\"\n")?;
    let local_ca = pv_fake::seed_local_ca(&paths)?;
    write_project_certificate(&paths, &project, &local_ca, 7)?;
    let before = read_project_tls_files(&paths, &project)?;
    write_project_config(
        &project,
        "serve: false\nenv:\n  VITE_DEV_SERVER_CERT: \"${tls.cert}\"\n",
    )?;

    run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let reconciled = database.require_project(&project.id)?;

    assert_eq!(reconciled.mode, ProjectMode::ResourceOnly);
    assert_eq!(read_project_tls_files(&paths, &project)?, before);
    assert_eq!(read_optional_dotenv(&project)?, None);

    Ok(())
}

#[tokio::test]
async fn serving_transition_clears_and_restores_all_dormant_env_entries() -> Result<()> {
    let config = "env:\n  APP_URL: \"${url}\"\n";
    let (_tempdir, paths, project) = linked_project(config)?;
    write_fixture(&project.path.join(".env"), "USER_VALUE=kept\n")?;

    let url = "APP_URL=https://acme.test\n";
    for (serve, mode, entry) in [
        ("", ProjectMode::Served, url),
        ("serve: false\n", ProjectMode::ResourceOnly, ""),
        ("", ProjectMode::Served, url),
    ] {
        write_project_config(&project, &format!("{serve}{config}"))?;
        run_project_reconciliation(&paths, &project).await?;
        let current = Database::open(&paths)?.require_project(&project.id)?;
        assert_eq!(current.mode, mode);
        assert_eq!(
            read_dotenv(&project)?,
            format!("USER_VALUE=kept\n# >>> PV MANAGED\n{entry}# <<< PV MANAGED\n")
        );
    }
    Ok(())
}

#[tokio::test]
async fn daemon_health_renews_expiring_tls_even_when_project_config_is_invalid() -> Result<()> {
    let clock = clock::install_fake_for_test();
    for invalid in [false, true] {
        let (_tempdir, paths, project) = linked_project(
            r#"env:
  VITE_DEV_SERVER_CERT: "${tls.cert}"
  VITE_DEV_SERVER_KEY: "${tls.key}"
"#,
        )?;
        let local_ca = pv_fake::seed_local_ca(&paths)?;
        let hostname = project.served_hostname()?;
        let expire = || -> Result<String> {
            write_project_certificate(&paths, &project, &local_ca, 7)?;
            let certificate = read_project_tls_files(&paths, &project)?;
            assert!(!certificate.matches(hostname, &local_ca));
            if invalid {
                state::fs::remove_file(&paths.project_tls_private_key(&project.id))?;
            }
            Ok(certificate.certificate_pem)
        };
        let expected_status = if invalid {
            expire()?;
            write_fixture(&project.path.join(".env"), "USER_VALUE=kept\n")?;
            write_project_config(&project, "env: [\n")?;
            JobStatus::Failed
        } else {
            JobStatus::Succeeded
        };
        let config_before = read_project_config(&project)?;
        let modified = state::fs::modified_at(&project.config_path)?;
        let scope = format!("project:{}", project.id);
        let job = with_reconciled_daemon(&paths, async {
            let jobs = Database::open(&paths)?.recent_jobs()?;
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].scope, "system");

            // Force the health tick to repair the pair even if startup already did.
            let stale = expire()?;
            clock
                .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
                .await?;
            let job = wait_for_scope(&paths, 1, &scope, expected_status).await?;
            let certificate = read_project_tls_files(&paths, &project)?;
            assert_ne!(certificate.certificate_pem, stale);
            assert!(certificate.matches(hostname, &local_ca));
            Ok(job)
        })
        .await?;
        let database = Database::open(&paths)?;
        assert_eq!(
            database
                .recent_jobs()?
                .iter()
                .filter(|job| job.scope == "system")
                .count(),
            1
        );
        assert_eq!(read_project_config(&project)?, config_before);
        assert_eq!(state::fs::modified_at(&project.config_path)?, modified);
        if invalid {
            let error = ProjectConfigFile::read_from_root(&project.path).unwrap_err();
            assert_eq!(job.error, Some(format!("Project config error: {error}")));
            let observed = database
                .project_env_observed_state(&project.id)?
                .context("missing Project env observation")?;
            assert_eq!(observed.status, ProjectEnvObservedStatus::Failed);
            assert_eq!(read_dotenv(&project)?, "USER_VALUE=kept\n");
        }
    }
    Ok(())
}

#[tokio::test]
async fn daemon_health_finishes_failed_projects_once_their_services_recover() -> Result<()> {
    const REDIS: &str = "redis:\n  version: \"8.8\"\n  env:\n    REDIS_HOST: \"${host}\"\n";
    const MAILPIT: &str = "mailpit:\n  version: \"1.0\"\n  env:\n    MAIL_HOST: \"${smtp_host}\"\n";
    // Longer than the scan's requests are debounced.
    const REQUESTED_JOB_START: Duration = Duration::from_millis(100);
    let clock = clock::install_fake_for_test();
    let (tempdir, paths) = test_home()?;
    pv_fake::install_monitor(&paths)?;
    seed_foundation_caddy(&paths)?;
    let mut database = Database::open(&paths)?;
    let mut seed_failing = |name, track, executable, ports: &[&str]| -> Result<_> {
        let release = paths.resources().join(name).join(track).join("release");
        let executable = release.join(executable);
        write_fixture(&executable, "#!/bin/sh\nexit 1\n")?;
        set_mode(&executable, 0o755)?;
        database.record_managed_resource_track_installed(name, track, "1.0.0-pv1", &release)?;
        for port in ports {
            pv_fake::seed_resource_port(&mut database, name, track, port)?;
        }
        Ok(executable)
    };
    let redis = seed_failing("redis", "8.8", "bin/redis-server", &["redis"])?;
    let mailpit = seed_failing("mailpit", "1.0", "bin/mailpit", &["smtp", "dashboard"])?;
    let link = |name, config: &str| {
        link_named_project(
            &paths,
            tempdir.path(),
            name,
            &format!("serve: false\n{config}"),
        )
    };
    let one = link("one", REDIS)?;
    let both = link("both", &format!("{REDIS}{MAILPIT}"))?;
    // Its service recovers too, but its own config keeps it failed.
    let invalid = link("invalid", "env: [\n")?;
    database
        .replace_project_managed_resources(&invalid.id, &[ResourceTrack::new("redis", "8.8")])?;
    let scope = |project: &ProjectRecord| format!("project:{}", project.id);
    // How many scans pass before PV retries a service depends on when it noticed the failure.
    let scan_until = async |scope: &str, status| {
        poll_until(JOB_STATUS_WAIT_TIMEOUT, REQUESTED_JOB_START, async || {
            let jobs = Database::open(&paths)?.recent_jobs()?;
            if jobs
                .iter()
                .any(|job| job.scope == scope && job.status == status)
            {
                return Ok(Some(()));
            }
            if jobs.iter().all(|job| job.status != JobStatus::Running) {
                clock
                    .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
                    .await?;
            }
            Ok(None)
        })
        .await
        .with_context(|| format!("expected a {status:?} job with scope {scope:?}"))
    };

    let daemon = start_daemon(&paths).await?;
    let outcomes = shutdown_after(daemon, &paths, async {
        wait_for_jobs(&paths, 1, |job| job.status != JobStatus::Running).await?;
        pv_fake::install(&redis, Persona::RedisServer)?;
        scan_until(&scope(&one), JobStatus::Succeeded).await?;
        scan_until(&scope(&invalid), JobStatus::Failed).await?;
        // A job for `both` would fail now, so the snapshot shows one that didn't wait for Mailpit.
        clock::poll(REQUESTED_JOB_START).await;

        pv_fake::install(&mailpit, Persona::Mailpit)?;
        scan_until(&scope(&both), JobStatus::Succeeded).await?;
        clock
            .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
            .await?;
        wait_for_health_scan(clock).await?;
        clock::poll(REQUESTED_JOB_START).await;

        let mut outcomes = Vec::new();
        for project in [&one, &both, &invalid] {
            let jobs = project_jobs(&database, project)?
                .map(|job| job.status)
                .collect::<Vec<_>>();
            let observed = database
                .project_env_observed_state(&project.id)?
                .context("missing Project env observation")?;
            outcomes.push(format!(
                "{}: jobs {jobs:?}, env {:?}\n{}",
                project.slug,
                observed.status,
                read_optional_dotenv(project)?.unwrap_or_default()
            ));
        }
        Ok(outcomes)
    })
    .await?;
    assert_snapshot!(outcomes.join("\n"));
    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_uses_project_root_not_config_path_for_dotenv() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let project_root = tempdir.path().join("canonical-project");
    let original_path = tempdir.path().join("typed-project-path");
    let stored_config_path = tempdir.path().join("stale-config-location/pv.yml");

    write_fixture(
        &project_root.join("pv.yml"),
        "env:\n  APP_URL: \"${url}\"\n  APP_NAME: canonical\n",
    )?;
    write_fixture(
        &original_path.join(".env"),
        "ORIGINAL_PATH_VALUE=must-not-change\n",
    )?;
    write_fixture(&stored_config_path, "env:\n  APP_NAME: stale-config-path\n")?;

    let project = Database::open(&paths)?
        .link_project(LinkProjectInput {
            original_path: original_path.clone(),
            config_path: stored_config_path.clone(),
            ..project_input(&project_root, "acme.test", None)
        })?
        .project;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    let _settings = project_settings(&project).bind_to_scope();
    assert_debug_snapshot!((
        lines,
        read_dotenv(&project)?,
        read_to_string(&original_path.join(".env"))?,
        read_to_string(&stored_config_path)?,
        database.project_env_observed_state(&project.id)?,
        latest_job(&database, &project)?,
    ));
    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_persists_php_extension_runtime() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let config =
        "php:\n  version: \"8.4\"\n  extensions: [redis, pdo_sqlsrv, missing, not-supported-yet]\n";
    let served = link_project(&paths, &tempdir.path().join("served"), "acme.test", config)?;
    let resource_only = link_resource_only_project(
        &paths,
        &tempdir.path().join("resource-only"),
        &format!("serve: false\n{config}"),
    )?;

    for (version, serving_extensions) in [
        ("8.4.8-pv1", ["redis"].as_slice()),
        ("8.4.8-pv2", ["redis", "pdo_sqlsrv"].as_slice()),
    ] {
        let mut database = Database::open(&paths)?;
        for (resource, extensions) in [
            ("php", ["redis", "pdo_sqlsrv"].as_slice()),
            ("frankenphp", serving_extensions),
        ] {
            let release = tempdir.path().join(format!("{resource}-{version}"));
            if resource == "frankenphp" {
                pv_fake::install(&release.join("bin/frankenphp"), Persona::FrankenPhp)?;
            } else {
                write_fixture(&release.join("bin/php"), "fixture executable")?;
            }
            write_php_extensions(&release, &format!("lib/{resource}"), extensions)?;
            database.record_managed_resource_track_installed(resource, "8.4", version, &release)?;
        }
        drop(database);

        run_project_reconciliation(&paths, &served).await?;

        let database = Database::open(&paths)?;
        for (project, missing_from_serving_build) in
            [(&served, version == "8.4.8-pv1"), (&resource_only, false)]
        {
            let runtime = database.require_project(&project.id)?.php_runtime;
            let observed = database
                .project_env_observed_state(&project.id)?
                .context("expected observed project env state")?;
            assert_eq!(runtime.track.as_deref(), Some("8.4"));
            assert_eq!(
                runtime.requested_extensions,
                ["redis", "pdo_sqlsrv", "missing", "not-supported-yet"]
            );
            let mut ignored = Vec::new();
            let mut warnings = vec![
                (
                    "ignored_php_extension",
                    "ignored unsupported PHP extension `missing`",
                ),
                (
                    "ignored_php_extension",
                    "ignored unsupported PHP extension `not-supported-yet`",
                ),
            ];
            if missing_from_serving_build {
                assert_eq!(runtime.loaded_extensions, ["redis"]);
                ignored.push("pdo_sqlsrv");
                warnings.push((
                    "ignored_php_extension",
                    "ignored unsupported PHP extension `pdo_sqlsrv` because the serving PHP build does not provide it",
                ));
            } else {
                assert_eq!(runtime.loaded_extensions, ["redis", "pdo_sqlsrv"]);
            }
            ignored.extend(["missing", "not-supported-yet"]);
            assert_eq!(runtime.ignored_extensions, ignored);
            assert_eq!(observed.status, ProjectEnvObservedStatus::Warning);
            assert_eq!(
                observed
                    .warnings
                    .iter()
                    .map(|warning| (warning.kind.as_str(), warning.message.as_str()))
                    .collect::<Vec<_>>(),
                warnings
            );
        }
        let plan = daemon::gateway::build_runtime_plan(&paths)?;
        assert_eq!(plan.workers.len(), 1);
        let expected = if version == "8.4.8-pv1" {
            "8.4+redis"
        } else {
            "8.4+pdo_sqlsrv+redis"
        };
        assert_eq!(plan.workers[expected].runtime_key, expected);
    }
    let mut overlays = read_dir_paths(&paths.config().join("php-runtimes/8.4+redis"))?
        .iter()
        .map(|overlay| read_to_string(&overlay.join("conf.d/50-pv-extensions.ini")))
        .collect::<Result<Vec<_>, _>>()?;
    overlays.sort();
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.path().as_str(), "<tempdir>");
    settings.bind(|| {
        assert_debug_snapshot!(overlays, @r#"
        [
            "extension=<tempdir>/php-8.4.8-pv1/lib/php/redis.so\n",
        ]
        "#);
    });

    Ok(())
}

#[tokio::test]
async fn latest_php_keeps_its_concrete_track_when_the_manifest_default_changes() -> Result<()> {
    let (_tempdir, paths, project) = linked_project("php: latest\n")?;
    for default in ["8.4", "8.0"] {
        seed_manifest(&paths, default)?;
        run_project_reconciliation(&paths, &project).await?;
        let resolved = Database::open(&paths)?.require_project(&project.id)?;
        assert_eq!(resolved.php_runtime.track.as_deref(), Some("8.4"));
    }
    Ok(())
}

#[tokio::test]
async fn editing_then_removing_a_php_pin_persists_each_resolved_track() -> Result<()> {
    let (_tempdir, paths, project) = linked_project("php: \"8.4\"\n")?;
    run_project_reconciliation(&paths, &project).await?;
    seed_manifest(&paths, "8.0")?;
    for (config, expected) in [("php: \"8.3\"\n", "8.3"), ("", "8.0")] {
        write_project_config(&project, config)?;
        run_project_reconciliation(&paths, &project).await?;
        let resolved = Database::open(&paths)?.require_project(&project.id)?;
        assert_eq!(resolved.php_runtime.track.as_deref(), Some(expected));
    }

    let missing_php = manifest_with_resources(&[postgres_resource("8.4")]);
    for manifest in [missing_php, "{".to_owned()] {
        write_fixture(&paths.downloads().join("manifest.json"), &manifest)?;
        run_project_reconciliation(&paths, &project).await?;

        let database = Database::open(&paths)?;
        let resolved = database.require_project(&project.id)?;
        assert_eq!(resolved.php_runtime.track.as_deref(), Some("8.0"));
        let job = latest_job(&database, &project)?;
        assert_eq!(job.status, JobStatus::Succeeded);
    }

    Ok(())
}

#[tokio::test]
async fn seeded_database_and_connection_settings_survive_a_hostname_change() -> Result<()> {
    // Regenerating a name from the longer slug would exceed the SQL limit.
    for (directory, rename) in [("project", false), ("a".repeat(55).as_str(), true)] {
        let (tempdir, paths) = test_home()?;
        let mut project = link_project(
            &paths,
            &tempdir.path().join(directory),
            "acme.test",
            r#"postgres:
  version: "8.0"
  allocations:
    app-db:
      env:
        DATABASE_URL: "postgres://${username}:${password}@${host}:${port}/${database}"
        DB_DATABASE: "${database}"
        DB_HOST: "${host}"
        DB_PORT: "${port}"
        DB_USERNAME: "${username}"
"#,
        )?;
        seed_postgres_context(&paths, &project)?;
        if rename {
            project = update_project_primary_hostname(
                &paths,
                &project,
                "renamed-primary-hostname-that-would-exceed-db-name-limit.test",
            )?;
        }
        assert_env_reconciliation(
            &paths,
            &project,
            "seeded_resource_and_allocation_contexts_render_dotenv",
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn missing_context_leaves_dotenv_unchanged_and_records_failure() -> Result<()> {
    for config in [
        POSTGRES_HOST,
        "env:\n  APP_URL: \"${url}\"\npostgres:\n  version: \"8.0\"\n",
    ] {
        let (_tempdir, paths, project) = linked_project(config)?;
        write_fixture(&project.path.join(".env"), "USER_VALUE=kept\n")?;
        assert_env_reconciliation(
            &paths,
            &project,
            "missing_context_leaves_dotenv_unchanged_and_records_failure",
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn first_allocation_reconciliation_records_desired_state_before_context_failure() -> Result<()>
{
    for config in [
        "postgres:\n  version: \"8.0\"\n  allocations:\n    app-db: {}\n",
        POSTGRES_ALLOCATION,
    ] {
        let (_tempdir, paths, project) = linked_project(config)?;
        assert_env_reconciliation(
            &paths,
            &project,
            "first_allocation_reconciliation_records_desired_state_before_context_failure",
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn malformed_pv_block_preflight_preserves_resource_and_hostname_state() -> Result<()> {
    let (_tempdir, paths, project) = linked_project(POSTGRES_HOST)?;
    write_fixture(
        &project.path.join(".env"),
        "USER_VALUE=kept\n# >>> PV MANAGED\nAPP_URL=https://old.test\n",
    )?;

    assert_env_reconciliation(
        &paths,
        &project,
        "malformed_pv_block_preflight_preserves_resource_and_hostname_state",
    )
    .await?;
    assert_eq!(
        Database::open(&paths)?
            .require_project(&project.id)?
            .primary_hostname
            .as_deref(),
        Some("acme.test")
    );
    Ok(())
}

#[tokio::test]
async fn removing_env_mappings_restores_commented_assignments() -> Result<()> {
    let (_tempdir, paths, project) =
        linked_project("env:\n  APP_NAME: acme\n  APP_URL: \"${url}\"\n")?;
    write_fixture(
        &project.path.join(".env"),
        "APP_NAME=user\nAPP_URL=https://user.test\nUSER_ONLY=1\n",
    )?;
    let mut stages = Vec::new();

    for (stage, config_source) in [
        ("first-render", None),
        ("repeated-render", None),
        ("one-mapping-removed", Some("env:\n  APP_URL: \"${url}\"\n")),
        ("last-mapping-removed", Some("php: \"8.4\"\n")),
    ] {
        if let Some(config_source) = config_source {
            write_project_config(&project, config_source)?;
        }
        run_project_reconciliation(&paths, &project).await?;
        let database = Database::open(&paths)?;
        stages.push((
            stage,
            read_dotenv(&project)?,
            latest_job(&database, &project)?.summary,
            database.project_env_observed_state(&project.id)?,
        ));
    }

    let _settings = project_settings(&project).bind_to_scope();
    assert_debug_snapshot!(stages);
    Ok(())
}

#[tokio::test]
async fn duplicate_rendered_env_key_preserves_project_and_resources() -> Result<()> {
    let duplicate = r#"postgres:
  version: "8.0"
  allocations:
    analytics:
      env:
        DATABASE_URL: "postgres://${database}"
    app:
      env:
        DATABASE_URL: "postgres://${database}"
"#;
    for (initial, disable_serving) in [(duplicate, false), ("env:\n  APP_NAME: acme\n", true)] {
        let (_tempdir, paths, project) = linked_project(initial)?;
        if disable_serving {
            write_project_config(&project, &format!("serve: false\n{duplicate}"))?;
        }
        assert_env_reconciliation(
            &paths,
            &project,
            "duplicate_rendered_env_key_leaves_resource_state_unchanged",
        )
        .await?;
        assert_eq!(project.mode, ProjectMode::Served);
        assert_eq!(project.primary_hostname.as_deref(), Some("acme.test"));
        assert_eq!(
            Database::open(&paths)?.require_project(&project.id)?,
            project
        );
    }
    Ok(())
}

#[tokio::test]
async fn generated_allocation_name_too_long_leaves_resource_state_unchanged() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let allocation_name = "a".repeat(57);
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "a.test",
        &format!(
            r#"postgres:
  version: "8.0"
  allocations:
    {allocation_name}:
      env:
        DB_DATABASE: "${{database}}"
"#
        ),
    )?;

    assert_env_reconciliation(
        &paths,
        &project,
        "generated_allocation_name_too_long_leaves_resource_state_unchanged",
    )
    .await
}

#[tokio::test]
async fn invalid_config_failure_rolls_back_resource_state_mutations() -> Result<()> {
    let (_tempdir, paths, project) = linked_project(POSTGRES_ALLOCATION)?;
    seed_postgres_context(&paths, &project)?;
    let initial_lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let state = |database: &Database| -> Result<_> {
        Ok((
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            read_dotenv(&project)?,
        ))
    };
    let before = state(&database)?;

    write_project_config(
        &project,
        r#"redis:
  version: "7.2"
  env:
    REDIS_HOST: "${missing_value}"
"#,
    )?;

    let invalid_lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let after = state(&database)?;
    assert_eq!(
        before, after,
        "invalid config must preserve resources and the rendered .env"
    );
    let (managed_resources_after, allocations_after, dotenv_after) = after;

    let _settings = project_settings(&project).bind_to_scope();
    assert_debug_snapshot!((
        initial_lines,
        invalid_lines,
        managed_resources_after,
        allocations_after,
        database.resource_allocations(&project.id, "redis")?,
        dotenv_after,
        database.project_env_observed_state(&project.id)?,
        latest_job(&database, &project)?,
    ));
    Ok(())
}

#[tokio::test]
async fn unmapped_project_keeps_existing_dotenv() -> Result<()> {
    for (snapshot, existing) in [
        (
            "no_mappings_do_not_touch_existing_dotenv_and_record_noop_success",
            "USER_VALUE=kept\n",
        ),
        (
            "no_mappings_cleanup_leaves_malformed_dotenv_unchanged_and_records_failure",
            "# pv: APP_URL=https://user.test\n# >>> PV MANAGED\nAPP_URL=https://old.test\n",
        ),
    ] {
        let (_tempdir, paths, project) = linked_project("php: \"8.4\"\n")?;
        write_fixture(&project.path.join(".env"), existing)?;

        assert_env_reconciliation(&paths, &project, snapshot).await?;
    }
    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_uses_global_php_default_for_extension_only_config() -> Result<()>
{
    let (_tempdir, paths, project) = linked_project("php:\n  extensions: [redis]\n")?;
    seed_manifest(&paths, "8.4")?;
    Database::open(&paths)?.record_global_php_default_track("8.3")?;
    run_project_reconciliation(&paths, &project).await?;

    let runtime = Database::open(&paths)?
        .require_project(&project.id)?
        .php_runtime;
    assert_eq!(runtime.track.as_deref(), Some("8.3"));
    assert_eq!(runtime.requested_extensions, ["redis"]);
    assert_eq!(runtime.ignored_extensions, ["redis"]);
    Ok(())
}

#[tokio::test]
async fn stored_resource_track_survives_a_manifest_default_change() -> Result<()> {
    for version in ["  version: latest\n", ""] {
        let config = format!(
            "postgres:\n{version}  env:\n    DB_HOST: \"${{host}}\"\n    DB_PORT: \"${{port}}\"\n"
        );
        let (_tempdir, paths, project) = linked_project(&config)?;
        for (track, port, snapshot) in [
            ("8.0", "3306", "resolved_resource_track"),
            ("8.4", "3406", "stored_resource_track_after_default_change"),
        ] {
            seed_manifest(&paths, track)?;
            seed_postgres_track(&mut Database::open(&paths)?, track, port)?;
            assert_env_reconciliation(&paths, &project, snapshot).await?;
            assert_eq!(read_project_config(&project)?, config);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_relinked_project_without_a_version_returns_to_the_track_of_its_data() -> Result<()> {
    for (uninstalled, expected) in [(false, "8.0"), (true, "8.4")] {
        let (_tempdir, paths, project) = linked_project(
            "postgres:\n  allocations:\n    app-db:\n      env:\n        DB_DATABASE: \"${database}\"\n",
        )?;
        seed_postgres_context(&paths, &project)?;
        let mut database = Database::open(&paths)?;
        database.unlink_project(&project.id)?;
        // The default moves on while the Project is unlinked.
        seed_manifest(&paths, "8.4")?;
        seed_postgres_track(&mut database, "8.4", "3406")?;
        if uninstalled {
            database.record_managed_resource_tracks_removal_intent(
                &[ResourceTrack::new("postgres", "8.0")],
                false,
                false,
            )?;
        }
        let project = database
            .link_project(relink_input(&project, Some("acme.test"), None))?
            .project;
        run_project_reconciliation(&paths, &project).await?;

        assert_eq!(
            database.project_managed_resources(&project.id)?,
            [ResourceTrack::new("postgres", expected)]
        );
        let [allocation] = database
            .resource_allocations(&project.id, "postgres")?
            .try_into()
            .expect("one allocation");
        assert_eq!(
            (
                allocation.track.as_str(),
                allocation.generated_name.as_str()
            ),
            (expected, "acme_test_app_db")
        );
    }
    Ok(())
}

#[tokio::test]
async fn omitted_resource_track_without_mappings_updates_state_without_dotenv() -> Result<()> {
    let (_tempdir, paths, project) = linked_project("postgres:\n")?;
    seed_manifest(&paths, "8.0")?;

    assert_env_reconciliation(
        &paths,
        &project,
        "omitted_resource_track_without_mappings_updates_state_without_dotenv",
    )
    .await
}

fn linked_project(config: &str) -> Result<(Utf8TempDir, PvPaths, ProjectRecord)> {
    let (tempdir, paths) = test_home()?;
    let project = link_project(&paths, &tempdir.path().join("project"), "acme.test", config)?;
    Ok((tempdir, paths, project))
}

async fn assert_env_reconciliation(
    paths: &PvPaths,
    project: &ProjectRecord,
    snapshot: &'static str,
) -> Result<()> {
    let lines = run_project_reconciliation(paths, project).await?;
    let database = Database::open(paths)?;

    let _settings = project_settings(project).bind_to_scope();
    assert_debug_snapshot!(
        snapshot,
        (
            lines,
            read_optional_dotenv(project)?,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, project)?,
        )
    );
    Ok(())
}

async fn run_project_reconciliation(
    paths: &PvPaths,
    project: &ProjectRecord,
) -> Result<Vec<Value>> {
    let request = job_request("reconcile", &format!("project:{}", project.id));
    with_reconciled_daemon(paths, request_lines(paths, request)).await
}

async fn with_reconciled_daemon<T>(
    paths: &PvPaths,
    checks: impl Future<Output = Result<T>>,
) -> Result<T> {
    let finished_system_job =
        |job: &JobRecord| job.scope == "system" && job.status != JobStatus::Running;
    let previous = Database::open(paths)?
        .recent_jobs()?
        .into_iter()
        .filter(finished_system_job)
        .count();
    with_daemon(paths, async {
        wait_for_jobs(paths, previous + 1, finished_system_job)
            .await
            .context("new finished startup System job was not recorded")?;
        checks.await
    })
    .await
}

fn link_resource_only_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
    config_source: &str,
) -> Result<ProjectRecord> {
    write_fixture(&project_path.join("pv.yml"), config_source)?;
    Ok(Database::open(paths)?
        .link_project(resource_only_input(project_path, None))?
        .project)
}

fn update_project_primary_hostname(
    paths: &PvPaths,
    project: &ProjectRecord,
    primary_hostname: &str,
) -> Result<ProjectRecord> {
    let input = relink_input(
        project,
        Some(primary_hostname),
        project.php_runtime.track.as_deref(),
    );
    Ok(Database::open(paths)?.link_project(input)?.project)
}

fn seed_postgres_context(paths: &PvPaths, project: &ProjectRecord) -> Result<()> {
    let mut database = Database::open(paths)?;

    seed_postgres_track(&mut database, "8.0", "3306")?;
    database
        .replace_project_managed_resources(&project.id, &[ResourceTrack::new("postgres", "8.0")])?;
    database.replace_project_resource_allocations(
        &project.id,
        "postgres",
        "8.0",
        &[("app-db", "acme_test_app_db")],
    )?;
    database.mark_resource_allocation_ready(
        &database.resource_allocation(&project.id, "postgres", "app-db", None)?,
        &env_context(&[("database", "acme_test_app_db")]),
    )?;

    Ok(())
}

fn seed_postgres_track(database: &mut Database, track: &str, port: &str) -> Result<()> {
    database.record_managed_resource_track_env_context(
        "postgres",
        track,
        &env_context(&[
            ("host", "127.0.0.1"),
            ("password", "secret"),
            ("port", port),
            ("url", &format!("postgres://root:secret@127.0.0.1:{port}")),
            ("username", "root"),
        ]),
    )?;

    Ok(())
}

fn postgres_resource(default_track: &str) -> Value {
    catalog_resource(
        "postgres",
        default_track,
        &[("8.0", "8.0.42-pv1"), ("8.4", "8.4.5-pv1")],
    )
}

fn seed_manifest(paths: &PvPaths, default_track: &str) -> Result<()> {
    let php = catalog_resource(
        "php",
        default_track,
        &[("8.0", "8.0.30-pv1"), ("8.4", "8.4.8-pv1")],
    );
    write_fixture(
        &paths.downloads().join("manifest.json"),
        &manifest_with_resources(&[postgres_resource(default_track), php]),
    )
}

fn read_project_config(project: &ProjectRecord) -> Result<String> {
    read_to_string(&project.config_path).map_err(Into::into)
}

fn read_project_tls_files(paths: &PvPaths, project: &ProjectRecord) -> Result<ProjectCertificate> {
    Ok(ProjectCertificate {
        certificate_pem: read_to_string(&paths.project_tls_certificate(&project.id))?,
        private_key_pem: read_to_string(&paths.project_tls_private_key(&project.id))?,
    })
}

fn project_jobs(
    database: &Database,
    project: &ProjectRecord,
) -> Result<impl Iterator<Item = JobRecord>> {
    let scope = format!("project:{}", project.id);
    Ok(database
        .recent_jobs()?
        .into_iter()
        .filter(move |job| job.scope == scope))
}

fn latest_job(database: &Database, project: &ProjectRecord) -> Result<JobRecord> {
    project_jobs(database, project)?
        .next()
        .with_context(|| format!("missing job for project {}", project.id))
}

fn project_settings(project: &ProjectRecord) -> Settings {
    let mut settings = timestamp_settings();
    settings.add_filter(&project.id, "<project_id>");
    let root = project.path.parent().unwrap();
    settings.add_filter(&regex::escape(root.as_str()), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings
}
