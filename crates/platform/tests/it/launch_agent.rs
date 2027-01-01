#![cfg(target_os = "macos")]

use anyhow::Result;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use platform::{DaemonRegistrationConfig, inspect_daemon_registration_file};
use state::fs;

use crate::file_state;

fn launch_agent() -> DaemonRegistrationConfig {
    DaemonRegistrationConfig::new(
        "/Users/alice/.pv/bin/pv",
        "/Users/alice/.pv/logs/launchd.out.log",
        "/Users/alice/.pv/logs/launchd.err.log",
    )
}

#[test]
fn launch_agent_config_renders_pv_owned_plist() -> Result<()> {
    let config = launch_agent();
    let rendered = config.render()?;

    assert_eq!(DaemonRegistrationConfig::parse(&rendered), Some(config));
    assert_debug_snapshot!(rendered);
    let wrong_command = rendered.replace("daemon:run", "daemon:restart");
    assert_eq!(DaemonRegistrationConfig::parse(&wrong_command), None);

    let config = DaemonRegistrationConfig::new(
        "/Users/alice/R&D &lt; Tools/bin/pv",
        "/Users/alice/.pv/logs/launchd & stdout.log",
        "/Users/alice/.pv/logs/launchd <stderr>.log",
    );
    let rendered = config.render()?;

    assert_eq!(DaemonRegistrationConfig::parse(&rendered), Some(config));

    Ok(())
}

#[test]
fn launch_agent_file_inspection_reports_missing_current_stale_conflict_and_unreadable() -> Result<()>
{
    let tempdir = tempdir()?;
    let expected = launch_agent();
    let stale = DaemonRegistrationConfig {
        program_path: "/tmp/old-pv".into(),
        ..expected.clone()
    };
    let rendered = expected.render()?;
    // A LaunchAgent written before PV had port sockets.
    let (before_sockets, _) = rendered.split_once("\t<key>Sockets</key>").unwrap();
    // One written before PV set `ProcessType`.
    let throttled = rendered.replace(
        "\t<key>ProcessType</key>\n\t<string>Interactive</string>\n",
        "",
    );
    let root = tempdir.path();
    for (name, content) in [
        ("current.plist", rendered.clone()),
        ("stale.plist", stale.render()?),
        (
            "socketless.plist",
            format!("{before_sockets}</dict>\n</plist>"),
        ),
        ("throttled.plist", throttled),
        (
            "conflict.plist",
            rendered.replace("<!-- Managed by PV -->\n", ""),
        ),
        (
            "malformed.plist",
            "<!-- Managed by PV -->\n<plist><dict></dict></plist>\n".to_owned(),
        ),
    ] {
        fs::write_sensitive_file(&root.join(name), &content)?;
    }
    fs::write_sensitive_file(&root.join("directory.plist/child"), "child\n")?;

    let normalized_states = [
        "missing",
        "current",
        "stale",
        "socketless",
        "throttled",
        "conflict",
        "malformed",
        "directory",
    ]
    .map(|name| {
        inspect_daemon_registration_file(&root.join(format!("{name}.plist")), Some(&expected))
    })
    .map(|state| file_state(root, state));
    assert_debug_snapshot!(normalized_states);

    Ok(())
}
