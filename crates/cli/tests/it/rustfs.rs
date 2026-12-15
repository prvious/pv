use std::net::TcpListener;
use std::process::ExitCode;

use crate::support::{TestEnvironment, run_pv};
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use state::{Database, PortRequest, PvPaths, RuntimeObservedStatus, RuntimeSubject};

#[test]
fn rustfs_open_reports_not_running_without_observed_runtime() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let environment = TestEnvironment::at(&home);

    let output = run_pv(&["rustfs:open"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(environment.opened_urls().is_empty());
    assert!(output.stderr.is_empty());
    assert_open_snapshot(
        "rustfs_open_reports_not_running_without_observed_runtime",
        output,
    );

    Ok(())
}

#[test]
fn rustfs_open_does_not_open_stale_observed_runtime() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::at(&home);
    let stale_console_port = pv_fake::port()?;
    seed_running_rustfs_console(&paths, stale_console_port)?;

    let output = run_pv(&["rustfs:open"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(environment.opened_urls().is_empty());
    assert!(output.stderr.is_empty());
    assert_open_snapshot("rustfs_open_does_not_open_stale_observed_runtime", output);

    Ok(())
}

#[test]
fn rustfs_open_aliases_open_live_console_port() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = PvPaths::for_home(home.clone());
    let environment = TestEnvironment::at(&home);
    let console_port = pv_fake::port()?;
    let _console = TcpListener::bind(("127.0.0.1", console_port))?;
    let console_url = format!("http://127.0.0.1:{console_port}");
    seed_running_rustfs_console(&paths, console_port)?;

    let rustfs_open = run_pv(&["rustfs:open"], &environment)?;
    let s3_open = run_pv(&["s3:open"], &environment)?;

    assert_eq!(rustfs_open.exit_code, ExitCode::SUCCESS);
    assert_eq!(s3_open.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        environment.opened_urls(),
        vec![console_url.clone(), console_url]
    );
    assert!(rustfs_open.stderr.is_empty());
    assert!(s3_open.stderr.is_empty());
    assert_open_snapshot(
        "rustfs_open_aliases_open_live_console_port",
        (rustfs_open, s3_open, environment.opened_urls()),
    );

    Ok(())
}

fn assert_open_snapshot(name: &'static str, snapshot: impl std::fmt::Debug) {
    let mut settings = insta::Settings::clone_current();
    settings.add_filter(
        r"http://127\.0\.0\.1:\d+",
        "http://127.0.0.1:<console_port>",
    );
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
    });
}

fn seed_running_rustfs_console(paths: &PvPaths, console_port: u16) -> anyhow::Result<()> {
    let mut database = Database::open(paths)?;

    database.assign_port(
        PortRequest::resource_port("rustfs", "1.0", "api", 19_090, 19_090, 19_090),
        |_| true,
    )?;
    database.assign_port(
        PortRequest::resource_port(
            "rustfs",
            "1.0",
            "console",
            console_port,
            console_port,
            console_port,
        ),
        |_| true,
    )?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::Resource {
            name: "rustfs".to_string(),
            track: "1.0".to_string(),
        },
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;

    Ok(())
}
