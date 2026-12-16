#![cfg(target_os = "linux")]

use camino::Utf8PathBuf;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use platform::DaemonRegistrationConfig;
use serde_json::Value;
use state::{PvPaths, fs};

use crate::support::{
    linux::{LinuxEnvironment, doctor_check},
    run_pv, tempdir_settings,
};

impl LinuxEnvironment {
    fn unit_path(&self) -> Utf8PathBuf {
        self.home.join(".config/systemd/user/pv-daemon.service")
    }

    fn write_unit(&self) -> anyhow::Result<()> {
        let config = DaemonRegistrationConfig::for_paths(&PvPaths::for_home(&self.home));
        fs::write_sensitive_file(&self.unit_path(), &config.render()?)?;
        Ok(())
    }
}

#[test]
fn linux_enable_and_restart_retry_persistent_enablement_after_it_fails() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let mut observed = Vec::new();
    for command in ["daemon:enable", "daemon:restart"] {
        let environment = LinuxEnvironment::new(&tempdir.path().join(command));
        if command == "daemon:restart" {
            environment.write_unit()?;
        }
        environment.fail_next_enable.set(true);

        let first = run_pv(&[command], &environment)?;
        let unit = fs::read_to_string(&environment.unit_path())?;
        let retry = run_pv(&[command], &environment)?;

        assert!(DaemonRegistrationConfig::parse(&unit).is_some());
        assert_eq!(fs::read_to_string(&environment.unit_path())?, unit);
        observed.push((
            command,
            first.exit_code,
            retry.exit_code,
            environment.operations.borrow().clone(),
        ));
    }
    assert_debug_snapshot!(observed);
    Ok(())
}

#[test]
fn linux_doctor_reports_a_unit_that_is_not_enabled() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let mut observed = Vec::new();
    for (case, enabled) in [("enabled", true), ("not enabled", false)] {
        let environment = LinuxEnvironment::new(&tempdir.path().join(case));
        environment.write_unit()?;
        if enabled {
            let unit = environment.unit_path();
            let wants = unit.with_file_name("default.target.wants");
            fs::ensure_user_dir(&wants)?;
            fs::symlink_file(&unit, &wants.join("pv-daemon.service"))?;
        }
        let output = run_pv(&["doctor", "--json"], &environment)?;
        let report: Value = serde_json::from_str(&output.stdout)?;
        observed.push((case, doctor_check(&report, "Daemon service")?.clone()));
    }
    tempdir_settings(tempdir.path()).bind(|| {
        assert_debug_snapshot!(observed);
    });
    Ok(())
}

#[test]
fn linux_setup_checks_the_host_before_touching_pv_state() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let environment = LinuxEnvironment::new(&tempdir.path().join("home"));

    let output = run_pv(&["setup", "--yes", "--no-path"], &environment)?;

    assert!(!fs::path_entry_exists(
        PvPaths::for_home(&environment.home).root()
    )?);
    assert_debug_snapshot!(output);
    Ok(())
}

#[test]
fn linux_doctor_reports_the_distribution_name_without_judging_it() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let mut observed = Vec::new();
    for (case, os_release) in [
        (
            "double quoted",
            Some("PRETTY_NAME=\"Ubuntu 22.04.5 LTS\"\n"),
        ),
        ("single quoted", Some("PRETTY_NAME='Debian GNU/Linux 13'\n")),
        ("missing", None),
    ] {
        let environment = LinuxEnvironment::new(&tempdir.path().join(case));
        if let Some(os_release) = os_release {
            fs::write_sensitive_file(&environment.home.join("etc/os-release"), os_release)?;
        }
        let doctor = run_pv(&["doctor", "--json"], &environment)?;
        let report: Value = serde_json::from_str(&doctor.stdout)?;
        let plain = run_pv(&["doctor"], &environment)?;
        observed.push((
            case,
            report["linux_distribution"].clone(),
            plain.stdout.lines().take(2).collect::<Vec<_>>().join("\n"),
        ));
    }
    assert_debug_snapshot!(observed);
    Ok(())
}
