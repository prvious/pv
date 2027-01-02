#![cfg(target_os = "macos")]

use std::process::ExitCode;

use crate::support::daemon_fixture::{self, health_response};
use crate::support::diagnostics::{DiagnosticEnvironment, diagnostic_home};
use crate::support::{RunOutput, diagnostic_settings, seed_openssl_ca, seed_worktree_discovery};
use camino::Utf8Path;
use camino_tempfile::Utf8TempDir;
use insta::{Settings, assert_debug_snapshot, assert_snapshot};
use platform::{
    HELPER_PROTOCOL_VERSION, KeychainTrustResult, PRIVILEGED_HELPER_VERSION, ResolverFileState,
    SYSTEM_RESOLVER_TEST_PATH,
};
use state::testing::project_input;
use state::{
    Database, PortRequest, ProjectEnvObservedStatus, PvPaths, RuntimeObservedStatus,
    RuntimeSubject, WorktreeDiscoveryStatus,
};

#[test]
fn doctor_passes_when_required_checks_pass() -> anyhow::Result<()> {
    // A helper-only update can be newer than the version bundled with the CLI.
    let (tempdir, paths, environment) = configured_home("5.1.0")?;
    let output = with_healthy_daemon(&paths, &environment, &["doctor"])?;
    let json = with_healthy_daemon(&paths, &environment, &["doctor", "--json"])?;

    let _settings = doctor_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, json));

    Ok(())
}

#[test]
fn doctor_fails_with_repair_commands() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = configured_home(PRIVILEGED_HELPER_VERSION)?;
    let mut database = Database::open(&paths)?;
    let job = database.start_job("reconcile", "system")?;
    let port_conflict =
        "Port 80 is in use by another program; free it, then run `pv daemon:restart`.";
    database.fail_job(&job.id, port_conflict)?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::Gateway,
        RuntimeObservedStatus::Failed,
        Some(port_conflict),
    )?;

    let output = environment.run_read_only(&["doctor"])?;

    let _settings = doctor_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn doctor_on_a_terminal_groups_checks_with_repair_hints() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = configured_home(PRIVILEGED_HELPER_VERSION)?;
    // Wide enough that no detail wraps, so wrap points never depend on how
    // long this machine's temp path is.
    environment.terminal_width.set(Some(160));
    let healthy = with_healthy_daemon(&paths, &environment, &["doctor", "--no-color"])?;
    let mut database = Database::open(&paths)?;
    let job = database.start_job("reconcile", "system")?;
    database.fail_job(&job.id, "Gateway failed to start")?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::Gateway,
        RuntimeObservedStatus::Degraded,
        Some("Gateway restarted twice"),
    )?;
    let failing = environment.run_read_only(&["doctor", "--no-color"])?;

    assert_eq!(healthy.exit_code, ExitCode::SUCCESS);
    assert_eq!(failing.exit_code, ExitCode::FAILURE);
    assert!(healthy.stderr.is_empty());
    assert!(failing.stderr.is_empty());
    doctor_settings(tempdir.path()).bind(|| {
        assert_snapshot!("doctor_on_a_terminal_healthy", healthy.stdout);
        assert_snapshot!("doctor_on_a_terminal_failing", failing.stdout);
    });

    Ok(())
}

#[test]
fn doctor_fails_one_check_and_continues_the_others() -> anyhow::Result<()> {
    type BreakCheck = fn(&DiagnosticEnvironment, &PvPaths) -> anyhow::Result<()>;
    let cases: [(&'static str, BreakCheck); 13] = [
        (
            "doctor_fails_when_a_state_directory_is_shared",
            |_, paths| {
                pv_fs::set_mode(paths.config(), 0o755)?;
                Ok(())
            },
        ),
        ("doctor_reports_a_file_blocking_setup", |_, paths| {
            fs_err::remove_dir(paths.composer())?;
            // A system file also has the wrong owner, but changing ownership cannot fix its type.
            state::fs::symlink_file(Utf8Path::new("/bin/sh"), paths.composer())?;
            Ok(())
        }),
        ("doctor_reports_a_broken_state_symlink", |_, paths| {
            fs_err::remove_dir(paths.composer())?;
            state::fs::symlink_file(&paths.home().join("missing"), paths.composer())?;
            assert!(state::fs::ensure_layout(paths).is_err());
            Ok(())
        }),
        (
            "doctor_fails_when_system_resolver_is_missing",
            |environment, _paths| {
                environment.resolver.replace(ResolverFileState::Missing {
                    path: SYSTEM_RESOLVER_TEST_PATH.into(),
                });
                Ok(())
            },
        ),
        (
            "doctor_fails_when_system_ca_trust_is_missing",
            |environment, _paths| {
                environment.trusted_certificates.borrow_mut().clear();
                Ok(())
            },
        ),
        (
            "doctor_fails_when_openssl_ca_is_missing",
            |environment, _paths| {
                environment.inspect_openssl_ca.set(true);
                Ok(())
            },
        ),
        (
            "doctor_reports_openssl_ca_still_present_after_keychain_untrust",
            |environment, paths| {
                environment.inspect_openssl_ca.set(true);
                environment.trusted_certificates.borrow_mut().clear();
                seed_openssl_ca(&environment.openssl_ca_directory, &paths.ca_certificate())?;
                Ok(())
            },
        ),
        (
            "doctor_reports_openssl_ca_still_present_after_keychain_trust_is_narrowed",
            |environment, paths| {
                environment.inspect_openssl_ca.set(true);
                environment.custom_macos_ca_trust.set(true);
                seed_openssl_ca(&environment.openssl_ca_directory, &paths.ca_certificate())?;
                Ok(())
            },
        ),
        (
            "doctor_recommends_untrust_when_keychain_trust_is_denied",
            |environment, _paths| {
                for certificate in environment.trusted_certificates.borrow_mut().iter_mut() {
                    certificate.trust = KeychainTrustResult::Deny;
                }
                Ok(())
            },
        ),
        (
            "doctor_reports_missing_helper_and_continues_other_checks",
            |environment, _paths| {
                environment.helper_version.set(None);
                Ok(())
            },
        ),
        (
            "doctor_flags_helper_version_that_differs_from_release_metadata",
            |environment, _paths| {
                environment.helper_version.set(Some("5.1.0"));
                Ok(())
            },
        ),
        (
            "doctor_reports_cross_account_helper_recovery",
            |environment, _paths| {
                environment.helper_authentication_error.set(true);
                Ok(())
            },
        ),
        (
            "doctor_reports_stale_openssl_ca_alongside_current_trust",
            |environment, paths| {
                environment.inspect_openssl_ca.set(true);
                let current =
                    seed_openssl_ca(&environment.openssl_ca_directory, &paths.ca_certificate())?;
                let stale = platform::generate_local_ca()?;
                state::fs::write_sensitive_file(
                    &current.with_extension("1"),
                    &stale.certificate_pem,
                )?;
                Ok(())
            },
        ),
    ];

    let mut reports = Vec::new();
    for (name, break_check) in cases {
        let (tempdir, paths, environment) = configured_home(PRIVILEGED_HELPER_VERSION)?;
        let healthy = with_healthy_daemon(&paths, &environment, &["doctor"])?;
        break_check(&environment, &paths)?;
        let config_mode = pv_fs::file_mode(paths.config())?;
        let output = with_healthy_daemon(&paths, &environment, &["doctor"])?;

        assert_eq!(pv_fs::file_mode(paths.config())?, config_mode, "{name}");
        assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
        assert!(output.stderr.is_empty(), "{name}");
        // Only the broken check's row is replaced.
        let replaced = healthy
            .stdout
            .lines()
            .filter(|line| line.starts_with('[') && !output.stdout.contains(line));
        assert_eq!(replaced.count(), 1, "{name}");
        // Every line that differs from the healthy report.
        reports.push(format!("\n{name}"));
        for line in output.stdout.lines() {
            if !healthy.stdout.lines().any(|healthy| healthy == line) {
                reports.push(line.replace(tempdir.path().as_str(), "<tempdir>"));
            }
        }
    }
    let mut settings = Settings::clone_current();
    settings.add_filter(r"[0-9a-f]{64}", "<fingerprint>");
    settings.bind(|| assert_snapshot!(reports.join("\n")));

    Ok(())
}

#[test]
fn doctor_warnings_do_not_fail() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = configured_home(PRIVILEGED_HELPER_VERSION)?;
    state::fs::remove_file_if_exists(&paths.downloads().join("manifest.json"))?;
    let mut database = Database::open(&paths)?;
    // A fixed checkout with spaces makes the wrapped report independent of TMPDIR.
    let checkout = Utf8Path::new("/fixture/teams/web/projects/a long main checkout").to_path_buf();
    let project = database
        .link_project(project_input(&checkout, "app.test", None))?
        .project;
    database.record_project_env_observed_snapshot(
        &project.id,
        ProjectEnvObservedStatus::Rendered,
        None,
        &[],
    )?;

    for (name, status, exit_code) in [
        (
            "doctor_warnings_do_not_fail",
            WorktreeDiscoveryStatus::Partial,
            ExitCode::SUCCESS,
        ),
        (
            "doctor_fails_for_blocked_worktree_discovery",
            WorktreeDiscoveryStatus::Blocked,
            ExitCode::FAILURE,
        ),
    ] {
        seed_worktree_discovery(&mut database, &project, status)?;
        let run = |args: &[&str]| with_healthy_daemon(&paths, &environment, args);
        environment.terminal_width.set(None);
        let plain = run(&["doctor"])?;
        environment.terminal_width.set(Some(160));
        let decorated = run(&["doctor", "--no-color"])?;
        let json = run(&["doctor", "--json"])?;
        for output in [&plain, &decorated, &json] {
            assert_eq!(output.exit_code, exit_code, "{name}");
            assert!(output.stderr.is_empty());
        }
        let _settings = doctor_settings(tempdir.path()).bind_to_scope();
        assert_debug_snapshot!(name, plain);
        let json: serde_json::Value = serde_json::from_str(&json.stdout)?;
        let checks = json["sections"][2]["checks"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing daemon checks"))?;
        let worktrees = checks
            .iter()
            .filter(|check| check["name"] == "Worktree discovery")
            .collect::<Vec<_>>();
        let (_, daemon) = decorated.stdout.split_once("DAEMON & JOBS\n").unwrap();
        assert_snapshot!(format!("{name}_decorated"), daemon);
        assert_debug_snapshot!(format!("{name}_json"), worktrees);
        if status == WorktreeDiscoveryStatus::Partial {
            environment.terminal_width.set(Some(42));
            let narrow = run(&["doctor", "--no-color"])?;
            let worktrees = narrow
                .stdout
                .lines()
                .skip_while(|line| !line.starts_with("⚠  Worktree discovery"))
                .collect::<Vec<_>>()
                .join("\n");
            assert_snapshot!("doctor_worktree_discovery_narrow", worktrees);
        }
    }

    Ok(())
}

#[test]
fn doctor_is_read_only() -> anyhow::Result<()> {
    let (tempdir, paths, environment) = diagnostic_home()?;

    let output = environment.run_read_only(&["doctor"])?;

    assert!(!paths.root().exists());
    let _settings = doctor_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(output);

    Ok(())
}

fn configured_home(
    helper_version: &'static str,
) -> anyhow::Result<(Utf8TempDir, PvPaths, DiagnosticEnvironment)> {
    let (directory, paths, environment) = diagnostic_home()?;
    Database::open(&paths)?.assign_port(PortRequest::dns(35353), |_port| true)?;
    environment.seed_launch_agent(&paths)?;
    environment.resolver.replace(ResolverFileState::Current {
        path: SYSTEM_RESOLVER_TEST_PATH.into(),
        port: 35353,
    });
    environment.seed_trusted_ca(&paths)?;
    environment.helper_version.set(Some(helper_version));
    let release_helper = paths.app_release_helper(env!("CARGO_PKG_VERSION"));
    state::fs::write_sensitive_file(&release_helper, "pv helper\n")?;
    state::fs::write_sensitive_file(
        &release_helper.with_file_name("pv-helper.json"),
        &serde_json::json!({
            "version": helper_version,
            "protocol_version": HELPER_PROTOCOL_VERSION,
            "sha256": "a".repeat(64),
        })
        .to_string(),
    )?;
    state::fs::write_sensitive_file(&paths.downloads().join("manifest.json"), "{}")?;
    Ok((directory, paths, environment))
}

fn with_healthy_daemon(
    paths: &PvPaths,
    environment: &DiagnosticEnvironment,
    args: &[&str],
) -> anyhow::Result<RunOutput> {
    daemon_fixture::serve(
        paths,
        1,
        || environment.run_read_only(args),
        |_| Ok(health_response()),
    )
}

fn doctor_settings(tempdir: &Utf8Path) -> Settings {
    let mut settings = diagnostic_settings(tempdir);
    settings.add_filter(r"job_[0-9]+", "<job-id>");
    settings.add_filter(r"[0-9a-f]{64}", "<fingerprint>");
    // Keeps a new migration from changing every doctor snapshot.
    settings.add_filter(
        r"\b[1-9][0-9]* migrations applied",
        "<count> migrations applied",
    );
    settings
}
