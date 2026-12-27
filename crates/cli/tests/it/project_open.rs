use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use cli::Answer;
use insta::assert_debug_snapshot;
use state::{Database, JobsLock, PvPaths, UpdateLock, fs::canonicalize, testing::test_home};

use crate::support::prompts::Step;
use crate::support::{TestEnvironment, diagnostic_settings, run_pv, tempdir_settings};

fn directory(parent: &Utf8Path, name: &str) -> anyhow::Result<Utf8PathBuf> {
    let path = parent.join(name);
    fs_err::create_dir_all(&path)?;
    Ok(path)
}

#[test]
fn open_resolves_hostname_or_current_directory() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let project = tempdir.path().join("acme");
    let nested = directory(&project, "nested")?;
    let outside = directory(tempdir.path(), "outside")?;
    let environment = TestEnvironment::new(paths.home(), &project);
    let link = run_pv(&["link"], &environment)?;
    assert_eq!(link.exit_code, ExitCode::SUCCESS);
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    let nested = canonicalize(&nested)?;
    let primary = "open_resolves_project_primary_hostname";
    let subdomain = "open_subdomain_argument_does_not_resolve_parent_project";
    let outside_project = "open_without_current_project_fails_when_non_interactive";
    for (name, directory, args) in [
        (primary, &outside, &["open", "acme"][..]),
        (primary, &outside, &["open", "acme.test"]),
        (primary, &nested, &["open"]),
        (subdomain, &outside, &["open", "tenant.acme.test"]),
        (outside_project, &outside, &["open"]),
    ] {
        let environment = TestEnvironment::new(paths.home(), directory);
        let open = run_pv(args, &environment)?;
        let opened_urls = environment.opened_urls();
        assert_debug_snapshot!(name, (open, opened_urls));
    }
    Ok(())
}

#[test]
fn link_is_blocked_by_updates_and_allowed_during_reconciliation() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let project = directory(tempdir.path(), "acme")?;
    let environment = TestEnvironment::new(paths.home(), &project);
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    let path = canonicalize(&project)?;
    let linked = || Database::open(&paths)?.project_by_path(&path);

    state::fs::ensure_layout(&paths)?;
    let update = UpdateLock::acquire(&paths)?;
    let link = run_pv(&["link"], &environment)?;
    assert!(linked()?.is_none());
    assert_debug_snapshot!("link_rejects_update_lock_without_recording_project", link);
    drop(update);

    let _jobs = JobsLock::acquire(&paths)?;
    let link = run_pv(&["link"], &environment)?;
    assert!(linked()?.is_some());
    let unlink = run_pv(&["unlink", "acme.test"], &environment)?;
    assert!(Database::open(&paths)?.projects()?.is_empty());
    assert_debug_snapshot!(
        "project_intent_is_recorded_while_reconciliation_holds_jobs_lock",
        (link, unlink)
    );
    Ok(())
}

#[test]
fn link_rejects_invalid_mode_change_without_replacing_served_state() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let project = directory(tempdir.path(), "acme")?;
    let environment = TestEnvironment::new(paths.home(), &project);

    let initial_link = run_pv(&["link"], &environment)?;
    fs_err::write(
        project.join("pv.yml"),
        r#"serve: false
postgres:
  allocations:
    analytics:
      env:
        DATABASE_URL: "postgres://${database}"
    app:
      env:
        DATABASE_URL: "postgres://${database}"
"#,
    )?;
    let invalid_link = run_pv(&["link"], &environment)?;
    let database = Database::open(&paths)?;
    let linked = database
        .project_by_path(&canonicalize(&project)?)?
        .expect("the original link must remain");

    let mut settings = diagnostic_settings(tempdir.path());
    settings.add_filter(r#"id: "[a-z0-9]{10}""#, r#"id: "<project_id>""#);
    settings.bind(|| {
        assert_debug_snapshot!((initial_link, invalid_link, linked));
    });

    Ok(())
}

#[test]
fn link_rejects_malformed_managed_env_blocks() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let mut results = Vec::new();
    for (name, config, env_file) in [
        ("default", "env:\n  APP_NAME: acme\n", ".env"),
        ("custom", "env_file: development.env\n", "development.env"),
    ] {
        let root = tempdir.path().join(name);
        let home = root.join("home");
        let project = directory(&root, "acme")?;
        fs_err::write(project.join("pv.yml"), config)?;
        fs_err::write(project.join(env_file), "# >>> PV MANAGED\nAPP_NAME=old\n")?;
        let environment = TestEnvironment::new(&home, &project);

        let link = run_pv(&["link"], &environment)?;
        let database = Database::open(&PvPaths::for_home(&home))?;
        let linked = database
            .project_by_path(&canonicalize(&project)?)?
            .is_some();
        results.push((name, link, linked));
    }

    tempdir_settings(tempdir.path()).bind(|| assert_debug_snapshot!(results));

    Ok(())
}

#[test]
fn open_rejects_resource_only_target_and_excludes_it_from_picker() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    // Linked projects are stored by resolved path, so the current directory must be resolved too.
    let root = canonicalize(tempdir.path())?;
    let home = root.join("home");
    let resource_only = directory(&root, "resources")?;
    let served = directory(&root, "web")?;
    let outside = directory(&root, "outside")?;
    fs_err::write(resource_only.join("pv.yml"), "serve: false\n")?;
    let environment = TestEnvironment::new(&home, &resource_only).interactive([Step::Accept]);

    let link_resource_only = run_pv(&["link"], &environment)?;
    let explicit_open = run_pv(&["open", "resources"], &environment)?;
    let current_open = run_pv(&["open"], &environment)?;
    environment.set_current_dir(&served);
    let link_served = run_pv(&["link"], &environment)?;
    environment.set_current_dir(&outside);
    let picker_open = run_pv(&["open"], &environment)?;
    let opened_urls = environment.opened_urls();

    tempdir_settings(&root).bind(|| {
        assert_debug_snapshot!((
            link_resource_only,
            explicit_open,
            current_open,
            link_served,
            picker_open,
            opened_urls
        ));
    });

    Ok(())
}

#[test]
fn open_project_picker_sorts_projects_by_primary_hostname() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let first_by_slug = directory(tempdir.path(), "alpha-project")?;
    let second_by_slug = directory(tempdir.path(), "zeta-project")?;
    let outside = directory(tempdir.path(), "outside")?;
    let environment = TestEnvironment::new(&home, &first_by_slug)
        .interactive([Step::Answer(Answer::Selected(1))]);

    let link_zeta = run_pv(&["link", "--hostname", "zeta"], &environment)?;
    environment.set_current_dir(&second_by_slug);
    let link_alpha = run_pv(&["link", "--hostname", "alpha"], &environment)?;
    environment.set_current_dir(&outside);
    let open = run_pv(&["open"], &environment)?;
    let opened_urls = environment.opened_urls();

    tempdir_settings(tempdir.path()).bind(|| {
        assert_debug_snapshot!((
            link_zeta,
            link_alpha,
            open,
            opened_urls,
            environment.prompts.transcript()
        ));
    });

    Ok(())
}
