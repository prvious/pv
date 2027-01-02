use std::os::unix::net::UnixListener;
use std::process::ExitCode;

use crate::support::resource_cli::seed_installed_tracks;
use crate::support::{cli_home, run_pv, start_offline_daemon};
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_fake::write_fixture;
use resources::testing::{
    FixtureArtifact, manifest_resource, manifest_track, manifest_with_resources,
};
use state::Database;

#[test]
fn logs_without_daemon_logs_suggests_setup_on_a_terminal() -> anyhow::Result<()> {
    let (_tempdir, _paths, environment) = cli_home()?;
    let environment = environment.on_terminal(80);

    let output = run_pv(&["logs", "--no-color"], &environment)?;

    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_defaults_to_daemon_sources() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    write_fixture(&paths.logs().join("daemon.log"), "daemon one\ndaemon two\n")?;
    write_fixture(&paths.daemon_registration_stdout_log(), "stdout one\n")?;
    write_fixture(&paths.daemon_registration_stderr_log(), "stderr one\n")?;

    let output = run_pv(&["logs", "-n", "1"], &environment)?;

    // Linux labels the same sources after systemd instead of launchd.
    let mut settings = insta::Settings::clone_current();
    settings.add_filter("systemd:", "launchd:");
    settings.bind(|| assert_debug_snapshot!(output));

    Ok(())
}

#[test]
fn logs_all_prefixes_initial_tail_when_only_one_file_exists() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    write_fixture(&paths.logs().join("daemon.log"), "daemon ready\n")?;

    let output = run_pv(&["logs", "--all"], &environment)?;

    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_color_the_source_prefix_but_never_the_body() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let environment = environment.on_terminal(80);
    let bodies =
        "error: refused\n{\"level\":\"fatal\"}\n\u{1b}[31mnot PV color\u{1b}[0m [Warning]\n";
    write_fixture(&paths.worker_log("8.3"), bodies)?;
    write_fixture(&paths.gateway_error_log(), bodies)?;

    let single = run_pv(&["logs", "--worker", "8.3"], &environment)?;
    let combined = run_pv(&["logs", "--gateway"], &environment)?;

    assert_eq!(single.stdout, bodies);
    assert_snapshot!(combined.stdout.replace('\u{1b}', "␛"));

    Ok(())
}

#[tokio::test]
async fn logs_tails_across_daemon_log_rotation_in_order() -> anyhow::Result<()> {
    platform::clock::install_fake_for_test();
    let (_tempdir, paths, environment) = cli_home()?;
    let older_archive = paths.logs().join("daemon-20000101-000000-000.log");
    write_fixture(&older_archive, "{\"event\":\"older_archive\"}\n")?;
    let marker = "{\"event\":\"before_rotation\"}";
    let padding = " ".repeat(10 * 1024 * 1024 - marker.len() - 2);
    write_fixture(&paths.daemon_log(), &format!("{marker}{padding}\n"))?;
    let original = state::fs::open_read_file(&paths.daemon_log())?
        .ok_or_else(|| anyhow::anyhow!("missing log fixture"))?;
    let daemon = start_offline_daemon(&paths).await?;
    daemon.shutdown().await?;

    // A reader still holding the old file can finish reading it after the rename.
    assert!(original.metadata()?.len() >= 10 * 1024 * 1024);
    assert_eq!(state::fs::read_dir_paths(paths.logs())?.len(), 3);
    // Startup can queue a job before shutdown. Include every active line and three archived ones.
    let active = state::fs::read_to_string(&paths.daemon_log())?;
    let line_count = (active.lines().count() + 3).to_string();
    let output = run_pv(&["logs", "-n", &line_count], &environment)?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    let events = output
        .stdout
        .lines()
        .map(|line| -> anyhow::Result<_> {
            let body = line
                .strip_prefix("daemon | ")
                .ok_or_else(|| anyhow::anyhow!("missing daemon log prefix"))?;
            let record: serde_json::Value = serde_json::from_str(body)?;
            Ok(record["event"].clone())
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let [older, before, started, .., stopped] = events.as_slice() else {
        anyhow::bail!("missing daemon events in {events:?}");
    };
    assert_eq!(
        [older, before, started, stopped],
        [
            "older_archive",
            "before_rotation",
            "daemon_started",
            "daemon_stopped"
        ]
    );

    Ok(())
}

#[test]
fn logs_rejects_negative_lines() -> anyhow::Result<()> {
    let (_tempdir, _paths, environment) = cli_home()?;

    let output = run_pv(&["logs", "-n", "-1"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::from(2));

    Ok(())
}

#[test]
fn logs_reports_missing_selected_source() -> anyhow::Result<()> {
    let (_tempdir, _paths, environment) = cli_home()?;

    let output = run_pv(&["logs", "--gateway"], &environment)?;

    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_gateway_shows_access_error_then_supervisor() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    write_fixture(&paths.gateway_supervisor_log(), "supervisor diagnostic\n")?;
    write_fixture(&paths.gateway_access_log(), "access request\n")?;
    write_fixture(&paths.gateway_error_log(), "caddy error\n")?;

    let output = run_pv(&["logs", "--gateway", "-n", "1"], &environment)?;

    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_zero_lines_does_not_open_the_active_log() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    state::fs::ensure_user_dir(paths.logs())?;
    // A socket makes an unwanted open fail immediately instead of blocking on a pipe.
    let _listener = UnixListener::bind(paths.daemon_log())?;

    let output = run_pv(&["logs", "-n", "0"], &environment)?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn logs_tail_handles_split_characters_and_stops_at_the_last_needed_archive() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let logs = paths.logs();
    // Reading this older archive would fail. All requested lines are available without it.
    state::fs::ensure_user_dir(&logs.join("daemon-20260826-120000-000.log"))?;
    let long = "雪".repeat(24_000);
    write_fixture(
        &logs.join("daemon-20260827-120000-000.log"),
        &format!("older\n{long}\r\n\n"),
    )?;
    write_fixture(&logs.join("daemon.log"), "active\r\nlast")?;
    for (count, expected) in [
        ("1", "daemon | last\n".to_owned()),
        (
            "3",
            "daemon | \ndaemon | active\r\ndaemon | last\n".to_owned(),
        ),
        (
            "4",
            format!("daemon | {long}\r\ndaemon | \ndaemon | active\r\ndaemon | last\n"),
        ),
    ] {
        let output = run_pv(&["logs", "-n", count], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_eq!(output.stdout, expected);
    }
    Ok(())
}

#[test]
fn logs_gateway_tails_plain_rotated_access_and_error_logs() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let gateway_logs = paths.logs().join("gateway");
    write_fixture(
        &gateway_logs.join("access-20260827-120000-size.log"),
        "access plain old\naccess plain recent\n",
    )?;
    write_fixture(
        &gateway_logs.join("access-20260827-130000-size.log"),
        "access rotated again\n",
    )?;
    write_fixture(
        &paths.gateway_access_log(),
        "access active old\naccess active latest\n",
    )?;
    write_fixture(
        &gateway_logs.join("error-20260827-120000-size.log"),
        "error plain oldest\nerror plain middle\nerror plain recent\n",
    )?;
    write_fixture(
        &paths.gateway_error_log(),
        "error active old\nerror active latest\n",
    )?;

    let output = run_pv(&["logs", "--gateway", "-n", "4"], &environment)?;

    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_worker_latest_uses_manifest_default_track() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let mut database = Database::open(&paths)?;
    database.record_global_php_default_track("8.3")?;
    write_fixture(
        &paths.downloads().join("manifest.json"),
        &manifest_with_default_track("php", "8.3", "8.4"),
    )?;
    write_fixture(&paths.worker_log("8.4"), "worker ready\n")?;

    let output = run_pv(&["logs", "--worker", "latest"], &environment)?;

    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_resource_alias_requires_track_when_ambiguous() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    seed_installed_tracks(
        &paths,
        [("postgres", "15", "1.0.0"), ("postgres", "16", "1.0.0")],
    )?;

    let output = run_pv(&["logs", "--resource", "pg"], &environment)?;

    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_resource_latest_resolves_manifest_default_track() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    seed_installed_tracks(
        &paths,
        [("postgres", "15", "1.0.0"), ("postgres", "16", "1.0.0")],
    )?;
    write_fixture(
        &paths.downloads().join("manifest.json"),
        &manifest_with_default_track("postgres", "15", "16"),
    )?;
    write_fixture(&paths.resource_log("postgres", "16"), "postgres ready\n")?;

    let output = run_pv(
        &["logs", "--resource", "pg", "--track", "latest"],
        &environment,
    )?;

    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_resource_filters_canonical_resources_and_aliases() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let resources = [
        ("mysql", "mysql", "8.0", "mysql ready"),
        ("postgres", "postgres", "16", "postgres ready"),
        ("pg", "postgres", "16", "postgres ready"),
        ("redis", "redis", "7", "redis ready"),
        ("mailpit", "mailpit", "1", "mailpit ready"),
        ("mail", "mailpit", "1", "mailpit ready"),
        ("rustfs", "rustfs", "1", "rustfs ready"),
        ("s3", "rustfs", "1", "rustfs ready"),
    ];
    for (_selector, resource_name, track, message) in resources {
        seed_installed_tracks(&paths, [(resource_name, track, "1.0.0")])?;
        write_fixture(
            &paths.resource_log(resource_name, track),
            &format!("{message}\n"),
        )?;
    }

    for (selector, _resource_name, _track, message) in resources {
        let output = run_pv(&["logs", "--resource", selector], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, format!("{message}\n"), "{selector}");
    }

    Ok(())
}

fn manifest_with_default_track(resource: &str, older: &str, default: &str) -> String {
    let tracks = [older, default].map(|track| {
        let version = format!("{track}.0-pv1");
        let artifact = FixtureArtifact::new(resource, &version, "any");
        manifest_track(track, &[&artifact])
    });
    manifest_with_resources(&[manifest_resource(resource, default, tracks.into())])
}
