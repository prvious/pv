use std::iter::repeat_n;
use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use cli::Answer;
use config::ProjectConfig;
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_fake::laravel_project;

use crate::support::{RunOutput, TestEnvironment, prompts::Step, run_pv, tempdir_settings};

/// Chooses Edit at "Use these selections?".
const EDIT: Step = Step::Answer(Answer::Selected(2));

#[test]
fn init_preserves_proxy_settings_and_skips_php_prompts() -> anyhow::Result<()> {
    for (name, original, command, steps) in [
        (
            "init_yes_dormant_proxy",
            "serve: false\nproxy: 3000\n",
            &["init", "--yes"][..],
            vec![],
        ),
        (
            "init_interactive_edits_proxy_without_php_prompts_and_preserves_tls",
            "proxy: 3000\nenv:\n  VITE_DEV_SERVER_CERT: custom.crt\n  VITE_DEV_SERVER_KEY: ${tls.key}\n",
            &["init"],
            vec![EDIT, Step::Accept, Step::Accept],
        ),
    ] {
        let tempdir = tempdir()?;
        let project = vite_project(tempdir.path())?;
        let config = project.join("pv.yml");
        fs_err::write(&config, original)?;
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        assert_session(name, command, &project, steps, ExitCode::SUCCESS)?;

        let content = fs_err::read_to_string(config)?;
        assert_eq!(
            ProjectConfig::parse(&content)?,
            ProjectConfig::parse(original)?
        );
        let active = ProjectConfig::parse(&content.replace("serve: false\n", ""))?;
        assert_eq!(active.active_proxy_port(), Some(3000));
    }
    Ok(())
}

#[test]
fn init_cancellation_keeps_existing_or_missing_config() -> anyhow::Result<()> {
    for (name, original, steps) in [
        (
            "init_interactive_initial_cancel_leaves_new_project_unchanged",
            None,
            vec![Step::Answer(Answer::Selected(1))],
        ),
        (
            "init_interactive_final_cancel_leaves_existing_config_unchanged",
            Some("php: 8.3\nroot: public\nenv:\n  USER_VALUE: preserved\n"),
            vec![Step::Accept, Step::Answer(Answer::Confirmed(false))],
        ),
    ] {
        let tempdir = tempdir()?;
        let project = laravel_project(tempdir.path(), "acme")?;
        let config = project.join("pv.yml");
        if let Some(content) = original {
            fs_err::write(&config, content)?;
        }
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        assert_session(name, &["init"], &project, steps, ExitCode::FAILURE)?;
        if let Some(content) = original {
            assert_eq!(fs_err::read_to_string(config)?, content);
        } else {
            assert!(!state::fs::path_entry_exists(&config)?);
        }
    }
    Ok(())
}

#[test]
fn init_writes_defaults_and_resource_edits() -> anyhow::Result<()> {
    for (name, original, steps) in [
        (
            "init_interactive_accepts_defaults_and_writes_config",
            None,
            vec![Step::Accept, Step::Accept],
        ),
        (
            "init_interactive_edits_php_resources_and_allocations",
            None,
            vec![
                EDIT,
                text("8.5"),
                text("public"),
                Step::Answer(Answer::SelectedMany(vec![0, 2, 3, 4])),
                text("latest"),
                text("app,analytics"),
                text("latest"),
                text("cache"),
                text("latest"),
                text("latest"),
                text("uploads"),
                Step::Accept,
            ],
        ),
        (
            "init_interactive_blank_edits_preserve_existing_defaults",
            Some(
                "php: 8.3\nroot: public\nmysql:\n  version: 8.4\n  allocations:\n    primary: {}\nredis:\n  version: 7.2\n  allocations:\n    sessions: {}\nmailpit:\n  version: 1.0\nrustfs:\n  version: 1.1\n  allocations:\n    media: {}\n",
            ),
            [EDIT]
                .into_iter()
                .chain(repeat_n(Step::Accept, 11))
                .collect(),
        ),
    ] {
        let tempdir = tempdir()?;
        let project = laravel_project(tempdir.path(), "acme")?;
        let config = project.join("pv.yml");
        if let Some(content) = original {
            fs_err::write(&config, content)?;
        }
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        let output = assert_session(name, &["init"], &project, steps, ExitCode::SUCCESS)?;
        // The session shows the config before writing it.
        let written = fs_err::read_to_string(config)?;
        let preview = format!("Project config preview:\n{written}Vite HTTPS: ");
        assert!(output.stdout.contains(&preview), "{written}");
    }
    Ok(())
}

#[test]
fn init_interactive_explicit_allocation_edits_rewrite_allocations() -> anyhow::Result<()> {
    let cases = [
        (
            "init_interactive_explicit_allocation_edits_replace_existing_allocations_config",
            "php: 8.3\nroot: public\nmysql:\n  version: 8.4\n  allocations:\n    primary: {}\n",
            "app",
        ),
        (
            "init_interactive_explicit_allocation_edits_preserve_retained_allocation_config_config",
            "php: 8.3\nroot: public\nmysql:\n  version: 8.4\n  allocations:\n    primary:\n      env:\n        CUSTOM_PRIMARY: preserved\n        DB_HOST: custom.internal\n    legacy:\n      env:\n        LEGACY_VALUE: remove-me\n",
            "primary,app",
        ),
    ];

    for (name, existing_config, allocations) in cases {
        let tempdir = tempdir()?;
        let project = laravel_project(tempdir.path(), "acme")?;
        fs_err::write(project.join("pv.yml"), existing_config)?;
        let environment =
            TestEnvironment::at(&project).interactive(edit_mysql_allocations(&[allocations]));

        let output = run_pv(&["init"], &environment)?;

        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{name}");
        assert_snapshot!(name, fs_err::read_to_string(project.join("pv.yml"))?);
    }

    Ok(())
}

#[test]
fn init_interactive_rejects_invalid_allocation_names_and_asks_again() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let project = laravel_project(tempdir.path(), "acme")?;
    let environment = TestEnvironment::at(&project)
        .interactive(edit_mysql_allocations(&["App Db", "app,analytics"]));

    let output = run_pv(&["init"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_debug_snapshot!(environment.prompts.transcript());

    Ok(())
}

#[test]
fn init_interactive_retries_invalid_tracks_and_document_roots() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let project = laravel_project(tempdir.path(), "acme")?;
    fs_err::create_dir_all(project.join("web"))?;
    let steps = [
        EDIT,
        text("bad track"),
        text("8.5"),
        text("/tmp"),
        text("../escape"),
        text("missing"),
        text("web"),
        Step::Accept,
        text("bad track"),
        text("8.4"),
        Step::Accept,
        text("  "),
    ]
    .into_iter()
    .chain(repeat_n(Step::Accept, 5));
    let environment = TestEnvironment::at(&project).interactive(steps);

    let output = run_pv(&["init"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_debug_snapshot!(environment.prompts.transcript());
    assert_snapshot!(
        "init_interactive_retries_invalid_tracks_and_document_roots_config",
        fs_err::read_to_string(project.join("pv.yml"))?
    );

    Ok(())
}

fn text(value: &str) -> Step {
    Step::Answer(Answer::Text(value.to_string()))
}

/// Chooses Edit and accepts every default except the MySQL allocations,
/// which get each of `answers` in turn.
fn edit_mysql_allocations(answers: &[&str]) -> Vec<Step> {
    [EDIT]
        .into_iter()
        .chain(repeat_n(Step::Accept, 4))
        .chain(answers.iter().map(|answer| text(answer)))
        .chain(repeat_n(Step::Accept, 6))
        .collect()
}

fn assert_session(
    name: &str,
    command: &[&str],
    project: &Utf8Path,
    steps: Vec<Step>,
    expected: ExitCode,
) -> anyhow::Result<RunOutput> {
    let environment = TestEnvironment::at(project).interactive(steps);
    let output = run_pv(command, &environment)?;
    assert_eq!(output.exit_code, expected, "{name}");
    assert_debug_snapshot!(name, (&output, environment.prompts.transcript()));
    Ok(output)
}

fn vite_project(tempdir: &Utf8Path) -> anyhow::Result<Utf8PathBuf> {
    let project = tempdir.join("acme");
    fs_err::create_dir_all(project.join("public"))?;
    fs_err::write(
        project.join("package.json"),
        r#"{"devDependencies":{"vite":"^7.0.0"}}"#,
    )?;

    Ok(project)
}
