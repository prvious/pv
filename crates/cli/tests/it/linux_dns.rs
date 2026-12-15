#![cfg(target_os = "linux")]

use anyhow::Result;
use camino::Utf8PathBuf;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use platform::{ResolverFileState, SYSTEM_RESOLVER_TEST_PATH};
use serde_json::{Value, json};
use state::{Database, PortOwner, PvPaths};

use crate::support::{
    linux::{LinuxEnvironment, doctor_check},
    run_pv, tempdir_settings,
};

#[test]
fn linux_dns_status_and_doctor_report_conflicts_and_unreadable_state_without_mutation() -> Result<()>
{
    let directory = tempdir()?;
    let mut environment = LinuxEnvironment::new(&directory.path().join("home"));
    let paths = PvPaths::for_home(&environment.home);
    let port = pv_fake::seed_dns_port(&paths)?;
    let path = Utf8PathBuf::from(SYSTEM_RESOLVER_TEST_PATH);
    let mut observed = Vec::new();
    for (case, state) in [
        (
            "conflict",
            ResolverFileState::Conflict { path: path.clone() },
        ),
        (
            "unreadable",
            ResolverFileState::Unreadable {
                path,
                message: "fixture resolved inspection failed".to_owned(),
            },
        ),
    ] {
        environment.resolver = state;
        let dns = run_pv(&["dns:status"], &environment)?;
        let status = run_pv(&["status", "--json"], &environment)?;
        let doctor = run_pv(&["doctor", "--json"], &environment)?;
        assert!(dns.stderr.is_empty() && status.stderr.is_empty() && doctor.stderr.is_empty());
        let assignments = Database::open(&paths)?.assigned_ports()?;
        let dns_port = assignments
            .iter()
            .find(|assignment| assignment.owner == PortOwner::Dns);
        assert_eq!(dns_port.map(|assignment| assignment.port), Some(port));
        let status: Value = serde_json::from_str(&status.stdout)?;
        let doctor: Value = serde_json::from_str(&doctor.stdout)?;
        let check = doctor_check(&doctor, "DNS config")?;
        observed.push(json!({ "case": case, "dns": dns.stdout, "status": status["integrations"]["dns"], "doctor": check }));
    }
    assert!(environment.operations.borrow().is_empty());
    let mut settings = tempdir_settings(directory.path());
    settings.add_filter(&format!(r"\b{port}\b"), "<dns-port>");
    settings.bind(|| assert_debug_snapshot!(observed));
    Ok(())
}
