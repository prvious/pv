use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::support::run_pv;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use cli::Environment;
use insta::assert_debug_snapshot;
use state::{Database, ManagedResourceTrackInstallInput, PvPaths};

#[cfg(unix)]
#[path = "../../../daemon/tests/it/file_events.rs"]
mod file_events;

#[derive(Debug)]
struct TestEnvironment {
    home: PathBuf,
    current_dir: PathBuf,
    decorated: bool,
}

impl TestEnvironment {
    fn new(home: &Utf8Path) -> Self {
        Self {
            home: home.as_std_path().to_path_buf(),
            current_dir: home.as_std_path().to_path_buf(),
            decorated: false,
        }
    }

    fn decorated(mut self) -> Self {
        self.decorated = true;
        self
    }
}

impl Environment for TestEnvironment {
    fn inspect_low_ports(&self) -> Result<platform::LowPortInspection, platform::PlatformError> {
        Err(platform::PlatformError::PrivilegedHelperUnavailable)
    }

    fn var_os(&self, _key: &str) -> Option<OsString> {
        None
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.current_dir.clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from("/bin/pv"))
    }

    fn stdin_is_terminal(&self) -> bool {
        false
    }

    fn stdout_is_terminal(&self) -> bool {
        self.decorated
    }

    fn open_url(&self, _url: &str) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn logs_without_daemon_logs_suggests_setup_on_a_terminal() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let environment = TestEnvironment::new(&home).decorated();

    let output = run_pv(&["logs", "--no-color"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_defaults_to_daemon_sources() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::new(&home);
    write_log(&paths.logs().join("daemon.log"), "daemon one\ndaemon two\n")?;
    write_log(&paths.daemon_registration_stdout_log(), "stdout one\n")?;
    write_log(&paths.daemon_registration_stderr_log(), "stderr one\n")?;

    let output = run_pv(&["logs", "-n", "1"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    // Linux labels the same sources after systemd instead of launchd.
    let mut settings = insta::Settings::clone_current();
    settings.add_filter("systemd:", "launchd:");
    settings.bind(|| assert_debug_snapshot!(output));

    Ok(())
}

#[test]
fn logs_all_prefixes_initial_tail_when_only_one_file_exists() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::new(&home);
    write_log(&paths.logs().join("daemon.log"), "daemon ready\n")?;

    let output = run_pv(&["logs", "--all"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_debug_snapshot!(output);

    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn logs_tails_across_daemon_log_rotation_in_order() -> anyhow::Result<()> {
    platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(&home);
    let environment = TestEnvironment::new(&home);
    let older_archive = paths.logs().join("daemon-20000101-000000-000.log");
    write_log(&older_archive, "{\"event\":\"older_archive\"}\n")?;
    let marker = "{\"event\":\"before_rotation\"}";
    let padding = " ".repeat(10 * 1024 * 1024 - marker.len() - 2);
    write_log(&paths.daemon_log(), &format!("{marker}{padding}\n"))?;
    let original = state::fs::open_read_file(&paths.daemon_log())?
        .ok_or_else(|| anyhow::anyhow!("missing log fixture"))?;
    pv_fake::seed_dns_port(&paths)?;
    file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start_without_managed_resource_adapters(
        paths.clone(),
        crate::support::test_host()?,
    )
    .await?;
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
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let environment = TestEnvironment::new(&home);

    let output = run_pv(&["logs", "-n", "-1"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stdout.is_empty());
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_reports_missing_selected_source() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let environment = TestEnvironment::new(&home);

    let output = run_pv(&["logs", "--gateway"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_gateway_moves_from_combined_fallback_to_split_logs() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::new(&home);
    write_log(&paths.gateway_log(), "gateway one\ngateway two\n")?;

    let combined = run_pv(&["logs", "--gateway", "-n", "1"], &environment)?;

    assert_eq!(combined.exit_code, ExitCode::SUCCESS);
    assert!(combined.stderr.is_empty());

    write_log(&paths.gateway_supervisor_log(), "supervisor diagnostic\n")?;

    let supervisor_only = run_pv(&["logs", "--gateway", "-n", "1"], &environment)?;

    assert_eq!(supervisor_only.exit_code, ExitCode::SUCCESS);
    assert!(supervisor_only.stderr.is_empty());

    write_log(&paths.gateway_access_log(), "access request\n")?;
    write_log(&paths.gateway_error_log(), "caddy error\n")?;

    let split = run_pv(&["logs", "--gateway", "-n", "1"], &environment)?;

    assert_eq!(split.exit_code, ExitCode::SUCCESS);
    assert!(split.stderr.is_empty());
    assert_debug_snapshot!((combined, supervisor_only, split));

    Ok(())
}

#[test]
fn logs_gateway_tails_plain_rotated_access_and_error_logs() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::new(&home);
    let gateway_logs = paths.logs().join("gateway");
    write_log(
        &gateway_logs.join("access-20260827-120000-size.log"),
        "access plain old\naccess plain recent\n",
    )?;
    write_log(
        &gateway_logs.join("access.log.1"),
        "access generic rotated\n",
    )?;
    write_log(
        &paths.gateway_access_log(),
        "access active old\naccess active latest\n",
    )?;
    write_log(
        &gateway_logs.join("error-20260827-120000-size.log"),
        "error plain oldest\nerror plain middle\nerror plain recent\n",
    )?;
    write_log(
        &paths.gateway_error_log(),
        "error active old\nerror active latest\n",
    )?;

    let output = run_pv(&["logs", "--gateway", "-n", "4"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_worker_latest_uses_manifest_default_track() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::new(&home);
    let mut database = Database::open(&paths)?;
    database.record_global_php_default_track("8.3")?;
    write_file(
        &paths.downloads().join("manifest.json"),
        &manifest_with_default_track("php", ["8.3", "8.4"], "8.4"),
    )?;
    write_log(&paths.worker_log("8.4"), "worker ready\n")?;

    let output = run_pv(&["logs", "--worker", "latest"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_resource_alias_requires_track_when_ambiguous() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::new(&home);
    seed_installed_track(&paths, "postgres", "15")?;
    seed_installed_track(&paths, "postgres", "16")?;

    let output = run_pv(&["logs", "--resource", "pg"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stdout.is_empty());
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_resource_latest_resolves_manifest_default_track() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::new(&home);
    seed_installed_track(&paths, "postgres", "15")?;
    seed_installed_track(&paths, "postgres", "16")?;
    write_file(
        &paths.downloads().join("manifest.json"),
        &manifest_with_default_track("postgres", ["15", "16"], "16"),
    )?;
    write_log(&paths.resource_log("postgres", "16"), "postgres ready\n")?;

    let output = run_pv(
        &["logs", "--resource", "pg", "--track", "latest"],
        &environment,
    )?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stderr.is_empty());
    assert!(output.stdout.contains("postgres ready"));
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn logs_resource_filters_canonical_resources_and_aliases() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::new(&home);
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
        seed_installed_track(&paths, resource_name, track)?;
        write_log(
            &paths.resource_log(resource_name, track),
            &format!("{message}\n"),
        )?;
    }
    let mut outputs = BTreeMap::new();

    for (selector, _resource_name, _track, _message) in resources {
        let output = run_pv(&["logs", "--resource", selector], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(output.stderr.is_empty());
        outputs.insert(selector, output);
    }

    assert_debug_snapshot!(outputs);

    Ok(())
}

fn write_log(path: &Utf8Path, content: &str) -> anyhow::Result<()> {
    write_file(path, content)
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI logs tests create fixture files"
)]
fn write_file(path: &Utf8Path, content: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)?;

    Ok(())
}

fn seed_installed_track(paths: &PvPaths, resource_name: &str, track: &str) -> anyhow::Result<()> {
    let artifact_path = paths
        .resources()
        .join(resource_name)
        .join(track)
        .join("artifact");
    let mut database = Database::open(paths)?;
    database.record_managed_resource_tracks_desired_and_installed(&[
        ManagedResourceTrackInstallInput {
            resource_name,
            track,
            installed_version: "1.0.0",
            current_artifact_path: &artifact_path,
        },
    ])?;

    Ok(())
}

fn manifest_with_default_track(resource: &str, tracks: [&str; 2], default_track: &str) -> String {
    let [old, new] = tracks;
    format!(
        r#"{{
  "schema_version": 1,
  "minimum_pv_version": "0.0.0",
  "resources": [
    {{
      "name": "{resource}",
      "default_track": "{default_track}",
      "tracks": [
        {{
          "name": "{old}",
          "artifacts": [
            {{
              "artifact_version": "{old}.0-pv1",
              "upstream_version": "{old}.0",
              "pv_build_revision": "1",
              "platform": "any",
              "url": "https://artifacts.example.test/{resource}-{old}.tar.gz",
              "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
              "size": 15,
              "published_at": "2026-01-01T00:00:00Z"
            }}
          ]
        }},
        {{
          "name": "{new}",
          "artifacts": [
            {{
              "artifact_version": "{new}.0-pv1",
              "upstream_version": "{new}.0",
              "pv_build_revision": "1",
              "platform": "any",
              "url": "https://artifacts.example.test/{resource}-{new}.tar.gz",
              "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
              "size": 16,
              "published_at": "2026-01-01T00:00:00Z"
            }}
          ]
        }}
      ]
    }}
  ]
}}"#
    )
}
