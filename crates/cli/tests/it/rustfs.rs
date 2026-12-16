use std::net::TcpListener;

use crate::support::{cli_home, run_pv};
use insta::{Settings, assert_debug_snapshot};
use state::{Database, PortRequest, RuntimeObservedStatus, RuntimeSubject};

#[test]
fn rustfs_open_aliases_open_live_console_port() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = cli_home()?;
    let snapshot = run_pv(&["rustfs:open"], &environment)?;
    assert_debug_snapshot!(
        "rustfs_open_reports_not_running_without_observed_runtime",
        snapshot
    );
    assert!(environment.opened_urls().is_empty());

    let [api, stale, live] = pv_fake::ports()?;
    let _api = TcpListener::bind(("127.0.0.1", api))?;
    let mut database = Database::open(&paths)?;
    database.assign_port(PortRequest::resource("rustfs", "1.0", "api", api), |_| true)?;
    let mut running = |track: &str, port| -> anyhow::Result<()> {
        database.assign_port(
            PortRequest::resource("rustfs", track, "console", port),
            |_| true,
        )?;
        database.record_runtime_observed_snapshot(
            RuntimeSubject::resource("rustfs", track),
            RuntimeObservedStatus::Running,
            Some("Managed Resource runtime is ready"),
        )?;
        Ok(())
    };
    // Even a live API port doesn't make a stale console safe to open.
    running("1.0", stale)?;
    assert_eq!(run_pv(&["rustfs:open"], &environment)?, snapshot);
    assert!(environment.opened_urls().is_empty());

    let _console = TcpListener::bind(("127.0.0.1", live))?;
    running("1.1", live)?;
    let snapshot = (
        run_pv(&["rustfs:open"], &environment)?,
        run_pv(&["s3:open"], &environment)?,
        environment.opened_urls(),
    );
    let url = format!("http://127.0.0.1:{live}");
    assert_eq!(snapshot.2, [url.clone(), url]);
    let mut settings = Settings::clone_current();
    settings.add_filter(
        r"http://127\.0\.0\.1:\d+",
        "http://127.0.0.1:<console_port>",
    );
    settings.bind(|| assert_debug_snapshot!(snapshot));
    Ok(())
}
