use std::collections::BTreeMap;
use std::process::ExitCode;

use crate::support::{TestEnvironment, register_project, run_pv};
use pv_fake::{acme_project, write_fixture};
use state::testing::{env_context, worktree_input};
use state::{Database, ProjectMode, ResourceTrack, RuntimeObservedStatus, RuntimeSubject};

#[test]
fn mailpit_open_opens_running_dashboard_without_mutating_state() -> anyhow::Result<()> {
    let (_tempdir, paths, project) = acme_project("mailpit:\n  version: \"1.0\"\n")?;
    let project = register_project(paths.home(), &project, Some("acme.test"))?;
    let environment = TestEnvironment::new(paths.home(), &project.path);
    let mut database = Database::open(&paths)?;
    let track = ResourceTrack::new("mailpit", "1.0");
    let url = "http://127.0.0.1:8025";
    database.replace_project_managed_resources(&project.id, &[track])?;
    database.record_managed_resource_track_env_context(
        "mailpit",
        "1.0",
        &BTreeMap::from([
            ("smtp_host".into(), "127.0.0.1".into()),
            ("smtp_port".into(), "1025".into()),
            ("dashboard_url".into(), url.into()),
        ]),
    )?;
    let idle = run_pv(&["mail:open"], &environment)?;
    assert!(environment.opened_urls().is_empty());
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("mailpit", "1.0"),
        RuntimeObservedStatus::Running,
        Some("Managed Resource runtime is ready"),
    )?;
    let state = || -> anyhow::Result<_> {
        Ok((
            database.managed_resource_track("mailpit", "1.0")?,
            database.runtime_observed_states()?,
        ))
    };
    let before = state()?;
    let output = run_pv(&["mailpit:open"], &environment)?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        output.stdout,
        format!("Opened Mailpit dashboard at {url}\n")
    );
    assert!(output.stderr.is_empty());
    assert_eq!(run_pv(&["mail:open"], &environment)?, output);
    assert_eq!(environment.opened_urls(), [url, url]);
    assert_eq!(state()?, before);

    database.replace_project_managed_resources(&project.id, &[])?;
    assert_eq!(run_pv(&["mailpit:open"], &environment)?, idle);
    assert_eq!(environment.opened_urls(), [url, url]);
    Ok(())
}

#[test]
fn mailpit_open_filters_by_the_current_projects_tag() -> anyhow::Result<()> {
    let tagged = "mailpit:\n  env:\n    MAIL_URL: \"smtp://${smtp_username}:${smtp_password}@${smtp_host}:${smtp_port}\"\n";
    let (tempdir, paths, acme) = acme_project(tagged)?;
    let register = |name: &str, config: &str| {
        let path = tempdir.path().join(name);
        write_fixture(&path.join("pv.yml"), config)?;
        register_project(paths.home(), &path, Some(&format!("{name}.test")))
    };
    let acme = register_project(paths.home(), &acme, Some("acme.test"))?;
    let username = |value: &str| format!("mailpit:\n  env:\n    MAIL_USERNAME: \"{value}\"\n");
    let plain = register("plain", &username("${smtp_username}"))?;
    let prefixed = register("prefixed", &username("dev-${smtp_username}"))?;
    let untagged = register(
        "untagged",
        "mailpit:\n  env:\n    MAIL_HOST: \"${smtp_host}\"\n",
    )?;
    let invalid = register("invalid", tagged)?;
    write_fixture(&invalid.config_path, "unexpected: true\n")?;
    let stopped = register("stopped", tagged)?;
    let worktree = acme.path.join("worktrees/feat");
    write_fixture(&worktree.join("pv.yml"), tagged)?;
    write_fixture(&worktree.join(".git"), "gitdir: elsewhere\n")?;
    let unlinked_worktree = acme.path.join("worktrees/unlinked");
    write_fixture(&unlinked_worktree.join(".git"), "gitdir: elsewhere\n")?;

    let mut database = Database::open(&paths)?;
    let worktree = database.link_discovered_project(worktree_input(
        &acme,
        "feat",
        &worktree,
        ProjectMode::Served,
    ))?;
    for project in [&acme, &plain, &prefixed, &untagged, &invalid, &worktree] {
        database.replace_project_managed_resources(
            &project.id,
            &[ResourceTrack::new("mailpit", "1.0")],
        )?;
    }
    database
        .replace_project_managed_resources(&stopped.id, &[ResourceTrack::new("mailpit", "1.1")])?;
    let url = "http://127.0.0.1:8025";
    database.record_managed_resource_track_env_context(
        "mailpit",
        "1.0",
        &env_context(&[
            ("dashboard_url", url),
            ("smtp_host", "127.0.0.1"),
            ("smtp_port", "1025"),
        ]),
    )?;
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("mailpit", "1.0"),
        RuntimeObservedStatus::Running,
        None,
    )?;

    let environment = TestEnvironment::at(paths.home());
    for (directory, filter) in [
        (&acme.path.join("app"), "/search?q=tag:acme"),
        (&worktree.path, "/search?q=tag:acme-feat"),
        (&plain.path, "/search?q=tag:plain"),
        (&prefixed.path, ""),
        (&unlinked_worktree, ""),
        (&untagged.path, ""),
        (&invalid.path, ""),
        (&stopped.path, ""),
        (&tempdir.path().join("outside"), ""),
    ] {
        environment.set_current_dir(directory);
        let output = run_pv(&["mail:open"], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{directory}");
        assert_eq!(
            output.stdout,
            format!("Opened Mailpit dashboard at {url}{filter}\n"),
            "{directory}"
        );
    }

    // The tag is the username the worktree's own env sends.
    environment.set_current_dir(&worktree.path);
    assert_eq!(
        run_pv(&["project:env"], &environment)?.stdout,
        "MAIL_URL=smtp://acme-feat:pv@127.0.0.1:1025\n"
    );
    Ok(())
}
