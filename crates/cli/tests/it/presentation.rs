//! Presentation contracts shared by all commands, checked against
//! representative ones: machine output is never decorated, raw payloads are identical on and off a terminal, color
//! follows `NO_COLOR` and `--no-color`, and stdout and stderr keep their
//! roles, each rendered for its own destination.

use std::process::ExitCode;

#[cfg(target_os = "macos")]
use crate::support::prompts::Step;
use crate::support::{TestEnvironment, register_project, run_pv, tempdir_settings};
use camino::Utf8Path;
use insta::assert_debug_snapshot;
use pv_fake::{acme_project, write_fixture};
use state::testing::test_home;

const ESCAPE: char = '\u{1b}';

fn terminal(home: &Utf8Path, project: &Utf8Path) -> TestEnvironment {
    TestEnvironment::new(home, project)
        .on_terminal(100)
        .with_stderr(100)
}

#[test]
fn machine_output_is_undecorated_and_byte_identical_on_and_off_a_terminal() -> anyhow::Result<()> {
    let (_directory, paths, project) = acme_project("env:\n  APP_URL: \"${url}\"\n")?;
    let project = register_project(paths.home(), &project, Some("acme.test"))?;
    let terminal = terminal(paths.home(), &project.path);
    let piped = TestEnvironment::new(paths.home(), &project.path);
    let commands: &[&[&str]] = &[
        &["list", "--json"],
        &["jobs", "--json"],
        &["php:list", "--json"],
        &["mysql:list", "--json"],
        &["project:env", "--json"],
        &["env", "--shell", "zsh"],
        &["completions", "zsh"],
        &["init", "--print"],
        &["project:env"],
    ];
    for args in commands {
        let on_terminal = run_pv(args, &terminal)?;
        let off_terminal = run_pv(args, &piped)?;
        assert_eq!(on_terminal.exit_code, ExitCode::SUCCESS, "{args:?}");
        assert_eq!(off_terminal.exit_code, ExitCode::SUCCESS, "{args:?}");
        assert!(!on_terminal.stdout.is_empty(), "{args:?}");
        assert_eq!(on_terminal.stdout, off_terminal.stdout, "{args:?}");
        assert!(!on_terminal.stdout.contains(ESCAPE), "{args:?}");
        if args.contains(&"--json") {
            serde_json::from_str::<serde_json::Value>(&on_terminal.stdout)?;
        }
    }

    Ok(())
}

#[test]
fn color_follows_no_color_while_decoration_follows_the_terminal() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let color = terminal(paths.home(), tempdir.path());
    let no_color_env = terminal(paths.home(), tempdir.path()).with_var("NO_COLOR", "1");
    let piped = TestEnvironment::new(paths.home(), tempdir.path());

    let colored = run_pv(&["jobs"], &color)?;
    let flag = run_pv(&["jobs", "--no-color"], &color)?;
    let env = run_pv(&["jobs"], &no_color_env)?;
    let plain = run_pv(&["jobs"], &piped)?;

    assert!(colored.stdout.contains(ESCAPE));
    for uncolored in [&flag, &env] {
        assert!(uncolored.stdout.contains('○'));
        assert!(!uncolored.stdout.contains(ESCAPE));
    }
    assert!(!plain.stdout.contains('○'));
    assert!(!plain.stdout.contains(ESCAPE));

    Ok(())
}

#[test]
fn each_stream_is_rendered_for_its_own_destination() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let stderr_only = TestEnvironment::new(paths.home(), tempdir.path()).with_stderr(100);
    let stdout_only = TestEnvironment::new(paths.home(), tempdir.path()).on_terminal(100);

    let piped_help = run_pv(&["--help"], &stderr_only)?;
    let terminal_usage_error = run_pv(&["--unknown-flag"], &stderr_only)?;
    let piped_usage_error = run_pv(&["--unknown-flag"], &stdout_only)?;
    let piped_error = run_pv(&["unlink"], &stdout_only)?;

    assert!(!piped_help.stdout.is_empty());
    assert!(!piped_help.stdout.contains(ESCAPE));
    assert!(terminal_usage_error.stderr.contains(ESCAPE));
    assert!(!piped_usage_error.stderr.contains(ESCAPE));
    assert!(piped_error.stderr.starts_with("error: "));

    Ok(())
}

#[test]
fn stdout_carries_results_and_stderr_carries_diagnostics_on_a_terminal() -> anyhow::Result<()> {
    let (tempdir, paths, project) = acme_project("php: 8.4\n")?;

    let link = run_pv(
        &["link"],
        &terminal(paths.home(), &project).with_var("NO_COLOR", "1"),
    )?;
    let unlink = run_pv(
        &["unlink"],
        &terminal(paths.home(), tempdir.path()).with_var("NO_COLOR", "1"),
    )?;

    tempdir_settings(tempdir.path()).bind(|| assert_debug_snapshot!((link, unlink)));

    Ok(())
}

#[test]
fn state_errors_render_through_the_terminal_surface() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    write_fixture(paths.db(), "not a database\n")?;

    let decorated = run_pv(
        &["jobs"],
        &terminal(paths.home(), tempdir.path()).with_var("NO_COLOR", "1"),
    )?;
    let plain = run_pv(
        &["jobs"],
        &TestEnvironment::new(paths.home(), tempdir.path()),
    )?;

    assert_eq!(decorated.exit_code, ExitCode::FAILURE);
    assert!(decorated.stdout.is_empty());
    assert!(decorated.stderr.starts_with("✗  error: "));
    assert_eq!(plain.exit_code, ExitCode::FAILURE);
    assert!(plain.stderr.starts_with("error: "));

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn enter_on_a_destructive_confirmation_deletes_nothing() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let marker = paths.daemon_log();
    write_fixture(&marker, "kept\n")?;
    let environment = terminal(paths.home(), tempdir.path()).interactive([Step::Accept]);

    let output = run_pv(&["uninstall", "--prune"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        environment.prompts.transcript(),
        ["Permanently remove all PV-owned state under ~/.pv? -> Confirmed(false)"]
    );
    assert!(marker.as_std_path().exists());
    assert!(!state::fs::path_entry_exists(
        &paths.runtime_lifecycle_lock(),
    )?);
    assert_debug_snapshot!(output.stdout);

    Ok(())
}
