#![cfg(target_os = "macos")]

use std::process::ExitCode;

use crate::support::diagnostics::diagnostic_home;
use crate::support::resource_cli::{REPORT_TRACKS, seed_installed_tracks};
use crate::support::{run_pv, seed_worktree_discovery, tempdir_settings};
use camino::Utf8Path;
use insta::{Settings, assert_debug_snapshot, assert_snapshot};
use pv_fake::write_fixture;
use state::testing::project_input;
use state::{
    Database, JobDiagnosticSubject, PortRequest, ProjectEnvObservedStatus,
    ProjectEnvObservedWarningInput, PvPaths, RuntimeObservedStatus, RuntimeSubject,
    WorktreeDiscoveryStatus,
};

#[test]
fn status_reports_disabled_daemon_without_setup() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    let output = run_pv(&["status"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert!(!state::fs::path_exists(paths.root()));
    assert_status_snapshot(
        "status_reports_disabled_daemon_without_setup",
        tempdir.path(),
        output,
    );

    environment.terminal_width.set(Some(100));
    let terminal_output = run_pv(&["status", "--no-color"], &environment)?;
    assert_eq!(terminal_output.exit_code, ExitCode::SUCCESS);
    assert!(terminal_output.stderr.is_empty());
    status_settings(tempdir.path()).bind(|| {
        assert_snapshot!(
            "status_reports_disabled_daemon_without_setup_on_a_terminal",
            terminal_output.stdout
        );
    });

    Ok(())
}

#[test]
fn status_fails_when_openssl_ca_is_missing() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    environment.seed_trusted_ca(&paths)?;
    environment.inspect_openssl_ca.set(true);

    let output = run_pv(&["status"], &environment)?;
    let json = run_pv(&["status", "--json"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert_eq!(json.exit_code, ExitCode::FAILURE);
    assert_status_snapshot(
        "status_fails_when_openssl_ca_is_missing",
        tempdir.path(),
        (output, json),
    );
    Ok(())
}

#[test]
fn status_reports_current_launch_agent_with_stale_socket_as_down() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    environment.seed_launch_agent(&paths)?;
    write_fixture(&paths.daemon_socket(), "")?;

    let output = run_pv(&["status"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stderr.is_empty());
    assert_status_snapshot(
        "status_reports_current_launch_agent_with_stale_socket_as_down",
        tempdir.path(),
        output,
    );

    Ok(())
}

#[test]
fn status_tracks_failure_repair_and_identical_recurrence() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    let mut database = Database::open(&paths)?;
    let job = database.start_job("reconcile", "project:acme")?;
    database.fail_job(&job.id, "Gateway failed to start")?;

    let failed = run_pv(&["status"], &environment)?;

    let repair = database.start_job("reconcile", "system")?;
    database.complete_job_with_coverage(
        &repair.id,
        "System reconciled",
        &[
            JobDiagnosticSubject::SystemReconciliation,
            JobDiagnosticSubject::Project {
                id: "acme".to_owned(),
            },
        ],
    )?;
    let healthy = run_pv(&["status"], &environment)?;

    let recurrence = database.start_job("reconcile", "project:acme")?;
    database.fail_job(&recurrence.id, "Gateway failed to start")?;
    let recurring = run_pv(&["status"], &environment)?;

    assert_eq!(failed.exit_code, ExitCode::FAILURE);
    assert_eq!(healthy.exit_code, ExitCode::SUCCESS);
    assert_eq!(recurring.exit_code, ExitCode::FAILURE);
    assert!(failed.stderr.is_empty());
    assert!(healthy.stderr.is_empty());
    assert!(recurring.stderr.is_empty());
    assert_status_snapshot(
        "status_tracks_failure_repair_and_identical_recurrence",
        tempdir.path(),
        (failed, healthy, recurring),
    );

    Ok(())
}

#[test]
fn status_reports_dns_repair_required_as_failure() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    environment.seed_trusted_ca(&paths)?;
    // PV has a DNS port, and the test environment's system resolver is missing.
    Database::open(&paths)?.assign_port(PortRequest::dns(35353, 35353, 35353), |_port| true)?;

    let output = run_pv(&["status"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stderr.is_empty());
    assert_status_snapshot(
        "status_reports_dns_repair_required_as_failure",
        tempdir.path(),
        output,
    );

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

        let output = run_pv(&["status"], &environment)?;

        assert_eq!(output.exit_code, exit_code, "{name}");
        assert!(output.stderr.is_empty(), "{name}");
        assert_status_snapshot(name, tempdir.path(), output);
        if worktree_discovery.is_some() {
            environment.terminal_width.set(Some(160));
            let decorated = run_pv(&["status", "--no-color"], &environment)?;
            // JSON stays plain even when stdout is a terminal.
            let json = run_pv(&["status", "--json"], &environment)?;
            assert_eq!(decorated.exit_code, exit_code, "{name}");
            assert_eq!(json.exit_code, exit_code, "{name}");
            let json: serde_json::Value = serde_json::from_str(&json.stdout)?;
            let mut settings = status_settings(tempdir.path());
            settings.add_filter(&project.id, "<project-id>");
            settings.bind(|| {
                assert_snapshot!(format!("{name}_decorated"), decorated.stdout);
                assert_debug_snapshot!(format!("{name}_json"), &json["worktree_discovery"]);
            });
        }
    }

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
            ProjectEnvObservedWarningInput {
                kind: "duplicate_key".to_string(),
                message: "APP_URL already exists outside the PV block".to_string(),
            },
            ProjectEnvObservedWarningInput {
                kind: "ignored_php_extension".to_string(),
                message: "ignored unsupported PHP extension `missing`".to_string(),
            },
            ProjectEnvObservedWarningInput {
                kind: "ignored_php_extension".to_string(),
                message: "ignored unsupported PHP extension `typo`".to_string(),
            },
        ],
    )?;

    let plain = run_pv(&["status"], &environment)?;
    let json = run_pv(&["status", "--json"], &environment)?;

    assert_eq!(plain.exit_code, ExitCode::SUCCESS);
    assert!(plain.stderr.is_empty());
    assert_eq!(json.exit_code, ExitCode::SUCCESS);
    assert!(json.stderr.is_empty());
    assert_status_snapshot(
        "status_prefers_ignored_php_extension_over_other_project_env_warnings",
        tempdir.path(),
        (plain, json),
    );

    Ok(())
}

#[test]
fn status_reports_runtime_and_resource_states() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    seed_resource_state(&paths)?;

    let plain = run_pv(&["status"], &environment)?;
    let json = run_pv(&["status", "--json"], &environment)?;
    environment.terminal_width.set(Some(120));
    let terminal = run_pv(&["status", "--no-color"], &environment)?;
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
    assert_status_snapshot(
        "status_reports_runtime_and_resource_states",
        tempdir.path(),
        plain,
    );
    assert_status_snapshot("status_json_redacts_secret_context", tempdir.path(), json);
    status_settings(tempdir.path()).bind(|| {
        assert_snapshot!("status_on_a_terminal", terminal.stdout);
    });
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
        RuntimeSubject::PhpWorker {
            php_track: "8.4".to_string(),
        },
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

fn assert_status_snapshot(name: &'static str, tempdir: &Utf8Path, snapshot: impl std::fmt::Debug) {
    status_settings(tempdir).bind(|| {
        assert_debug_snapshot!(name, snapshot);
    });
}

fn status_settings(tempdir: &Utf8Path) -> Settings {
    let mut settings = tempdir_settings(tempdir);
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings
}
