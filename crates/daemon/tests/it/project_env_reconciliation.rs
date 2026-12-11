use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::time::{Duration as StdDuration, Instant};

use anyhow::{Context, Result, anyhow};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::{Settings, assert_debug_snapshot, assert_snapshot};
use platform::GeneratedLocalCa;
use platform::clock::{self, real};
use pv_fake::Persona;
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256,
};
use serde_json::{Value, json};
use state::fs::{open_read_file, read_dir_paths, read_to_string, write_sensitive_file};
use state::{
    Database, EnvContextValues, JobRecord, LinkProjectInput, PortRequest, ProjectEnvObservedStatus,
    ProjectManagedResourceInput, ProjectMode, ProjectRecord, PvPaths, ResourceAllocationInput,
    StateError,
};
use time::{Duration, OffsetDateTime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const REQUEST_LINES_TIMEOUT: StdDuration = StdDuration::from_secs(30);

#[tokio::test]
async fn proxy_project_persists_last_valid_port_and_releases_it_when_disabled() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let port = pv_fake::port()?;
    let valid_config = format!("proxy: {port}\nenv:\n  APP_URL: \"${{url}}\"\n");
    let project = link_project(
        &paths,
        &tempdir.path().join("app"),
        "api.laravel.test",
        &valid_config,
    )?;
    run_project_reconciliation(&paths, &project).await?;
    let applied = || -> Result<ProjectRecord> {
        Database::open(&paths)?
            .project_by_id(&project.id)?
            .context("missing linked Project")
    };
    assert_eq!(applied()?.proxy_port, Some(port));
    assert_eq!(applied()?.php_runtime.track, None);
    assert_eq!(
        read_optional_dotenv(&project)?.as_deref(),
        Some("# >>> PV MANAGED\nAPP_URL=https://api.laravel.test\n# <<< PV MANAGED\n")
    );

    write_project_config(&project, "proxy: 0\n")?;
    run_project_reconciliation(&paths, &project).await?;
    assert_eq!(applied()?.proxy_port, Some(port));
    assert_eq!(
        Database::open(&paths)?
            .project_env_observed_state(&project.id)?
            .context("missing env status")?
            .status,
        ProjectEnvObservedStatus::Failed
    );

    let sibling = link_project(
        &paths,
        &tempdir.path().join("sibling"),
        "sibling.test",
        &valid_config,
    )?;
    run_project_reconciliation(&paths, &sibling).await?;
    assert!(matches!(
        Database::open(&paths)?.validate_project_proxy_port(&sibling.id, port),
        Err(StateError::ProjectProxyPortCollision { port: used, .. }) if used == port
    ));
    assert_eq!(
        Database::open(&paths)?
            .project_by_id(&sibling.id)?
            .context("missing sibling Project")?
            .proxy_port,
        None
    );

    write_project_config(&project, &format!("serve: false\n{valid_config}"))?;
    run_project_reconciliation(&paths, &project).await?;
    assert_eq!(applied()?.mode, ProjectMode::ResourceOnly);
    assert_eq!(applied()?.proxy_port, None);
    run_project_reconciliation(&paths, &sibling).await?;
    assert_eq!(
        Database::open(&paths)?
            .project_by_id(&sibling.id)?
            .context("missing sibling Project")?
            .proxy_port,
        Some(port)
    );

    let mut database = Database::open(&paths)?;
    let request = PortRequest::php_worker("8.4", port, port, port);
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
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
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
        database.record_managed_resource_track_env_context(
            "postgres",
            "8.0",
            &env_context(&[
                ("host", "127.0.0.1"),
                ("password", "secret"),
                ("port", "3306"),
                ("url", "postgres://root:secret@127.0.0.1:3306"),
                ("username", "root"),
            ]),
        )?;
        database.record_resource_allocation_env_context(
            &project.id,
            "postgres",
            "8.0",
            "app-db",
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
    let reconciled = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected reconciled resource-only Project"))?;
    let runtime_plan = daemon::gateway::build_runtime_plan(&paths)?;
    let custom_env = state::fs::read_to_string(&project.path.join("config/development.env"))?;

    assert!(runtime_plan.workers.is_empty());
    assert!(!state::fs::path_entry_exists(&project.path.join(".env"))?);
    assert!(!state::fs::path_entry_exists(
        &paths.project_tls_certificate(&project.id)
    )?);
    assert_eq!(reconciled.mode, ProjectMode::ResourceOnly);
    assert_eq!(reconciled.primary_hostname, None);
    assert_eq!(reconciled.php_runtime.track.as_deref(), Some("8.4"));
    assert_eq!(
        custom_env,
        "# >>> PV MANAGED\nAPP_NAME=resource-project\nDATABASE_URL=postgres://root:secret@127.0.0.1:3306/acme_test_app_db\nRESOURCE_URL=postgres://root:secret@127.0.0.1:3306\n# <<< PV MANAGED\n"
    );

    assert_with_normalized_timestamps_and_tempdir(
        "resource_only_project_uses_custom_env_file_and_no_php_worker",
        (
            lines,
            reconciled,
            database.project_env_observed_state(&project.id)?,
        ),
        tempdir.path(),
    )?;

    Ok(())
}

#[tokio::test]
async fn invalid_resource_only_transition_preserves_served_mode() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "env:\n  APP_NAME: acme\n",
    )?;
    write_project_config(
        &project,
        r#"serve: false
postgres:
  version: "8.0"
  allocations:
    analytics:
      env:
        DATABASE_URL: "postgres://${database}"
    app:
      env:
        DATABASE_URL: "postgres://${database}"
"#,
    )?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let reconciled = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected failed transition to preserve Project state"))?;

    assert_eq!(reconciled.mode, ProjectMode::Served);
    assert_eq!(reconciled.primary_hostname.as_deref(), Some("acme.test"));
    assert_with_normalized_timestamps_and_tempdir(
        "invalid_resource_only_transition_preserves_served_mode",
        (
            lines,
            reconciled,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
        tempdir.path(),
    )?;

    Ok(())
}

#[tokio::test]
async fn failed_mode_transition_after_preflight_preserves_the_previous_mode() -> Result<()> {
    let resource = r#"postgres:
  version: "8.0"
  allocations:
    app-db:
      env:
        DB_DATABASE: "${database}"
"#;
    for (from_mode, previous_hostname) in [
        (ProjectMode::Served, Some("acme.test")),
        (ProjectMode::ResourceOnly, None),
    ] {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let project_path = tempdir.path().join("project");
        let project = match from_mode {
            ProjectMode::Served => {
                let project = link_project(&paths, &project_path, "acme.test", "")?;
                write_project_config(&project, &format!("serve: false\n{resource}"))?;
                project
            }
            ProjectMode::ResourceOnly => {
                let project = link_resource_only_project(&paths, &project_path, "serve: false\n")?;
                write_project_config(&project, resource)?;
                project
            }
        };

        let lines = run_project_reconciliation(&paths, &project).await?;
        let database = Database::open(&paths)?;
        let reconciled = database
            .project_by_id(&project.id)?
            .ok_or_else(|| anyhow!("expected failed transition to preserve Project state"))?;
        let job = latest_job(&database, &format!("project:{}", project.id))?;

        assert!(!lines.is_empty(), "{from_mode:?}");
        assert_eq!(job.status, state::JobStatus::Failed, "{from_mode:?}");
        assert_eq!(reconciled.mode, from_mode);
        assert_eq!(
            reconciled.primary_hostname.as_deref(),
            previous_hostname,
            "{from_mode:?}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn failed_transition_after_php_resolution_preserves_served_runtime() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "php: \"8.4\"\n",
    )?;
    run_project_reconciliation(&paths, &project).await?;
    let locked_directory = project.path.join("locked");
    state::fs::ensure_user_dir(&locked_directory)?;
    set_file_mode(&locked_directory, 0o500)?;
    write_project_config(
        &project,
        r#"serve: false
php: "8.3"
env_file: locked/.env
env:
  APP_NAME: acme
"#,
    )?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    set_file_mode(&locked_directory, 0o700)?;
    let database = Database::open(&paths)?;
    let reconciled = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected failed transition to preserve Project state"))?;
    let job = latest_job(&database, &format!("project:{}", project.id))?;

    assert!(!lines.is_empty());
    assert_eq!(job.status, state::JobStatus::Failed);
    assert_eq!(reconciled.mode, ProjectMode::Served);
    assert_eq!(reconciled.php_runtime.track.as_deref(), Some("8.4"));

    Ok(())
}

#[tokio::test]
async fn root_only_env_rendering_writes_dotenv_and_records_rendered_state() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"env:
  APP_URL: "${url}"
  APP_NAME: acme
  VITE_DEV_SERVER_KEY: "${tls.key}"
  VITE_DEV_SERVER_CERT: "${tls.cert}"
  PV_TLS_CA: "${tls.ca}"
"#,
    )?;
    let local_ca = seed_local_ca(&paths)?;
    write_project_certificate_with_remaining_days(&paths, &project, &local_ca, 365)?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let (certificate_pem, private_key_pem) = read_project_tls_files(&paths, &project)?;
    let project_scope = format!("project:{}", project.id);
    let project_jobs = database
        .recent_jobs()?
        .into_iter()
        .filter(|job| job.scope == project_scope)
        .collect::<Vec<_>>();

    assert_project_certificate_matches(&certificate_pem, &private_key_pem, "acme.test", &local_ca);
    // A new `.env` holds secrets, so only its owner may read it.
    assert_eq!(mode_string(&project.path.join(".env"))?, "600");

    assert_with_normalized_timestamps_and_tempdir(
        "root_only_env_rendering_writes_dotenv_and_records_rendered_state",
        (
            lines,
            read_dotenv(&project)?,
            database.project_env_observed_state(&project.id)?,
            project_jobs,
        ),
        tempdir.path(),
    )?;

    Ok(())
}

#[tokio::test]
async fn changing_env_file_and_unlinking_leave_previous_managed_blocks_untouched() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "env:\n  APP_NAME: first\n",
    )?;

    run_project_reconciliation(&paths, &project).await?;
    let original_env = read_dotenv(&project)?;
    write_project_config(&project, "env_file: .env.local\nenv:\n  APP_NAME: second\n")?;
    run_project_reconciliation(&paths, &project).await?;
    let alternate_env = state::fs::read_to_string(&project.path.join(".env.local"))?;
    let mut database = Database::open(&paths)?;
    database.unlink_project(&project.id)?;

    assert_eq!(read_dotenv(&project)?, original_env);
    assert_eq!(
        state::fs::read_to_string(&project.path.join(".env.local"))?,
        alternate_env
    );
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

#[tokio::test]
async fn tls_placeholders_generate_and_refresh_primary_hostname_certificate() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"env:
  VITE_DEV_SERVER_KEY: "${tls.key}"
  VITE_DEV_SERVER_CERT: "${tls.cert}"
"#,
    )?;
    let local_ca = seed_local_ca(&paths)?;

    run_project_reconciliation(&paths, &project).await?;
    let (initial_certificate_pem, initial_private_key_pem) =
        read_project_tls_files(&paths, &project)?;

    assert_eq!(certificate_pem_block_count(&initial_certificate_pem), 2);
    assert_project_certificate_matches(
        &initial_certificate_pem,
        &initial_private_key_pem,
        "acme.test",
        &local_ca,
    );

    run_project_reconciliation(&paths, &project).await?;
    let (rerun_certificate_pem, rerun_private_key_pem) = read_project_tls_files(&paths, &project)?;
    assert_eq!(
        (
            initial_certificate_pem.as_str(),
            initial_private_key_pem.as_str()
        ),
        (
            rerun_certificate_pem.as_str(),
            rerun_private_key_pem.as_str()
        ),
        "unchanged TLS placeholders should not rewrite Project cert files"
    );

    let renamed_project = update_project_primary_hostname(&paths, &project, "renamed.test")?;
    run_project_reconciliation(&paths, &renamed_project).await?;
    let (renamed_certificate_pem, renamed_private_key_pem) =
        read_project_tls_files(&paths, &renamed_project)?;

    assert_ne!(
        renamed_certificate_pem, initial_certificate_pem,
        "primary hostname changes should refresh the Project certificate"
    );
    assert_project_certificate_matches(
        &renamed_certificate_pem,
        &renamed_private_key_pem,
        "renamed.test",
        &local_ca,
    );
    assert!(!platform::project_certificate_matches(
        &renamed_certificate_pem,
        &renamed_private_key_pem,
        "acme.test",
        &local_ca.certificate_pem
    ));

    Ok(())
}

#[tokio::test]
async fn disabling_serving_retains_tls_files_without_refreshing_them() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "env:\n  VITE_DEV_SERVER_CERT: \"${tls.cert}\"\n",
    )?;
    let local_ca = seed_local_ca(&paths)?;
    write_project_certificate_with_remaining_days(&paths, &project, &local_ca, 7)?;
    let certificate_before =
        state::fs::read_to_string(&paths.project_tls_certificate(&project.id))?;
    let private_key_before =
        state::fs::read_to_string(&paths.project_tls_private_key(&project.id))?;
    write_project_config(
        &project,
        "serve: false\nenv:\n  VITE_DEV_SERVER_CERT: \"${tls.cert}\"\n",
    )?;

    run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let reconciled = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected resource-only Project after disabling serving"))?;

    assert_eq!(reconciled.mode, ProjectMode::ResourceOnly);
    assert_eq!(
        state::fs::read_to_string(&paths.project_tls_certificate(&project.id))?,
        certificate_before
    );
    assert_eq!(
        state::fs::read_to_string(&paths.project_tls_private_key(&project.id))?,
        private_key_before
    );
    assert_eq!(read_optional_dotenv(&project)?, None);

    Ok(())
}

#[tokio::test]
async fn serving_transition_clears_and_restores_all_dormant_env_entries() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "env:\n  APP_URL: \"${url}\"\n",
    )?;
    write_sensitive_file(&project.path.join(".env"), "USER_VALUE=kept\n")?;

    run_project_reconciliation(&paths, &project).await?;
    assert_eq!(
        read_dotenv(&project)?,
        "USER_VALUE=kept\n# >>> PV MANAGED\nAPP_URL=https://acme.test\n# <<< PV MANAGED\n"
    );

    write_project_config(&project, "serve: false\nenv:\n  APP_URL: \"${url}\"\n")?;
    run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let resource_only = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected resource-only Project"))?;
    assert_eq!(resource_only.mode, ProjectMode::ResourceOnly);
    assert_eq!(
        read_dotenv(&project)?,
        "USER_VALUE=kept\n# >>> PV MANAGED\n# <<< PV MANAGED\n"
    );
    drop(database);

    write_project_config(&project, "env:\n  APP_URL: \"${url}\"\n")?;
    run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let served = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected served Project"))?;
    assert_eq!(served.mode, ProjectMode::Served);
    assert_eq!(
        read_dotenv(&project)?,
        "USER_VALUE=kept\n# >>> PV MANAGED\nAPP_URL=https://acme.test\n# <<< PV MANAGED\n"
    );

    Ok(())
}

#[tokio::test]
async fn daemon_health_tick_replaces_expiring_tls_certificate_without_explicit_reconciliation()
-> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"env:
  VITE_DEV_SERVER_CERT: "${tls.cert}"
  VITE_DEV_SERVER_KEY: "${tls.key}"
"#,
    )?;
    let local_ca = seed_local_ca(&paths)?;
    let config_modified_at = state::fs::modified_at(&project.config_path)?;

    let finished_system_jobs = finished_system_job_count(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    wait_for_new_finished_system_job(&paths, finished_system_jobs).await?;
    let jobs_before_health_tick = Database::open(&paths)?.recent_jobs()?;
    assert_eq!(jobs_before_health_tick.len(), 1);
    assert_eq!(jobs_before_health_tick[0].scope, "system");
    write_project_certificate_with_remaining_days(&paths, &project, &local_ca, 7)?;
    let stale_certificate_pem =
        state::fs::read_to_string(&paths.project_tls_certificate(&project.id))?;
    clock
        .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
        .await?;
    let job = wait_for_succeeded_project_job(&paths, &project.id).await?;
    let (certificate_pem, private_key_pem) = read_project_tls_files(&paths, &project)?;
    daemon.shutdown().await?;

    assert_eq!(job.scope, format!("project:{}", project.id));
    assert_ne!(certificate_pem, stale_certificate_pem);
    assert_project_certificate_matches(
        &certificate_pem,
        &private_key_pem,
        served_project_hostname(&project)?,
        &local_ca,
    );
    assert_eq!(
        state::fs::modified_at(&project.config_path)?,
        config_modified_at,
        "TLS health discovery must not rewrite the Project config"
    );

    let database = Database::open(&paths)?;
    let jobs = database.recent_jobs()?;
    assert_eq!(
        jobs.iter().filter(|job| job.scope == "system").count(),
        1,
        "the health tick should not add another System reconciliation after startup"
    );

    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_uses_project_root_not_config_path_for_dotenv() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project_root = tempdir.path().join("canonical-project");
    let original_path = tempdir.path().join("typed-project-path");
    let stored_config_path = tempdir.path().join("stale-config-location/pv.yml");

    write_sensitive_file(
        &project_root.join("pv.yml"),
        "env:\n  APP_URL: \"${url}\"\n  APP_NAME: canonical\n",
    )?;
    write_sensitive_file(
        &original_path.join(".env"),
        "ORIGINAL_PATH_VALUE=must-not-change\n",
    )?;
    write_sensitive_file(&stored_config_path, "env:\n  APP_NAME: stale-config-path\n")?;

    let mut database = Database::open(&paths)?;
    let project = database.link_project(LinkProjectInput {
        path: project_root.clone(),
        original_path: original_path.clone(),
        primary_hostname: "acme.test".to_owned(),
        config_path: stored_config_path.clone(),
        desired_php_track: None,
    })?;
    drop(database);

    let lines = run_project_reconciliation(&paths, &project.project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "project_env_reconciliation_uses_project_root_not_config_path_for_dotenv",
        (
            lines,
            read_dotenv(&project.project)?,
            state::fs::read_to_string(&original_path.join(".env"))?,
            state::fs::read_to_string(&stored_config_path)?,
            database.project_env_observed_state(&project.project.id)?,
            latest_job(&database, &format!("project:{}", project.project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_updates_persisted_php_track() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "php: \"8.4\"\n",
    )?;

    run_project_reconciliation(&paths, &project).await?;
    write_project_config(&project, "php: \"8.3\"\n")?;
    run_project_reconciliation(&paths, &project).await?;

    let database = Database::open(&paths)?;
    let project = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected linked project"))?;

    assert_eq!(project.desired_php_track.as_deref(), Some("8.3"));

    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_persists_php_extension_runtime() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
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
                write_sensitive_file(&release.join("bin/php"), "fixture executable")?;
            }
            let mut metadata = Vec::new();
            for extension in extensions {
                let path = format!("lib/{resource}/{extension}.so");
                write_sensitive_file(&release.join(&path), "")?;
                metadata.push(json!({"name": extension, "load_kind": "extension", "path": path}));
            }
            write_sensitive_file(
                &release.join("share/pv/php-extensions.json"),
                &serde_json::to_string(&metadata)?,
            )?;
            database.record_managed_resource_track_installed(resource, "8.4", version, &release)?;
        }
        drop(database);

        run_project_reconciliation(&paths, &served).await?;

        let database = Database::open(&paths)?;
        for (project, missing_from_serving_build) in
            [(&served, version == "8.4.8-pv1"), (&resource_only, false)]
        {
            let runtime = database
                .project_by_id(&project.id)?
                .context("expected linked project")?
                .php_runtime;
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
        let [worker] = plan.workers.as_slice() else {
            anyhow::bail!("expected one worker for the served Project");
        };
        let expected = if version == "8.4.8-pv1" {
            "8.4+redis"
        } else {
            "8.4+pdo_sqlsrv+redis"
        };
        assert_eq!(worker.runtime_key, expected);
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
async fn project_env_reconciliation_prepares_cli_php_overlay() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_resource_only_project(
        &paths,
        &tempdir.path().join("project"),
        "serve: false\nphp:\n  version: \"8.4\"\n  extensions: [redis]\n",
    )?;
    let release = paths.resources().join("php/8.4/releases/8.4.8-pv1");
    write_sensitive_file(&release.join("bin/php"), "")?;
    write_sensitive_file(
        &release.join("share/pv/php-extensions.json"),
        r#"[{"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"}]"#,
    )?;
    write_sensitive_file(&release.join("lib/php/extensions/redis.so"), "")?;
    let frankenphp_release = paths
        .resources()
        .join("frankenphp/8.4/releases/8.4.8-frankenphp-pv1");
    write_sensitive_file(&frankenphp_release.join("bin/frankenphp"), "")?;
    {
        let mut database = Database::open(&paths)?;
        database.record_managed_resource_track_installed("php", "8.4", "8.4.8-pv1", &release)?;
        database.record_managed_resource_track_installed(
            "frankenphp",
            "8.4",
            "8.4.8-frankenphp-pv1",
            &frankenphp_release,
        )?;
    }

    run_project_reconciliation(&paths, &project).await?;

    let runtime_dir = paths.config().join("php-runtimes/8.4+redis");
    let overlays = read_dir_paths(&runtime_dir)?;
    let [overlay] = overlays.as_slice() else {
        anyhow::bail!("expected one CLI overlay, found {overlays:?}");
    };
    let ini = overlay.join("conf.d/50-pv-extensions.ini");
    let prepared = open_read_file(&ini)?.context("expected prepared CLI overlay")?;
    let directives = read_to_string(&ini)?;
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.path().as_str(), "<tempdir>");
    settings.bind(|| {
        assert_snapshot!(directives, @"extension=<tempdir>/home/.pv/resources/php/8.4/releases/8.4.8-pv1/lib/php/extensions/redis.so");
    });

    run_project_reconciliation(&paths, &project).await?;

    assert_eq!(read_dir_paths(&runtime_dir)?, overlays);
    assert_eq!(read_to_string(&ini)?, directives);
    assert_eq!(prepared.metadata()?.nlink(), 1);

    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_reuses_concrete_track_for_latest_php() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "php: latest\n",
    )?;
    seed_manifest(&paths, "8.4")?;

    run_project_reconciliation(&paths, &project).await?;
    let resolved = Database::open(&paths)?
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected linked project"))?;
    assert_eq!(resolved.desired_php_track.as_deref(), Some("8.4"));
    seed_manifest(&paths, "8.3")?;
    run_project_reconciliation(&paths, &project).await?;

    let database = Database::open(&paths)?;
    let project = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected linked project"))?;

    assert_eq!(project.desired_php_track.as_deref(), Some("8.4"));

    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_persists_default_php_track_when_config_omits_php() -> Result<()>
{
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "php: \"8.4\"\n",
    )?;

    run_project_reconciliation(&paths, &project).await?;
    seed_manifest(&paths, "8.0")?;
    write_project_config(&project, "")?;
    run_project_reconciliation(&paths, &project).await?;

    let mut missing_php: serde_json::Value = serde_json::from_str(&test_manifest("8.4"))?;
    missing_php["resources"]
        .as_array_mut()
        .ok_or_else(|| anyhow!("missing manifest resources"))?
        .retain(|resource| resource["name"] != "php");
    for manifest in [missing_php.to_string(), "{".to_owned()] {
        write_sensitive_file(&paths.downloads().join("manifest.json"), &manifest)?;
        run_project_reconciliation(&paths, &project).await?;

        let database = Database::open(&paths)?;
        let resolved = database
            .project_by_id(&project.id)?
            .ok_or_else(|| anyhow!("expected linked project"))?;
        assert_eq!(resolved.desired_php_track.as_deref(), Some("8.0"));
        assert_eq!(resolved.php_runtime.track.as_deref(), Some("8.0"));
        let job = latest_job(&database, &format!("project:{}", project.id))?;
        assert_eq!(job.status, state::JobStatus::Succeeded);
    }

    Ok(())
}

#[tokio::test]
async fn seeded_resource_and_allocation_contexts_render_dotenv() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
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

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "seeded_resource_and_allocation_contexts_render_dotenv",
        (
            lines,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn existing_allocation_name_survives_primary_hostname_change() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"postgres:
  version: "8.0"
  allocations:
    app-db:
      env:
        DB_DATABASE: "${database}"
"#,
    )?;
    seed_postgres_context(&paths, &project)?;
    let project = update_project_primary_hostname(
        &paths,
        &project,
        "renamed-primary-hostname-that-would-exceed-db-name-limit.test",
    )?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "existing_allocation_name_survives_primary_hostname_change",
        (
            lines,
            read_optional_dotenv(&project)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn missing_context_leaves_dotenv_unchanged_and_records_failure() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "postgres:\n  version: \"8.0\"\n  env:\n    DB_HOST: \"${host}\"\n",
    )?;
    write_sensitive_file(&project.path.join(".env"), "USER_VALUE=kept\n")?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "missing_context_leaves_dotenv_unchanged_and_records_failure",
        (
            lines,
            read_dotenv(&project)?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn root_env_with_resource_waits_for_resource_context_before_dotenv() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "env:\n  APP_URL: \"${url}\"\npostgres:\n  version: \"8.0\"\n",
    )?;
    write_sensitive_file(&project.path.join(".env"), "USER_VALUE=kept\n")?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "root_env_with_resource_waits_for_resource_context_before_dotenv",
        (
            lines,
            read_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn first_allocation_reconciliation_records_desired_state_before_context_failure() -> Result<()>
{
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"postgres:
  version: "8.0"
  allocations:
    app-db:
      env:
        DB_DATABASE: "${database}"
"#,
    )?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "first_allocation_reconciliation_records_desired_state_before_context_failure",
        (
            lines,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn malformed_pv_block_preflight_preserves_resource_and_hostname_state() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"postgres:
  version: "8.0"
  env:
    DB_HOST: "${host}"
"#,
    )?;
    write_sensitive_file(
        &project.path.join(".env"),
        "USER_VALUE=kept\n# >>> PV MANAGED\nAPP_URL=https://old.test\n",
    )?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let hostnames = database
        .project_by_id(&project.id)?
        .map(|project| project.primary_hostname);

    assert_with_normalized_timestamps(
        "malformed_pv_block_preflight_preserves_resource_and_hostname_state",
        (
            lines,
            read_dotenv(&project)?,
            hostnames,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn removing_env_mappings_restores_commented_assignments() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "env:\n  APP_NAME: acme\n  APP_URL: \"${url}\"\n",
    )?;
    write_sensitive_file(
        &project.path.join(".env"),
        "APP_NAME=user\nAPP_URL=https://user.test\nUSER_ONLY=1\n",
    )?;
    let project_scope = format!("project:{}", project.id);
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
            latest_job(&database, &project_scope)?.summary,
            database.project_env_observed_state(&project.id)?,
        ));
    }

    assert_with_normalized_timestamps(
        "removing_env_mappings_restores_commented_assignments",
        stages,
    )?;

    Ok(())
}

#[tokio::test]
async fn duplicate_rendered_env_key_leaves_resource_state_unchanged() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"postgres:
  version: "8.0"
  allocations:
    analytics:
      env:
        DATABASE_URL: "postgres://${database}"
    app:
      env:
        DATABASE_URL: "postgres://${database}"
"#,
    )?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "duplicate_rendered_env_key_leaves_resource_state_unchanged",
        (
            lines,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn generated_allocation_name_too_long_leaves_resource_state_unchanged() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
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

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "generated_allocation_name_too_long_leaves_resource_state_unchanged",
        (
            lines,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn invalid_config_failure_rolls_back_resource_state_mutations() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"postgres:
  version: "8.0"
  allocations:
    app-db:
      env:
        DB_DATABASE: "${database}"
"#,
    )?;
    seed_postgres_context(&paths, &project)?;
    let initial_lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;
    let managed_resources_before = database.project_managed_resources(&project.id)?;
    let allocations_before = database.resource_allocations(&project.id, "postgres")?;
    let dotenv_before = read_dotenv(&project)?;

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
    let managed_resources_after = database.project_managed_resources(&project.id)?;
    let allocations_after = database.resource_allocations(&project.id, "postgres")?;
    let dotenv_after = read_dotenv(&project)?;

    assert_eq!(
        managed_resources_before, managed_resources_after,
        "invalid Project config must preserve the last valid managed resources"
    );
    assert_eq!(
        allocations_before, allocations_after,
        "invalid Project config must preserve the last valid Resource allocations"
    );
    assert_eq!(
        dotenv_before, dotenv_after,
        "invalid Project config must preserve the last rendered .env block"
    );

    assert_with_normalized_timestamps(
        "invalid_config_failure_rolls_back_resource_state_mutations",
        (
            initial_lines,
            invalid_lines,
            managed_resources_after,
            allocations_after,
            database.resource_allocations(&project.id, "redis")?,
            dotenv_after,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn malformed_config_with_existing_tls_is_renewed_by_daemon_health() -> Result<()> {
    let host = crate::host::test_host()?;
    let clock = platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"env:
  VITE_DEV_SERVER_KEY: "${tls.key}"
  VITE_DEV_SERVER_CERT: "${tls.cert}"
"#,
    )?;
    let local_ca = seed_local_ca(&paths)?;
    write_project_certificate_with_remaining_days(&paths, &project, &local_ca, 7)?;
    let (certificate_before, private_key_before) = read_project_tls_files(&paths, &project)?;
    assert!(!platform::project_certificate_matches(
        &certificate_before,
        &private_key_before,
        served_project_hostname(&project)?,
        &local_ca.certificate_pem,
    ));
    state::fs::remove_file(&paths.project_tls_private_key(&project.id))?;
    write_sensitive_file(&project.path.join(".env"), "USER_VALUE=kept\n")?;
    let dotenv_before = read_dotenv(&project)?;
    let malformed_config = "env: [\n";
    write_project_config(&project, malformed_config)?;
    let config_before = read_project_config(&project)?;
    let config_error = match config::ProjectConfigFile::read_from_root(&project.path) {
        Ok(_) => return Err(anyhow!("malformed config should remain invalid")),
        Err(error) => error.to_string(),
    };

    let finished_system_jobs = finished_system_job_count(&paths)?;
    pv_fake::seed_dns_port(&paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    wait_for_new_finished_system_job(&paths, finished_system_jobs).await?;
    write_project_certificate_with_remaining_days(&paths, &project, &local_ca, 7)?;
    state::fs::remove_file(&paths.project_tls_private_key(&project.id))?;
    clock
        .advance_when_waiting(&daemon::RUNTIME_HEALTH_SCAN)
        .await?;
    let mut failed_job = None;
    for _attempt in 0..50 {
        let certificate_exists =
            state::fs::path_entry_exists(&paths.project_tls_certificate(&project.id))?;
        let private_key_exists =
            state::fs::path_entry_exists(&paths.project_tls_private_key(&project.id))?;
        if certificate_exists && private_key_exists {
            let (certificate, private_key) = read_project_tls_files(&paths, &project)?;
            let renewed = platform::project_certificate_matches(
                &certificate,
                &private_key,
                served_project_hostname(&project)?,
                &local_ca.certificate_pem,
            );
            let database = Database::open(&paths)?;
            if renewed
                && let Some(job) = database.recent_jobs()?.into_iter().find(|job| {
                    job.scope == format!("project:{}", project.id)
                        && job.status == state::JobStatus::Failed
                })
            {
                failed_job = Some(job);
                break;
            }
        }
        clock::poll(std::time::Duration::from_millis(20)).await;
    }
    daemon.shutdown().await?;

    let database = Database::open(&paths)?;
    let job = failed_job.ok_or_else(|| anyhow!("daemon health did not renew and fail Project"))?;
    let observed = database
        .project_env_observed_state(&project.id)?
        .ok_or_else(|| anyhow!("missing Project env observation"))?;

    assert_eq!(job.status, state::JobStatus::Failed);
    let expected_error = format!("Project config error: {config_error}");
    assert_eq!(job.error.as_deref(), Some(expected_error.as_str()));
    assert_eq!(observed.status, ProjectEnvObservedStatus::Failed);
    assert_eq!(read_dotenv(&project)?, dotenv_before);
    assert_eq!(read_project_config(&project)?, config_before);

    Ok(())
}

#[tokio::test]
async fn no_mappings_do_not_touch_existing_dotenv_and_record_noop_success() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "php: \"8.4\"\n",
    )?;
    write_sensitive_file(&project.path.join(".env"), "USER_VALUE=kept\n")?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "no_mappings_do_not_touch_existing_dotenv_and_record_noop_success",
        (
            lines,
            read_dotenv(&project)?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn no_mappings_cleanup_leaves_malformed_dotenv_unchanged_and_records_failure() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "php: \"8.4\"\n",
    )?;
    write_sensitive_file(
        &project.path.join(".env"),
        "# pv: APP_URL=https://user.test\n# >>> PV MANAGED\nAPP_URL=https://old.test\n",
    )?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "no_mappings_cleanup_leaves_malformed_dotenv_unchanged_and_records_failure",
        (
            lines,
            read_dotenv(&project)?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn resources_and_empty_allocations_without_env_mappings_update_state_without_dotenv()
-> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        r#"postgres:
  version: "8.0"
  allocations:
    app-db: {}
"#,
    )?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "resources_and_empty_allocations_without_env_mappings_update_state_without_dotenv",
        (
            lines,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn project_env_reconciliation_uses_global_php_default_for_extension_only_config() -> Result<()>
{
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "php:\n  extensions: [redis]\n",
    )?;
    seed_manifest(&paths, "8.5")?;
    {
        let mut database = Database::open(&paths)?;
        database.record_global_php_default_track("8.3")?;
    }

    run_project_reconciliation(&paths, &project).await?;

    let database = Database::open(&paths)?;
    let project = database
        .project_by_id(&project.id)?
        .ok_or_else(|| anyhow!("expected linked project"))?;

    assert_eq!(project.desired_php_track.as_deref(), Some("8.3"));
    assert_eq!(
        project.php_runtime.requested_extensions,
        vec!["redis".to_string()]
    );
    assert_eq!(
        project.php_runtime.ignored_extensions,
        vec!["redis".to_string()]
    );

    Ok(())
}

#[tokio::test]
async fn latest_resource_track_resolves_default_track_before_state_and_dotenv_writes() -> Result<()>
{
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "postgres:\n  version: latest\n  env:\n    DB_HOST: \"${host}\"\n",
    )?;
    seed_manifest(&paths, "8.0")?;
    seed_postgres_resource_context(&paths)?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "latest_resource_track_resolves_default_track_before_state_and_dotenv_writes",
        (
            lines,
            read_project_config(&project)?,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn latest_resource_track_reuses_stored_track_when_manifest_default_changes() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "postgres:\n  version: latest\n  env:\n    DB_HOST: \"${host}\"\n    DB_PORT: \"${port}\"\n",
    )?;
    seed_manifest(&paths, "8.0")?;
    seed_postgres_resource_context(&paths)?;
    let initial_lines = run_project_reconciliation(&paths, &project).await?;

    seed_manifest(&paths, "8.4")?;
    seed_postgres_resource_context_for_track(&paths, "8.4", "3406")?;
    let rerun_lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "latest_resource_track_reuses_stored_track_when_manifest_default_changes",
        (
            initial_lines,
            rerun_lines,
            read_project_config(&project)?,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn omitted_resource_track_reuses_stored_track_when_manifest_default_changes() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "postgres:\n  env:\n    DB_HOST: \"${host}\"\n    DB_PORT: \"${port}\"\n",
    )?;
    seed_manifest(&paths, "8.0")?;
    seed_postgres_resource_context(&paths)?;
    let initial_lines = run_project_reconciliation(&paths, &project).await?;

    seed_manifest(&paths, "8.4")?;
    seed_postgres_resource_context_for_track(&paths, "8.4", "3406")?;
    let rerun_lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "omitted_resource_track_reuses_stored_track_when_manifest_default_changes",
        (
            initial_lines,
            rerun_lines,
            read_project_config(&project)?,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

#[tokio::test]
async fn omitted_resource_track_without_mappings_updates_state_without_dotenv() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let project = link_project(
        &paths,
        &tempdir.path().join("project"),
        "acme.test",
        "postgres:\n",
    )?;
    seed_manifest(&paths, "8.0")?;

    let lines = run_project_reconciliation(&paths, &project).await?;
    let database = Database::open(&paths)?;

    assert_with_normalized_timestamps(
        "omitted_resource_track_without_mappings_updates_state_without_dotenv",
        (
            lines,
            read_optional_dotenv(&project)?,
            database.project_managed_resources(&project.id)?,
            database.resource_allocations(&project.id, "postgres")?,
            database.project_env_observed_state(&project.id)?,
            latest_job(&database, &format!("project:{}", project.id))?,
        ),
    )?;

    Ok(())
}

async fn run_project_reconciliation(
    paths: &PvPaths,
    project: &ProjectRecord,
) -> Result<Vec<Value>> {
    let host = crate::host::test_host()?;
    pv_fake::seed_dns_port(paths)?;

    let finished_system_jobs = finished_system_job_count(paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
    let result = async {
        wait_for_new_finished_system_job(paths, finished_system_jobs).await?;
        request_lines(
            paths,
            json!({
                "protocol_version": daemon::PROTOCOL_VERSION,
                "command": "run_job",
                "kind": "reconcile",
                "scope": format!("project:{}", project.id),
            }),
        )
        .await
    }
    .await;
    let cleanup = daemon.shutdown().await;
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("daemon shutdown also failed: {cleanup:#}")))
        }
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error.into()),
        (Ok(lines), Ok(())) => Ok(lines),
    }
}

async fn wait_for_succeeded_project_job(paths: &PvPaths, project_id: &str) -> Result<JobRecord> {
    let scope = format!("project:{project_id}");
    for _attempt in 0..50 {
        let database = Database::open(paths)?;
        if let Some(job) = database
            .recent_jobs()?
            .into_iter()
            .find(|job| job.scope == scope && job.status == state::JobStatus::Succeeded)
        {
            return Ok(job);
        }

        clock::poll(std::time::Duration::from_millis(50)).await;
    }

    Err(anyhow!(
        "succeeded job with scope {scope:?} was not recorded"
    ))
}

fn finished_system_job_count(paths: &PvPaths) -> Result<usize> {
    let database = Database::open(paths)?;

    Ok(database
        .recent_jobs()?
        .into_iter()
        .filter(|job| {
            job.scope == "system"
                && matches!(
                    job.status,
                    state::JobStatus::Succeeded | state::JobStatus::Failed
                )
        })
        .count())
}

async fn wait_for_new_finished_system_job(paths: &PvPaths, existing_count: usize) -> Result<()> {
    for _attempt in 0..100 {
        if finished_system_job_count(paths)? > existing_count {
            return Ok(());
        }

        clock::poll(std::time::Duration::from_millis(20)).await;
    }

    Err(anyhow!("new finished startup System job was not recorded"))
}

async fn request_lines(paths: &PvPaths, request: Value) -> Result<Vec<Value>> {
    let limit = REQUEST_LINES_TIMEOUT;
    let deadline = real::now() + limit;
    let request_payload = serde_json::to_string(&request)?;
    let mut lines = Vec::new();
    let mut stream = request_step(
        deadline,
        UnixStream::connect(paths.daemon_socket()),
        &paths.daemon_socket(),
        &request_payload,
        "connect",
        limit,
        &lines,
    )
    .await?;
    request_step(
        deadline,
        stream.write_all(request_payload.as_bytes()),
        &paths.daemon_socket(),
        &request_payload,
        "request write",
        limit,
        &lines,
    )
    .await?;
    request_step(
        deadline,
        stream.write_all(b"\n"),
        &paths.daemon_socket(),
        &request_payload,
        "newline write",
        limit,
        &lines,
    )
    .await?;

    let mut reader = BufReader::new(stream);

    loop {
        let mut line = String::new();
        let bytes = request_step(
            deadline,
            reader.read_line(&mut line),
            &paths.daemon_socket(),
            &request_payload,
            "response read",
            limit,
            &lines,
        )
        .await?;

        if bytes == 0 {
            break;
        }

        lines.push(serde_json::from_str(line.trim_end())?);
    }

    Ok(lines)
}

async fn request_step<T, E>(
    deadline: Instant,
    operation: impl Future<Output = std::result::Result<T, E>>,
    endpoint: &Utf8Path,
    request_payload: &str,
    stage: &str,
    limit: StdDuration,
    partial_responses: &[Value],
) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    match real::timeout(deadline.saturating_duration_since(real::now()), operation).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.into()).with_context(|| {
            format!(
                "daemon request {request_payload} failed during {stage} at {endpoint}; partial responses: {}",
                Value::Array(partial_responses.to_vec())
            )
        }),
        Err(_elapsed) => Err(anyhow!(
            "daemon request {request_payload} exceeded its {limit:?} deadline during {stage}; partial responses: {}",
            Value::Array(partial_responses.to_vec())
        )),
    }
}

fn link_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
    primary_hostname: &str,
    config_source: &str,
) -> Result<ProjectRecord> {
    let config_path = project_path.join("pv.yml");

    write_sensitive_file(&config_path, config_source)?;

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

fn link_resource_only_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
    config_source: &str,
) -> Result<ProjectRecord> {
    let config_path = project_path.join("pv.yml");
    write_sensitive_file(&config_path, config_source)?;

    let mut database = Database::open(paths)?;
    let result = database.link_project_with_mode(
        LinkProjectInput {
            path: project_path.to_path_buf(),
            original_path: project_path.to_path_buf(),
            primary_hostname: "ignored.test".to_string(),
            config_path,
            desired_php_track: None,
        },
        ProjectMode::ResourceOnly,
    )?;

    Ok(result.project)
}

fn write_project_config(project: &ProjectRecord, config_source: &str) -> Result<()> {
    write_sensitive_file(&project.config_path, config_source)?;

    Ok(())
}

fn update_project_primary_hostname(
    paths: &PvPaths,
    project: &ProjectRecord,
    primary_hostname: &str,
) -> Result<ProjectRecord> {
    let mut database = Database::open(paths)?;
    let result = database.link_project(LinkProjectInput {
        path: project.path.clone(),
        original_path: project.original_path.clone(),
        primary_hostname: primary_hostname.to_string(),
        config_path: project.config_path.clone(),
        desired_php_track: project.desired_php_track.clone(),
    })?;

    Ok(result.project)
}

fn seed_postgres_context(paths: &PvPaths, project: &ProjectRecord) -> Result<()> {
    let mut database = Database::open(paths)?;

    seed_postgres_resource_context_in_database(&mut database)?;
    database.replace_project_managed_resources(
        &project.id,
        &[ProjectManagedResourceInput {
            resource_name: "postgres".to_string(),
            track: "8.0".to_string(),
        }],
    )?;
    database.replace_project_resource_allocations(
        &project.id,
        "postgres",
        "8.0",
        &[ResourceAllocationInput {
            allocation_name: "app-db".to_string(),
            generated_name: "acme_test_app_db".to_string(),
        }],
    )?;
    database.mark_resource_allocation_ready(
        &project.id,
        "postgres",
        "8.0",
        "app-db",
        &env_context(&[("database", "acme_test_app_db")]),
    )?;

    Ok(())
}

fn seed_postgres_resource_context(paths: &PvPaths) -> Result<()> {
    seed_postgres_resource_context_for_track(paths, "8.0", "3306")
}

fn seed_postgres_resource_context_for_track(
    paths: &PvPaths,
    track: &str,
    port: &str,
) -> Result<()> {
    let mut database = Database::open(paths)?;
    seed_postgres_resource_context_for_track_in_database(&mut database, track, port)
}

fn seed_postgres_resource_context_in_database(database: &mut Database) -> Result<()> {
    seed_postgres_resource_context_for_track_in_database(database, "8.0", "3306")
}

fn seed_postgres_resource_context_for_track_in_database(
    database: &mut Database,
    track: &str,
    port: &str,
) -> Result<()> {
    database.record_managed_resource_track_env_context(
        "postgres",
        track,
        &env_context(&[
            ("host", "127.0.0.1"),
            ("password", "secret"),
            ("port", port),
            ("username", "root"),
        ]),
    )?;

    Ok(())
}

fn seed_manifest(paths: &PvPaths, default_track: &str) -> Result<()> {
    write_sensitive_file(
        &paths.downloads().join("manifest.json"),
        &test_manifest(default_track),
    )?;

    Ok(())
}

fn seed_local_ca(paths: &PvPaths) -> Result<GeneratedLocalCa> {
    let local_ca = platform::generate_local_ca()?;

    write_sensitive_file(&paths.ca_certificate(), &local_ca.certificate_pem)?;
    write_sensitive_file(&paths.ca_private_key(), &local_ca.private_key_pem)?;

    Ok(local_ca)
}

fn write_project_certificate_with_remaining_days(
    paths: &PvPaths,
    project: &ProjectRecord,
    local_ca: &GeneratedLocalCa,
    remaining_days: i64,
) -> Result<()> {
    let ca_key_pair = KeyPair::from_pem(&local_ca.private_key_pem)?;
    let issuer = Issuer::from_ca_cert_pem(&local_ca.certificate_pem, ca_key_pair)?;
    let primary_hostname = served_project_hostname(project)?;
    let mut params = CertificateParams::new(vec![primary_hostname.to_string()])?;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(remaining_days);
    params
        .distinguished_name
        .push(DnType::CommonName, primary_hostname);
    params.use_authority_key_identifier_extension = true;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let certificate = params.signed_by(&key_pair, &issuer)?;

    write_sensitive_file(
        &paths.project_tls_certificate(&project.id),
        &format!("{}{}", certificate.pem(), local_ca.certificate_pem),
    )?;
    write_sensitive_file(
        &paths.project_tls_private_key(&project.id),
        &key_pair.serialize_pem(),
    )?;

    Ok(())
}

fn served_project_hostname(project: &ProjectRecord) -> Result<&str> {
    project
        .primary_hostname
        .as_deref()
        .ok_or_else(|| anyhow!("expected Project `{}` to have a hostname", project.slug))
}

fn test_manifest(default_track: &str) -> String {
    json!({
        "schema_version": 1,
        "minimum_pv_version": "0.1.0",
        "resources": [
            {
                "name": "postgres",
                "default_track": default_track,
                "tracks": [
                    {
                        "name": "8.0",
                        "artifacts": [
                            {
                                "artifact_version": "8.0.42-pv1",
                                "upstream_version": "8.0.42",
                                "pv_build_revision": "pv1",
                                "platform": "darwin-arm64",
                                "url": "https://artifacts.example.test/postgres-8.0.42-pv1-darwin-arm64.tar.gz",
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
                                "artifact_version": "8.4.5-pv1",
                                "upstream_version": "8.4.5",
                                "pv_build_revision": "pv1",
                                "platform": "darwin-arm64",
                                "url": "https://artifacts.example.test/postgres-8.4.5-pv1-darwin-arm64.tar.gz",
                                "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                                "size": 12345,
                                "published_at": "2026-05-27T14:30:00Z"
                            }
                        ]
                    }
                ]
            },
            {
                "name": "php",
                "default_track": default_track,
                "tracks": [
                    {
                        "name": "8.0",
                        "artifacts": [
                            {
                                "artifact_version": "8.0.30-pv1",
                                "upstream_version": "8.0.30",
                                "pv_build_revision": "pv1",
                                "platform": "darwin-arm64",
                                "url": "https://artifacts.example.test/php-8.0.30-pv1-darwin-arm64.tar.gz",
                                "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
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
                                "sha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
                                "size": 12345,
                                "published_at": "2026-05-27T14:30:00Z"
                            }
                        ]
                    }
                ]
            }
        ]
    })
    .to_string()
}

fn env_context(entries: &[(&str, &str)]) -> EnvContextValues {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect::<BTreeMap<_, _>>()
}

fn read_project_config(project: &ProjectRecord) -> Result<String> {
    state::fs::read_to_string(&project.config_path).map_err(Into::into)
}

fn read_dotenv(project: &ProjectRecord) -> Result<String> {
    state::fs::read_to_string(&project.path.join(".env")).map_err(Into::into)
}

fn read_project_tls_files(paths: &PvPaths, project: &ProjectRecord) -> Result<(String, String)> {
    let certificate_pem = state::fs::read_to_string(&paths.project_tls_certificate(&project.id))?;
    let private_key_pem = state::fs::read_to_string(&paths.project_tls_private_key(&project.id))?;

    Ok((certificate_pem, private_key_pem))
}

fn assert_project_certificate_matches(
    certificate_pem: &str,
    private_key_pem: &str,
    primary_hostname: &str,
    local_ca: &GeneratedLocalCa,
) {
    assert!(
        platform::project_certificate_matches(
            certificate_pem,
            private_key_pem,
            primary_hostname,
            &local_ca.certificate_pem,
        ),
        "Project certificate should match the primary hostname and current local CA"
    );
}

fn certificate_pem_block_count(content: &str) -> usize {
    content.matches("-----BEGIN CERTIFICATE-----").count()
}

fn read_optional_dotenv(project: &ProjectRecord) -> Result<Option<String>> {
    match state::fs::read_to_string(&project.path.join(".env")) {
        Ok(content) => Ok(Some(content)),
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon Project env tests set fixture permissions directly"
)]
fn set_file_mode(path: &Utf8Path, mode: u32) -> Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;

    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon Project env tests inspect fixture permissions directly"
)]
fn mode_string(path: &Utf8Path) -> Result<String> {
    let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;

    Ok(format!("{mode:o}"))
}

fn latest_job(database: &Database, scope: &str) -> Result<JobRecord> {
    database
        .recent_jobs()?
        .into_iter()
        .find(|job| job.scope == scope)
        .ok_or_else(|| anyhow!("missing job for scope {scope}"))
}

fn assert_with_normalized_timestamps(
    name: &'static str,
    snapshot: impl std::fmt::Debug,
) -> Result<()> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.add_filter(r"project:[a-z0-9]{10}", "project:<project_id>");
    settings.add_filter(r"projects/[a-z0-9]{10}/", "projects/<project_id>/");
    settings.add_filter(
        r#"project_id: "[a-z0-9]{10}""#,
        r#"project_id: "<project_id>""#,
    );
    settings.add_filter(
        "id: \"[a-z0-9]{10}\",\n        slug:",
        "id: \"<project_id>\",\n        slug:",
    );
    settings.add_filter(r"Project `[a-z0-9]{10}`", "Project `<project_id>`");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
        Ok::<(), anyhow::Error>(())
    })
}

fn assert_with_normalized_timestamps_and_tempdir(
    name: &'static str,
    snapshot: impl std::fmt::Debug,
    tempdir: &Utf8Path,
) -> Result<()> {
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.add_filter(r"project:[a-z0-9]{10}", "project:<project_id>");
    settings.add_filter(r"projects/[a-z0-9]{10}/", "projects/<project_id>/");
    settings.add_filter(
        r#"project_id: "[a-z0-9]{10}""#,
        r#"project_id: "<project_id>""#,
    );
    settings.add_filter(
        "id: \"[a-z0-9]{10}\",\n        slug:",
        "id: \"<project_id>\",\n        slug:",
    );
    settings.add_filter(r"Project `[a-z0-9]{10}`", "Project `<project_id>`");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
        Ok::<(), anyhow::Error>(())
    })
}
