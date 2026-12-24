//! Terminal ownership tests: run the real `pv` binary in a pseudo-terminal,
//! press keys, and snapshot the screen a user would see.

#![cfg(test)]

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use flate2::Compression;
use flate2::write::GzEncoder;
use insta::assert_snapshot;
use platform::clock::{self, real};
use portable_pty::{Child, CommandBuilder, PtySize, SlavePty, native_pty_system};
use protocol::{DaemonCommand, DaemonResponse, ProfileAction, ProfileStatus, WebProfile};
use pv_fake::{acme_project, laravel_project, register_worktree, write_fixture};
use serde_json::{Value, json};
use state::testing::{project_input, resource_only_input, test_home};
use state::{Database, PvPaths};
use support::{PREPARE_HOOK, TRUST_HOOKS, assert_hook_trust, daemon_request, run_pv_in};

mod support;

const ROWS: u16 = 120;
const COLUMNS: u16 = 100;
const TIMEOUT: Duration = Duration::from_secs(15);
const KEY_DELAY: Duration = Duration::from_millis(50);

const ENTER: &str = "\r";
const ESCAPE: &str = "\u{1b}";
const CTRL_C: &str = "\u{3}";
const DOWN: &str = "\u{1b}[B";
const RIGHT: &str = "\u{1b}[C";
const BACKSPACE: &str = "\u{7f}";

// Footer hints end each prompt frame, so waiting for them means the whole
// frame has been drawn.
const SELECT_HINT: &str = "↑↓ move · enter confirm";
const MULTISELECT_HINT: &str = "space toggle · enter confirm";
const CONFIRM_HINT: &str = "enter accepts the highlighted answer";

#[test]
fn init_prompts_accept_defaults_and_collapse_after_answers() -> Result<()> {
    let tempdir = tempdir()?;
    let project = laravel_project(tempdir.path(), "acme")?;
    let mut session = Session::spawn(&["init"], &project, tempdir.path())?;

    session.wait_for(SELECT_HINT)?;
    assert_screen_snapshot("init_select_active", tempdir.path(), &session);

    session.press(ENTER)?;
    session.wait_for("Write Project config?")?;
    session.press("y")?;
    session.expect_exit_after("VITE_DEV_SERVER_KEY.", 0)?;
    assert!(project.join("pv.yml").is_file());

    assert_screen_snapshot("init_completed", tempdir.path(), &session);

    Ok(())
}

#[test]
fn init_edit_path_moves_toggles_validates_and_declines() -> Result<()> {
    let tempdir = tempdir()?;
    let project = laravel_project(tempdir.path(), "acme")?;
    let mut session = Session::spawn(&["init"], &project, tempdir.path())?;

    session.wait_for(SELECT_HINT)?;
    session.press("j")?;
    session.press(DOWN)?;
    session.press(ENTER)?;
    session.wait_for("PHP track")?;
    session.press("8.5")?;
    session.press(ENTER)?;
    session.wait_for("Document root")?;
    session.press(ENTER)?;
    session.wait_for("Select Project resources")?;
    session.press("j")?;
    session.press(" ")?;
    session.wait_for("[x] Postgres")?;
    session.wait_for(MULTISELECT_HINT)?;
    assert_screen_snapshot("init_multiselect_active", tempdir.path(), &session);

    session.press(ENTER)?;
    session.wait_for("MySQL track")?;
    session.press(ENTER)?;
    session.wait_for("MySQL allocations")?;
    session.press("App")?;
    session.press(ENTER)?;
    session.wait_for("use only a-z, 0-9, _, or -")?;
    assert_screen_snapshot("init_text_validation_error", tempdir.path(), &session);

    session.press(&BACKSPACE.repeat(3))?;
    session.press(ENTER)?;
    session.wait_for("Postgres track")?;
    for label in [
        "Postgres allocations",
        "Redis track",
        "Redis allocations",
        "Mailpit track",
        "RustFS/S3 track",
        "RustFS/S3 allocations",
    ] {
        session.press(ENTER)?;
        session.wait_for(label)?;
    }
    session.press(ENTER)?;
    session.wait_for("Write Project config?")?;
    session.press("n")?;
    session.expect_exit_after("pv init cancelled; no files changed.", 1)?;
    assert!(!project.join("pv.yml").exists());
    assert_screen_snapshot("init_edit_declined", tempdir.path(), &session);

    Ok(())
}

#[test]
fn init_escape_and_ctrl_c_cancel_restore_the_cursor_and_exit_130() -> Result<()> {
    for key in [ESCAPE, CTRL_C] {
        let tempdir = tempdir()?;
        let project = laravel_project(tempdir.path(), "acme")?;
        let mut session = Session::spawn(&["init"], &project, tempdir.path())?;

        session.wait_for(SELECT_HINT)?;
        session.press(key)?;
        session.expect_exit_after("Cancelled.", 130)?;

        assert!(!project.join("pv.yml").exists(), "{key:?}");
        assert!(!session.contents().contains("panicked"), "{key:?}");
        assert_screen_snapshot("init_cancelled", tempdir.path(), &session);
    }

    Ok(())
}

#[test]
fn prune_confirmation_declines_with_n_or_the_default_answer() -> Result<()> {
    for key in ["n", ENTER] {
        let tempdir = tempdir()?;
        let mut session = Session::spawn(
            &["redis:uninstall", "8.8", "--prune"],
            tempdir.path(),
            tempdir.path(),
        )?;

        session.wait_for(CONFIRM_HINT)?;
        session.press(key)?;
        session.expect_exit_after("nothing changed", 0)?;

        assert_screen_snapshot("prune_declined", tempdir.path(), &session);
    }

    Ok(())
}

#[test]
fn link_shows_hooks_to_approve_when_stdout_is_redirected() -> Result<()> {
    let (_tempdir, paths, project) = acme_project(PREPARE_HOOK)?;
    let mut command = CommandBuilder::new("/bin/sh");
    command.args(["-c", "exec \"$0\" link > out.log", env!("CARGO_BIN_EXE_pv")]);
    let mut session = Session::spawn_command(command, &project, paths.home())?;

    session.wait_for(CONFIRM_HINT)?;
    // The list is on the prompt's terminal, not in the redirected output.
    assert!(session.contents().contains("prepare  touch prepared"));
    session.press("n")?;

    session.expect_exit(0)?;
    assert!(!project.join("prepared").exists());

    Ok(())
}

#[test]
fn link_asks_once_to_approve_hooks_and_remembers_the_answer() -> Result<()> {
    for (key, approved) in [("y", true), ("n", false)] {
        let (tempdir, paths, project) = acme_project(PREPARE_HOOK)?;
        let mut session = Session::spawn(&["link"], &project, paths.home())?;

        session.wait_for(CONFIRM_HINT)?;
        if approved {
            assert_screen_snapshot("link_hook_approval_prompt", tempdir.path(), &session);
        }
        session.press(key)?;

        session.expect_exit(0)?;
        assert_eq!(project.join("prepared").exists(), approved);
        // Without a terminal, an approved command runs and a declined one is skipped again.
        let relink = run_pv_in(&["link"], &project, paths.home())?;
        assert!(relink.status.success());
        assert_eq!(
            String::from_utf8(relink.stdout)?.contains("Running prepare: touch prepared"),
            approved
        );
    }

    Ok(())
}

#[test]
fn hooks_trust_approves_exact_commands_without_running_or_linking() -> Result<()> {
    let mut settings = insta::Settings::clone_current();
    // macOS temporary paths can wrap this heading before the path is redacted.
    settings.add_filter(
        "Hook commands not approved for\n +",
        "Hook commands not approved for ",
    );
    let _settings = settings.bind_to_scope();
    let (directory, paths, project) = acme_project(TRUST_HOOKS)?;
    let mut session = Session::spawn(&["hooks:trust"], &project, paths.home())?;
    session.wait_for(CONFIRM_HINT)?;
    assert_screen_snapshot("hooks_trust_approval_prompt", directory.path(), &session);
    session.press("y")?;
    session.expect_exit_after("no hooks were run", 0)?;

    assert_hook_trust(&paths, &project, true)?;

    // A linked Project can review an edit without changing its registration or running hooks.
    let mut database = Database::open(&paths)?;
    let folder = state::fs::canonicalize(&project)?;
    let linked = database
        .link_project(resource_only_input(&folder, None))?
        .project;
    database.record_hook_run(
        &format!("project:{}", linked.id),
        Ok("setup skipped: hook commands aren't approved"),
        false,
    )?;
    let jobs = database.recent_jobs()?;
    fs_err::write(project.join(".env"), "APP_KEY=existing-project-value\n")?;
    fs_err::write(
        project.join("pv.yml"),
        "serve: false\nhooks:\n  setup:\n    - touch prepared\n    - touch edited\n",
    )?;
    let mut edited = Session::spawn(&["hooks:trust"], &project, paths.home())?;
    edited.wait_for(CONFIRM_HINT)?;
    assert_screen_snapshot("hooks_trust_edited_command", directory.path(), &edited);
    edited.press("y")?;
    edited.expect_exit_after("no hooks were run", 0)?;
    assert!(!project.join("edited").exists());
    assert_eq!(database.projects()?, vec![linked]);
    assert_eq!(database.recent_jobs()?, jobs);
    assert_eq!(
        state::fs::read_to_string(&project.join(".env"))?,
        "APP_KEY=existing-project-value\n"
    );

    // Removing/reordering commands or moving them between phases needs no approval.
    fs_err::write(
        project.join("pv.yml"),
        "serve: false\nhooks:\n  prepare:\n    - touch edited\n    - touch prepared\n",
    )?;
    let repeated = run_pv_in(&["hooks:trust"], &project, paths.home())?;
    assert!(repeated.status.success());
    assert!(repeated.stderr.is_empty());
    assert_eq!(
        String::from_utf8(repeated.stdout)?,
        "All Project hook commands are approved; no hooks were run\n"
    );
    Ok(())
}

#[test]
fn hooks_trust_decline_default_and_cancellation_save_no_approvals() -> Result<()> {
    for (key, exit_code) in [("n", 0), (ENTER, 0), (ESCAPE, 130), (CTRL_C, 130)] {
        let (_directory, paths, project) = acme_project(TRUST_HOOKS)?;
        let mut session = Session::spawn(&["hooks:trust"], &project, paths.home())?;
        session.wait_for(CONFIRM_HINT)?;
        session.press(key)?;
        session.wait_for(if exit_code == 130 {
            "Cancelled."
        } else {
            "Hook approval skipped"
        })?;
        session.expect_exit(exit_code)?;

        assert_hook_trust(&paths, &project, false)?;
    }
    Ok(())
}

#[test]
fn hooks_trust_worktree_uses_its_main_checkout_project_folder() -> Result<()> {
    let directory = tempdir()?;
    let root = state::fs::canonicalize(directory.path())?;
    let home = root.join("home");
    let main = root.join("main");
    let worktree = root.join("elsewhere/feature");
    register_worktree(&main, "feature", &worktree)?;
    let main_project = main.join("apps/web");
    let worktree_project = worktree.join("apps/web");
    for project in [&main_project, &worktree_project] {
        fs_err::create_dir_all(project)?;
        fs_err::write(project.join("pv.yml"), PREPARE_HOOK)?;
    }
    let mut session = Session::spawn(&["hooks:trust"], &worktree_project, &home)?;
    session.wait_for(CONFIRM_HINT)?;
    session.press("y")?;
    session.expect_exit_after("no hooks were run", 0)?;
    let database = Database::open(&PvPaths::for_home(&home))?;
    let commands = vec!["touch prepared".to_owned()];
    assert!(
        database
            .unapproved_hook_commands(&main_project, &commands)?
            .is_empty()
    );
    assert_eq!(
        database.unapproved_hook_commands(&worktree_project, &commands)?,
        commands
    );
    assert_eq!(
        database.unapproved_hook_commands(&main, &commands)?,
        commands
    );
    let repeated = run_pv_in(&["hooks:trust"], &main_project, &home)?;
    assert!(repeated.status.success());
    assert!(repeated.stderr.is_empty());
    assert!(database.projects()?.is_empty());
    assert!(database.recent_jobs()?.is_empty());
    assert!(!main_project.join("prepared").exists());
    assert!(!worktree_project.join("prepared").exists());
    Ok(())
}

#[test]
fn open_picker_lists_served_projects_and_escape_cancels() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let outside = tempdir.path().join("outside");
    fs_err::create_dir_all(&outside)?;
    for (directory, hostname) in [("zeta-project", "zeta"), ("alpha-project", "alpha")] {
        let project = tempdir.path().join(directory);
        fs_err::create_dir_all(&project)?;
        let link = run_pv_in(&["link", "--hostname", hostname], &project, paths.home())?;
        assert!(link.status.success());
    }
    let mut session = Session::spawn(&["open"], &outside, paths.home())?;

    session.wait_for(SELECT_HINT)?;
    session.press("j")?;
    session.wait_for("● zeta.test")?;
    session.wait_for(SELECT_HINT)?;
    assert_screen_snapshot("open_picker_active", tempdir.path(), &session);

    session.press(ESCAPE)?;
    session.expect_exit_after("Cancelled.", 130)?;

    Ok(())
}

#[test]
fn linked_project_uses_full_https_url_and_grouped_list_report() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;

    let mut link = Session::spawn(&["link", "--hostname", "acme"], &project, paths.home())?;
    link.expect_exit_after("Start it with `pv setup`", 0)?;
    assert_screen_snapshot("link_full_https_url", tempdir.path(), &link);

    let mut list = Session::spawn(&["list", "--no-color"], &project, paths.home())?;
    list.expect_exit_after("1 linked", 0)?;
    assert_screen_snapshot("list_grouped_report", tempdir.path(), &list);

    Ok(())
}

#[test]
fn init_yes_reports_written_config_before_detection_details() -> Result<()> {
    let tempdir = tempdir()?;
    let project = laravel_project(tempdir.path(), "acme")?;
    let mut session = Session::spawn(&["init", "--yes"], &project, tempdir.path())?;

    session.expect_exit_after("VITE_DEV_SERVER_KEY.", 0)?;
    assert!(project.join("pv.yml").is_file());
    assert_screen_snapshot("init_yes_result", tempdir.path(), &session);

    Ok(())
}

#[test]
fn human_output_on_a_real_terminal_is_decorated_and_honors_no_color() -> Result<()> {
    let (tempdir, paths) = test_home()?;

    let mut colored = Session::spawn(&["jobs"], tempdir.path(), paths.home())?;
    colored.wait_for("No recent daemon jobs")?;
    let mut uncolored = Session::spawn(&["jobs", "--no-color"], tempdir.path(), paths.home())?;
    uncolored.wait_for("No recent daemon jobs")?;
    colored.expect_exit(0)?;
    uncolored.expect_exit(0)?;
    assert!(colored.raw().contains(ESCAPE));
    assert!(!uncolored.raw().contains(ESCAPE));
    assert!(uncolored.screen().starts_with('○'));

    Ok(())
}

fn write_profile(paths: &PvPaths, project: &Utf8Path) -> Result<&'static str> {
    let id = "0000000000000000000000000000000a";
    let folder = paths.profiles().join(id);
    let project = state::fs::canonicalize(project)?;
    let record = Database::open(paths)?
        .link_project(project_input(&project, "acme.test", Some("8.5")))?
        .project;
    let manifest = json!({
        "id":id,"project_id":record.id,"host":"acme.test","started_at_ms":100000,
        "source":{"Web":{"worker":"8.5","settings":{"next":1,"route":null,"metrics":"default"}}},
        "process":{"pid":42,"boot":"7064f029-20c3-4faf-b62f-8feeee4ccdac","start":{"seconds":1,"microseconds":0}}
    });
    let status = json!({"id":id,"active":false,"admitted":1,"pending":0,"interrupted":false,"completed_at_ms":100001});
    let metadata = json!({
        "key":"spx-full-1","exec_ts":100,"host_name":"private-machine","process_pid":22,"process_tid":0,
        "process_pwd":"/private/secret","cli":0,"cli_command_line":"artisan secret","http_request_uri":"/checkout?token=secret",
        "http_method":"POST","http_host":"acme.test","custom_metadata_str":"secret",
        "wall_time_ms":100,"peak_memory_usage":128,"called_function_count":2,
        "call_count":81,"recorded_call_count":81,"enabled_metrics":["wt","zm"]
    });
    for (file, value) in [
        ("recording", manifest),
        ("status", status),
        ("spx-full-1", metadata),
    ] {
        write_fixture(&folder.join(format!("{file}.json")), &value.to_string())?;
    }
    // More repeated calls than fit in the compact occurrence strip.
    let mut trace = GzEncoder::new(Vec::new(), Compression::fast());
    writeln!(trace, "[events]\n0 1 0 0")?;
    for i in 0..80 {
        writeln!(trace, "1 1 {} 0\n1 0 {} 8", i * 1000, (i + 1) * 1000)?;
    }
    writeln!(
        trace,
        "0 0 100000 128\n[functions]\n/private/secret/index.php\nCart::checkout"
    )?;
    fs_err::write(folder.join("spx-full-1.txt.gz"), trace.finish()?)?;
    Ok(id)
}

#[test]
fn profile_viewer_preserves_focus_and_restores_the_terminal() -> Result<()> {
    let (_directory, paths, project) = acme_project("php: 8.5\n")?;
    let id = write_profile(&paths, &project)?;
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_pv"));
    command.args(["profile:show", id]);
    let mut session = Session::with_size(command, &project, paths.home(), 80, 24)?;
    session.wait_for("Quit")?;
    assert!(session.parser.screen().alternate_screen());
    assert_snapshot!("profile_compact", session.screen());
    session.press("@80\r")?;
    session.wait_for("80 / 80")?;
    // Clamping at the top of the ranking or changing its order keeps @80.
    session.press("2\x1b[Asss4")?;
    session.wait_for("80 on path")?;
    // Moving past the only merged bar must preserve the specific call.
    session.press(RIGHT)?;
    session.press("5")?;
    session.wait_for("2 metrics captured")?;
    session.wait_for("@80")?;
    session.press("6")?;
    session.wait_for("Events 159 ↔ 160")?;
    assert!(session.screen().contains("160 / 162"));
    session.press(" ")?;
    session.wait_for("161 / 162")?;
    session.press(" ")?;
    session.wait_for("160 / 162")?;
    // Ctrl-Y must leave the confirmation unanswered. Enter cancels it.
    for dismiss in [ENTER, "\x19\r"] {
        session.press("7r")?;
        session.wait_for("Reveal private metadata")?;
        session.press(dismiss)?;
        session.press("2")?;
        session.wait_for("Flat profile")?;
        assert!(!session.raw().contains("secret"));
    }
    session.press("7ry")?;
    session.wait_for("/checkout?token=secret")?;
    session.press("27")?;
    session.wait_for("Private fields hidden")?;
    assert!(!session.screen().contains("secret"));
    session.press("q")?;
    session.expect_exit(0)?;
    assert!(!session.parser.screen().alternate_screen());

    let mut history = Session::spawn(&["--no-color", "profile:show"], &project, paths.home())?;
    history.wait_for("Local reports")?;
    history.press(ENTER)?;
    history.wait_for("Flat profile")?;
    // An interrupted paste never sends its end marker. Ctrl-C must still exit.
    history.press("\x1b[200~partial")?;
    history.press(CTRL_C)?;
    history.expect_exit(130)?;
    assert!(!history.parser.screen().alternate_screen());
    assert!(!history.raw().contains("[38;"));
    assert!(!history.raw().contains("[48;"));

    Ok(())
}

#[test]
fn profile_viewer_repeats_only_on_confirmation_and_handles_ctrl_c_during_admission() -> Result<()> {
    let (_directory, paths, project) = acme_project("php: 8.5\n")?;
    let previous = write_profile(&paths, &project)?;
    let old = paths.profiles().join(previous);
    let mut manifest: Value =
        serde_json::from_str(&fs_err::read_to_string(old.join("recording.json"))?)?;
    let settings = json!({"next":3, "route":"POST /checkout", "metrics":"all"});
    manifest["source"]["Web"]["settings"] = settings.clone();
    write_fixture(&old.join("recording.json"), &manifest.to_string())?;

    let listener = UnixListener::bind(paths.daemon_socket())?;
    let mut session = Session::spawn(&["profile:show", previous], &project, paths.home())?;
    session.wait_for("Flat profile")?;
    session.press("8\r")?;
    session.wait_for("Record again?")?;
    session.press("n2")?;
    session.wait_for("Flat profile")?;
    session.press("8\ry")?;
    let (mut start, command) = daemon_request(&listener)?;
    let DaemonCommand::Profile {
        project_id,
        action: ProfileAction::Start(actual),
    } = command
    else {
        bail!("expected a repeat request, got {command:?}");
    };
    assert_eq!(manifest["project_id"], project_id);
    assert_eq!(actual, serde_json::from_value::<WebProfile>(settings)?);

    // The worker has accepted the repeat, but the CLI does not know its ID yet.
    session.press(CTRL_C)?;
    let id = "0000000000000000000000000000000b";
    manifest["id"] = json!(id);
    let new = paths.profiles().join(id);
    write_fixture(&new.join("recording.json"), &manifest.to_string())?;
    let status = new.join("status.json");
    let mut progress = json!({"id":id,"active":true,"admitted":0,"pending":0,"interrupted":false,"completed_at_ms":null});
    write_fixture(&status, &progress.to_string())?;
    let mut response = DaemonResponse::ok("recording status");
    response.profile = Some(serde_json::from_value::<ProfileStatus>(progress.clone())?);
    writeln!(start, "{}", serde_json::to_string(&response)?)?;
    let (mut stop, command) = daemon_request(&listener)?;
    let DaemonCommand::Profile {
        project_id: target,
        action: ProfileAction::Stop { id: stopped },
    } = command
    else {
        bail!("expected the acknowledged recording to stop, got {command:?}");
    };
    assert_eq!((target, stopped.as_str()), (project_id, id));
    progress["active"] = json!(false);
    progress["completed_at_ms"] = json!(100002);
    write_fixture(&status, &progress.to_string())?;
    response.profile = Some(serde_json::from_value(progress)?);
    writeln!(stop, "{}", serde_json::to_string(&response)?)?;
    session.expect_exit_after("No profiles saved", 0)?;
    assert!(!session.parser.screen().alternate_screen());
    Ok(())
}

#[test]
fn profile_viewer_ignores_hidden_recording_controls_in_small_terminals() -> Result<()> {
    let (_directory, paths, project) = acme_project("php: 8.5\n")?;
    let id = write_profile(&paths, &project)?;
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_pv"));
    command.args(["profile:show", id]);
    let mut session = Session::with_size(command, &project, paths.home(), 63, 17)?;
    session.wait_for("Resize to 64 × 18")?;
    session.press("8\ryq")?;
    session.expect_exit(0)?;
    assert!(!session.parser.screen().alternate_screen());
    Ok(())
}

#[test]
fn profile_viewer_requires_three_terminal_streams_and_human_output() -> Result<()> {
    let (_directory, paths, project) = acme_project("php: 8.5\n")?;
    let id = write_profile(&paths, &project)?;
    for mode in ["</dev/null", ">out.log", "2>out.log", "--json"] {
        let mut command = CommandBuilder::new("/bin/sh");
        let script = format!(r#": >out.log; "$0" profile:show "$1" {mode} && cat out.log"#);
        command.args(["-c", &script, env!("CARGO_BIN_EXE_pv"), id]);
        let mut session = Session::spawn_command(command, &project, paths.home())?;
        session.expect_exit(0)?;
        let output = session.raw();
        assert!(!output.contains("\x1b[?1049h"), "{mode}");
        assert!(!output.contains("secret"), "{mode}");
        if mode == "--json" {
            assert_eq!(serde_json::from_str::<Value>(&output)?["id"], id);
        } else {
            assert!(output.contains("Cart::checkout"), "{mode}");
        }
    }
    let plain = run_pv_in(&["profile:show", id], &project, paths.home())?;
    assert!(plain.status.success());
    assert!(plain.stderr.is_empty());
    assert_snapshot!("profile_pipe", String::from_utf8(plain.stdout)?);
    Ok(())
}

/// A `pv` process attached to a pseudo-terminal, with its screen emulated.
struct Session {
    child: Box<dyn Child + Send + Sync>,
    slave: Option<Box<dyn SlavePty + Send>>,
    writer: Box<dyn Write + Send>,
    output: Receiver<Vec<u8>>,
    parser: vt100::Parser,
    /// Every byte the terminal received, for escape-sequence assertions.
    raw: Vec<u8>,
}

impl Session {
    fn spawn(args: &[&str], current_dir: &Utf8Path, home: &Utf8Path) -> Result<Self> {
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_pv"));
        command.args(args);
        Self::spawn_command(command, current_dir, home)
    }

    fn spawn_command(
        command: CommandBuilder,
        current_dir: &Utf8Path,
        home: &Utf8Path,
    ) -> Result<Self> {
        Self::with_size(command, current_dir, home, COLUMNS, ROWS)
    }

    fn with_size(
        mut command: CommandBuilder,
        current_dir: &Utf8Path,
        home: &Utf8Path,
        cols: u16,
        rows: u16,
    ) -> Result<Self> {
        let pair = native_pty_system().openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        command.cwd(current_dir.as_std_path());
        command.env("HOME", home.as_str());
        command.env("TERM", "xterm-256color");
        command.env("LANG", "C.UTF-8");
        command.env_remove("NO_COLOR");
        let reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let child = pair.slave.spawn_command(command)?;

        Ok(Self {
            child,
            // macOS can discard unread output when a fast child closes the last slave.
            slave: cfg!(target_os = "macos").then_some(pair.slave),
            writer,
            output: spawn_reader(reader),
            parser: vt100::Parser::new(rows, cols, 0),
            raw: Vec::new(),
        })
    }

    /// Types `keys` after a short pause. A key that arrives before the
    /// prompt switches the terminal into raw mode would be echoed by the tty.
    fn press(&mut self, keys: &str) -> Result<()> {
        clock::poll_blocking(KEY_DELAY);
        self.writer.write_all(keys.as_bytes())?;
        self.writer.flush()?;

        Ok(())
    }

    /// Waits until `text` is on screen. Wait for the last line of a frame
    /// before snapshotting, because frames can arrive in several reads.
    fn wait_for(&mut self, text: &str) -> Result<()> {
        let deadline = real::now() + TIMEOUT;
        while !self.contents().contains(text) {
            let Some(remaining) = deadline.checked_duration_since(real::now()) else {
                bail!(
                    "timed out waiting for {text:?}; screen:\n{}",
                    self.contents()
                );
            };
            match self.output.recv_timeout(remaining) {
                Ok(bytes) => self.receive(bytes),
                Err(error) => {
                    bail!(
                        "{error} while waiting for {text:?}; screen:\n{}",
                        self.contents()
                    )
                }
            }
        }

        Ok(())
    }

    fn expect_exit_after(&mut self, text: &str, expected: u32) -> Result<()> {
        self.wait_for(text)?;
        self.expect_exit(expected)
    }

    /// Waits for the exit status while consuming terminal output.
    fn expect_exit(&mut self, expected: u32) -> Result<()> {
        let deadline = real::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = self
                .child
                .try_wait()
                .context("checking whether pv exited")?
            {
                break status;
            }
            if real::now() >= deadline {
                bail!(
                    "timed out waiting for pv to exit; screen:\n{}",
                    self.contents()
                );
            }
            if let Ok(bytes) = self.output.recv_timeout(Duration::from_millis(20)) {
                self.receive(bytes);
            }
        };
        drop(self.slave.take());
        while let Some(remaining) = deadline.checked_duration_since(real::now()) {
            match self.output.recv_timeout(remaining) {
                Ok(bytes) => self.receive(bytes),
                Err(RecvTimeoutError::Disconnected) => {
                    assert_eq!(status.exit_code(), expected, "{}", self.contents());
                    assert!(
                        !self.parser.screen().hide_cursor(),
                        "cursor left hidden after pv exited"
                    );
                    return Ok(());
                }
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
        bail!(
            "timed out draining the terminal after pv exited; screen:\n{}",
            self.contents()
        );
    }

    fn receive(&mut self, bytes: Vec<u8>) {
        self.parser.process(&bytes);
        self.raw.extend(bytes);
    }

    /// Everything the terminal received, including escape sequences.
    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.raw).into_owned()
    }

    fn contents(&self) -> String {
        self.parser.screen().contents()
    }

    /// The visible screen with trailing blanks trimmed, for snapshots.
    fn screen(&self) -> String {
        let contents = self.contents();
        let lines = contents.lines().map(str::trim_end).collect::<Vec<_>>();

        lines.join("\n").trim_end().to_string()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _kill_result = self.child.kill();
    }
}

fn assert_screen_snapshot(name: &str, tempdir: &Utf8Path, session: &Session) {
    let mut settings = insta::Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    // Report headings pad the app version to the right edge.
    let version = env!("CARGO_PKG_VERSION").replace('.', r"\.");
    settings.add_filter(&format!(" +v{version}"), " v<version>");
    // The host's temporary path length decides whether these paths wrap.
    if matches!(name, "link_hook_approval_prompt" | "init_yes_result") {
        settings.add_filter(
            r"(Hook commands not approved for|✓  Wrote Project config:)\s+(<tempdir>[^\n]+)",
            "$1\n   $2",
        );
    }
    settings.bind(|| assert_snapshot!(name, session.screen()));
}

#[expect(
    clippy::disallowed_methods,
    reason = "the PTY reader blocks, so terminal tests read it on a dedicated thread"
)]
fn spawn_reader(mut reader: Box<dyn Read + Send>) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(read) = reader.read(&mut buffer) {
            if read == 0 || sender.send(buffer[..read].to_vec()).is_err() {
                break;
            }
        }
    });

    receiver
}
