//! Fixtures shared by the root integration test targets.

use std::process::Output;
use std::time::Duration;

use anyhow::Result;
use assert_cmd::Command;
use camino::Utf8Path;
use state::{Database, PvPaths};

pub(crate) const PREPARE_HOOK: &str = "serve: false\nhooks:\n  prepare:\n    - touch prepared\n";

pub(crate) const TRUST_HOOKS: &str = "serve: false\nhooks:\n  prepare:\n    - touch prepared\n  setup:\n    - \"touch set-up # \\e[2K\\rhidden\"\n";

pub(crate) fn assert_hook_trust(paths: &PvPaths, project: &Utf8Path, approved: bool) -> Result<()> {
    let database = Database::open(paths)?;
    let folder = state::fs::canonicalize(project)?;
    let commands = [
        "touch prepared".to_owned(),
        "touch set-up # \u{1b}[2K\rhidden".to_owned(),
    ];
    let pending = database.unapproved_hook_commands(&folder, &commands)?;
    let expected: &[String] = if approved { &[] } else { &commands };
    assert_eq!(pending, expected);
    assert!(database.projects()?.is_empty());
    assert!(database.recent_jobs()?.is_empty());
    assert!(!project.join("prepared").exists());
    assert!(!project.join("set-up").exists());
    assert!(!project.join(".env").exists());
    assert_eq!(
        state::fs::read_to_string(&project.join("pv.yml"))?,
        TRUST_HOOKS
    );
    Ok(())
}

/// Runs the built `pv` in `current_dir` with `home` as its home, without a
/// terminal.
pub(crate) fn run_pv_in(args: &[&str], current_dir: &Utf8Path, home: &Utf8Path) -> Result<Output> {
    let mut command = Command::cargo_bin("pv")?;
    command.env_remove("NO_COLOR");
    command.env("HOME", home.as_str());
    command.current_dir(current_dir);
    command.timeout(Duration::from_secs(20));

    Ok(command.args(args).output()?)
}
