#![cfg(target_os = "macos")]

use std::process::ExitCode;
use std::time::SystemTime;

use crate::support::diagnostics::diagnostic_home;
use crate::support::resource_cli::{REPORT_TRACKS, seed_installed_tracks};
use crate::support::{diagnostic_settings, seed_worktree_discovery};
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_fake::write_fixture;
use state::testing::{execute_batch, project_input, worktree_input};
use state::{
    Database, JobDiagnosticSubject, PortRequest, ProjectEnvObservedStatus, ProjectEnvWarning,
    ProjectMode, PvPaths, RuntimeObservedStatus, RuntimeSubject, WorktreeDiscoveryStatus,
};

#[test]
fn status_reports_disabled_daemon_without_setup() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    let output = environment.run_read_only(&["status"])?;

    assert!(!paths.root().exists());
    let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(output);

    environment.terminal_width.set(Some(100));
    let terminal_output = environment.run_read_only(&["status", "--no-color"])?;
    assert_eq!(terminal_output.exit_code, ExitCode::SUCCESS);
    assert!(terminal_output.stderr.is_empty());
    assert_snapshot!(
        "status_reports_disabled_daemon_without_setup_on_a_terminal",
        terminal_output.stdout
    );

    Ok(())
}

/// As after an update while the daemon is disabled.
#[test]
fn status_reads_a_database_the_daemon_has_yet_to_migrate() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = diagnostic_home()?;
    let mut database = Database::open(&paths)?;
    let current = environment.run_read_only(&["status"])?;

    execute_batch(
        &mut database,
        "DROP TABLE cleanup_delay; DELETE FROM pv_migrations WHERE version >= 21;",
    )?;
    assert_eq!(environment.run_read_only(&["status"])?, current);

    Ok(())
}

#[test]
fn status_fails_when_openssl_ca_is_missing() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    environment.seed_trusted_ca(&paths)?;
    environment.inspect_openssl_ca.set(true);

    let output = environment.run_read_only(&["status"])?;
    let json = environment.run_read_only(&["status", "--json"])?;

    let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, json));
    Ok(())
}

#[test]
fn status_reports_current_launch_agent_with_stale_socket_as_down() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    environment.seed_launch_agent(&paths)?;
    write_fixture(&paths.daemon_socket(), "")?;

    let output = environment.run_read_only(&["status"])?;

    let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn status_tracks_failure_repair_and_identical_recurrence() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    let mut database = Database::open(&paths)?;
    let job = database.start_job("reconcile", "system")?;
    database.fail_job(&job.id, "Gateway failed to start")?;

    let failed = environment.run_read_only(&["status"])?;

    let repair = database.start_job("reconcile", "system")?;
    database.finish_job(
        &repair.id,
        Ok("System reconciled"),
        &[JobDiagnosticSubject::SystemReconciliation],
    )?;
    let healthy = environment.run_read_only(&["status"])?;

    let recurrence = database.start_job("reconcile", "system")?;
    database.fail_job(&recurrence.id, "Gateway failed to start")?;
    let recurring = environment.run_read_only(&["status"])?;

    let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((failed, healthy, recurring));

    Ok(())
}

#[test]
fn status_reports_dns_repair_required_as_failure() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    environment.seed_trusted_ca(&paths)?;
    // PV has a DNS port, and the test environment's system resolver is missing.
    Database::open(&paths)?.assign_port(PortRequest::dns(35353), |_port| true)?;

    let output = environment.run_read_only(&["status"])?;

    let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn status_exit_code_follows_project_env_and_worktree_discovery() -> anyhow::Result<()> {
    let cases = [
        (
            "status_reports_project_env_failures_as_failure",
            ProjectEnvObservedStatus::Failed,
            Some("missing required env placeholder"),
            None,
            ExitCode::FAILURE,
        ),
        (
            "status_reports_pending_project_env_as_success",
            ProjectEnvObservedStatus::Pending,
            Some("waiting for reconciliation"),
            None,
            ExitCode::SUCCESS,
        ),
        (
            "status_warns_about_skipped_worktrees",
            ProjectEnvObservedStatus::Rendered,
            None,
            Some(WorktreeDiscoveryStatus::Partial),
            ExitCode::SUCCESS,
        ),
        (
            "status_fails_for_blocked_worktree_discovery",
            ProjectEnvObservedStatus::Rendered,
            None,
            Some(WorktreeDiscoveryStatus::Blocked),
            ExitCode::FAILURE,
        ),
    ];

    for (name, status, message, worktree_discovery, exit_code) in cases {
        let (tempdir, paths, environment) = diagnostic_home()?;
        let project_path = tempdir.path().join("project");
        let mut database = Database::open(&paths)?;
        let project = database
            .link_project(project_input(&project_path, "app.test", Some("8.4")))?
            .project;
        database.record_project_env_observed_snapshot(&project.id, status, message, &[])?;
        if let Some(discovery) = worktree_discovery {
            seed_worktree_discovery(&mut database, &project, discovery)?;
        }

        let output = environment.run_read_only(&["status"])?;

        assert_eq!(output.exit_code, exit_code, "{name}");
        let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
        assert_debug_snapshot!(name, output);
        if worktree_discovery.is_some() {
            environment.terminal_width.set(Some(160));
            let decorated = environment.run_read_only(&["status", "--no-color"])?;
            // JSON stays plain even when stdout is a terminal.
            let json = environment.run_read_only(&["status", "--json"])?;
            assert_eq!(decorated.exit_code, exit_code, "{name}");
            assert_eq!(json.exit_code, exit_code, "{name}");
            let json: serde_json::Value = serde_json::from_str(&json.stdout)?;
            let mut settings = insta::Settings::clone_current();
            settings.add_filter(&project.id, "<project-id>");
            let (_, discovery) = decorated.stdout.split_once("PROJECTS\n").unwrap();
            settings.bind(|| {
                assert_snapshot!(format!("{name}_decorated"), discovery);
                assert_debug_snapshot!(format!("{name}_json"), &json["worktree_discovery"]);
            });
        }
    }

    Ok(())
}

#[test]
fn status_says_when_a_missing_project_is_removed() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;
    let mut database = Database::open(&paths)?;
    let source = database
        .link_project(project_input(
            &tempdir.path().join("acme"),
            "acme.test",
            None,
        ))?
        .project;
    let path = tempdir.path().join("worktrees/feat");
    let input = worktree_input(&source, "w1", &path, ProjectMode::Served);
    let worktree = database.link_discovered_project(input)?;
    for project in [&source, &worktree] {
        database.record_missing_since(&project.id, Some(SystemTime::UNIX_EPOCH.into()))?;
        database.record_project_env_observed_snapshot(
            &project.id,
            ProjectEnvObservedStatus::Failed,
            Some("No such file or directory"),
            &[],
        )?;
    }

    let missing = environment.run_read_only(&["status"])?;
    let json = environment.run_read_only(&["status", "--json"])?;
    let json: serde_json::Value = serde_json::from_str(&json.stdout)?;
    let message = json["projects"][1]["message"].as_str().unwrap();
    assert!(
        message.contains(" after 1970-01-01T00:15:00Z "),
        "{message}"
    );
    // The daemon hasn't looked again yet, but the folders are back.
    for project in [&source, &worktree] {
        state::fs::ensure_user_dir(&project.path)?;
    }
    let returned = environment.run_read_only(&["status"])?;

    let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((missing, returned));

    Ok(())
}

#[test]
fn status_prefers_ignored_php_extension_over_other_project_env_warnings() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;
    let project_path = tempdir.path().join("project");
    let mut database = Database::open(&paths)?;
    let project = database
        .link_project(project_input(&project_path, "app.test", Some("8.4")))?
        .project;
    database.record_project_env_observed_snapshot(
        &project.id,
        ProjectEnvObservedStatus::Warning,
        Some("Project runtime has warnings"),
        &[
            ProjectEnvWarning {
                kind: "duplicate_key".to_string(),
                message: "APP_URL already exists outside the PV block".to_string(),
            },
            ProjectEnvWarning {
                kind: "ignored_php_extension".to_string(),
                message: "ignored unsupported PHP extension `missing`".to_string(),
            },
            ProjectEnvWarning {
                kind: "ignored_php_extension".to_string(),
                message: "ignored unsupported PHP extension `typo`".to_string(),
            },
        ],
    )?;

    let plain = environment.run_read_only(&["status"])?;
    let json = environment.run_read_only(&["status", "--json"])?;

    let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((plain, json));

    Ok(())
}

#[test]
fn status_reports_runtime_and_resource_states() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    seed_resource_state(&paths)?;

    let plain = environment.run_read_only(&["status"])?;
    let json = environment.run_read_only(&["status", "--json"])?;
    environment.terminal_width.set(Some(120));
    let terminal = environment.run_read_only(&["status", "--no-color"])?;
    for output in [&plain, &json, &terminal] {
        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(output.stderr.is_empty());
        for secret in [
            "root-secret",
            "postgres-secret",
            "redis-secret",
            "rustfs-secret",
        ] {
            assert!(!output.stdout.contains(secret));
        }
    }
    let _settings = diagnostic_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(plain);
    assert_debug_snapshot!("status_json_redacts_secret_context", json);
    assert_snapshot!("status_on_a_terminal", terminal.stdout);
    Ok(())
}

fn seed_resource_state(paths: &PvPaths) -> anyhow::Result<()> {
    let mut database = seed_installed_tracks(paths, REPORT_TRACKS)?;
    for (name, track, values) in [
        (
            "mysql",
            "8.0",
            &[
                ("host", "127.0.0.1"),
                ("password", "root-secret"),
                ("port", "3306"),
                ("username", "root"),
            ][..],
        ),
        (
            "postgres",
            "16",
            &[
                ("host", "127.0.0.1"),
                ("password", "postgres-secret"),
                ("port", "5432"),
                ("username", "postgres"),
            ][..],
        ),
        (
            "redis",
            "7",
            &[
                ("host", "127.0.0.1"),
                ("password", "redis-secret"),
                ("port", "6379"),
            ][..],
        ),
        (
            "rustfs",
            "1",
            &[
                ("access_key", "rustfs-access"),
                ("endpoint", "http://127.0.0.1:9000"),
                ("secret_key", "rustfs-secret"),
            ][..],
        ),
    ] {
        let context = values
            .iter()
            .map(|&(key, value)| (key.to_string(), value.to_string()))
            .collect();
        database.record_managed_resource_track_env_context(name, track, &context)?;
    }
    for (name, track) in [
        ("mysql", "8.0"),
        ("redis", "7"),
        ("mailpit", "1"),
        ("rustfs", "1"),
    ] {
        database.record_runtime_observed_snapshot(
            RuntimeSubject::resource(name, track),
            RuntimeObservedStatus::Running,
            Some("Managed Resource runtime is ready"),
        )?;
    }
    database.record_runtime_observed_snapshot(
        RuntimeSubject::php_worker("8.4"),
        RuntimeObservedStatus::Running,
        Some("PHP worker is ready"),
    )?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("postgres", "16"),
        RuntimeObservedStatus::Failed,
        Some("Cannot prove Postgres stopped. Restart your computer, then run `pv setup`."),
    )?;
    let job = database.start_job("reconcile", "resource:redis:7")?;
    database.fail_job(&job.id, "Redis failed readiness")?;

    Ok(())
}
