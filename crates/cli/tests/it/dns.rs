#![cfg(target_os = "macos")]

use std::process::ExitCode;

use crate::support::diagnostics::diagnostic_home;
use insta::assert_debug_snapshot;
use platform::{ResolverFileState, SYSTEM_RESOLVER_TEST_PATH};
use state::{Database, PortRequest};

#[test]
fn dns_status_reports_the_dns_port_and_the_system_resolver() -> anyhow::Result<()> {
    let (_tempdir, paths, environment) = diagnostic_home()?;
    let set_resolver = |state| *environment.resolver.borrow_mut() = state;

    let unassigned = environment.run_read_only(&["dns:status"])?;
    Database::open(&paths)?.assign_port(PortRequest::dns(35353), |_port| true)?;
    let missing = environment.run_read_only(&["dns:status"])?;
    set_resolver(ResolverFileState::Current {
        path: SYSTEM_RESOLVER_TEST_PATH.into(),
        port: 35353,
    });
    let current = environment.run_read_only(&["dns:status"])?;
    set_resolver(ResolverFileState::Stale {
        path: SYSTEM_RESOLVER_TEST_PATH.into(),
        expected_port: Some(35353),
        actual_port: Some(45000),
    });
    let stale = environment.run_read_only(&["dns:status"])?;
    environment.terminal_width.set(Some(80));
    let stale_on_terminal = environment.run_read_only(&["dns:status", "--no-color"])?;
    environment.terminal_width.set(None);
    set_resolver(ResolverFileState::Conflict {
        path: SYSTEM_RESOLVER_TEST_PATH.into(),
    });
    let conflict = environment.run_read_only(&["dns:status"])?;

    for output in [&unassigned, &missing, &current, &stale, &conflict] {
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(output.stderr.is_empty());
    }
    assert_debug_snapshot!((
        unassigned,
        missing,
        current,
        stale,
        stale_on_terminal,
        conflict
    ));

    Ok(())
}
