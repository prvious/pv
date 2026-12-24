use std::process::ExitCode;
use std::time::SystemTime;

use crate::support::{TestEnvironment, run_pv, tempdir_settings};
use camino_tempfile::Utf8TempDir;
use insta::assert_debug_snapshot;
use pv_fake::acme_project;
use state::testing::{execute_batch, project_input, worktree_input};
use state::{CleanupDelay, Database, ProjectMode, ProjectRecord, PvPaths};

fn linked_project() -> anyhow::Result<(Utf8TempDir, PvPaths, ProjectRecord)> {
    let (root, paths, path) = acme_project("php: 8.4\n")?;
    let path = state::fs::canonicalize(&path)?;
    let project = Database::open(&paths)?
        .link_project(project_input(&path, "acme.test", Some("8.4")))?
        .project;
    Ok((root, paths, project))
}

#[test]
fn unlink_removes_tls_only_for_the_selected_project_and_its_worktrees() -> anyhow::Result<()> {
    let (root, paths, source) = linked_project()?;
    let environment = TestEnvironment::new(paths.home(), &source.path);
    let mut database = Database::open(&paths)?;
    let other_path = root.path().join("other");
    let other = database
        .link_project(project_input(&other_path, "other.test", None))?
        .project;
    let other_key = paths.project_tls_private_key(&other.id);
    state::fs::write_sensitive_file(&other_key, "keep")?;
    let mut selected = Vec::new();
    // Insert in reverse ID order. Output follows worktree IDs, even when slugs sort differently.
    for (id, name) in [("w2", "alpha"), ("w1", "feat")] {
        let path = root.path().join("worktrees").join(name);
        let input = worktree_input(&source, id, &path, ProjectMode::Served);
        selected.push(database.link_discovered_project(input)?);
    }
    selected.push(source);
    for project in &selected {
        state::fs::write_sensitive_file(&project.config_path, "php: 8.4\n")?;
        state::fs::write_sensitive_file(&paths.project_tls_certificate(&project.id), "cert")?;
        state::fs::write_sensitive_file(&paths.project_tls_private_key(&project.id), "key")?;
    }

    let group = run_pv(&["unlink", "acme.test"], &environment)?;
    for project in selected {
        assert!(!paths.project_tls_dir(&project.id).exists());
        assert_eq!(
            state::fs::read_to_string(&project.config_path)?,
            "php: 8.4\n"
        );
    }
    assert_eq!(state::fs::read_to_string(&other_key)?, "keep");
    assert_eq!(database.projects()?.len(), 1);

    let single = run_pv(&["unlink", "other.test"], &environment)?;
    assert!(database.projects()?.is_empty());
    assert!(!paths.project_tls_dir(&other.id).exists());
    tempdir_settings(root.path()).bind(|| assert_debug_snapshot!((group, single)));
    Ok(())
}

#[test]
fn unlink_resolves_resource_only_slug_and_clears_managed_env_block() -> anyhow::Result<()> {
    let (tempdir, paths, project_path) = acme_project("serve: false\nenv_file: .env.local\n")?;
    let env_path = project_path.join(".env.local");
    let env_before =
        "USER_VALUE=kept\n# pv: APP_NAME=user\n# >>> PV MANAGED\nAPP_NAME=acme\n# <<< PV MANAGED\n";
    state::fs::write_sensitive_file(&env_path, env_before)?;
    let environment = TestEnvironment::new(paths.home(), &project_path);

    let link = run_pv(&["link"], &environment)?;
    let unlink = run_pv(&["unlink", "acme"], &environment)?;
    let database = Database::open(&paths)?;

    assert!(database.projects()?.is_empty());
    let env_after = state::fs::read_to_string(&env_path)?;
    tempdir_settings(tempdir.path())
        .bind(|| assert_debug_snapshot!((link, unlink, env_before, env_after)));

    Ok(())
}

#[test]
fn unlink_says_when_the_data_is_deleted_and_link_takes_it_back() -> anyhow::Result<()> {
    let (root, paths, source) = linked_project()?;
    let environment = TestEnvironment::new(paths.home(), root.path());
    let mut database = Database::open(&paths)?;
    let allocate = |database: &mut Database, project: &ProjectRecord, names: &[&str]| {
        let generated = names
            .iter()
            .map(|name| format!("{}.{name}.", project.slug))
            .collect::<Vec<_>>();
        let allocations = names
            .iter()
            .zip(&generated)
            .map(|(&name, generated)| (name, generated.as_str()))
            .collect::<Vec<_>>();
        database.replace_project_resource_allocations(&project.id, "redis", "8.8", &allocations)
    };
    allocate(&mut database, &source, &["cache", "queue"])?;
    // One worktree has data, and the other has none to mention.
    for (id, name, names) in [("w1", "feat", &["cache"][..]), ("w2", "fix", &[])] {
        let path = root.path().join("worktrees").join(name);
        state::fs::ensure_user_dir(&path)?;
        let input = worktree_input(&source, id, &path, ProjectMode::Served);
        let project = database.link_discovered_project(input)?;
        allocate(&mut database, &project, names)?;
    }

    let source_path = source.path.as_str();
    let unlinked = run_pv(&["unlink", "acme"], &environment)?;
    let relinked = run_pv(&["link", source_path], &environment)?;
    assert_eq!(
        database
            .project_by_path(&source.path)?
            .map(|project| project.slug),
        Some(source.slug)
    );
    database.record_cleanup_delay(CleanupDelay::Never)?;
    let kept = run_pv(&["unlink", "acme"], &environment)?;
    let moved_path = root.path().join("moved/acme");
    state::fs::ensure_user_dir(&root.path().join("moved"))?;
    state::fs::rename(&source.path, &moved_path)?;
    let moved = run_pv(&["link", moved_path.as_str()], &environment)?;
    let renamed = ["link", moved_path.as_str(), "--hostname", "shop.test"];
    run_pv(&renamed, &environment)?;
    let custom_hostname = run_pv(&["unlink", "acme"], &environment)?;

    tempdir_settings(root.path()).bind(|| {
        assert_debug_snapshot!(
            [unlinked, relinked, kept, moved, custom_hostname]
                .map(|output| (output.exit_code, output.stdout))
        );
    });
    Ok(())
}

#[test]
fn data_outlasts_the_prepare_hook_of_the_link_that_takes_it_back() -> anyhow::Result<()> {
    // The worktree's data is the only trace of a source that had none itself.
    for source_has_data in [true, false] {
        let (root, paths, source) = linked_project()?;
        let mut database = Database::open(&paths)?;
        let path = root.path().join("worktrees/feat");
        let input = worktree_input(&source, "w1", &path, ProjectMode::Served);
        let worktree = database.link_discovered_project(input)?;
        let other_path = root.path().join("other");
        let other = database
            .link_project(project_input(&other_path, "other.test", None))?
            .project;
        let with_data = [&worktree, &other, &source];
        for project in &with_data[..if source_has_data { 3 } else { 2 }] {
            let prefix = format!("{}.", project.slug);
            let cache = [("cache", prefix.as_str())];
            database.replace_project_resource_allocations(&project.id, "redis", "8.8", &cache)?;
        }
        database.unlink_project(&source.id)?;
        database.unlink_project(&other.id)?;
        execute_batch(
            &mut database,
            "UPDATE pending_cleanups SET created_at = '2000-01-01T00:00:00Z'",
        )?;

        // The hook fails, so the Project isn't linked and its data still waits.
        let config = "php: 8.4\nhooks:\n  prepare:\n    - exit 1\n";
        state::fs::write_sensitive_file(&source.config_path, config)?;
        database.approve_hook_commands(&source.path, &["exit 1".to_owned()])?;
        let environment = TestEnvironment::new(paths.home(), &source.path);
        let linked = run_pv(&["link"], &environment)?;

        assert_ne!(linked.exit_code, ExitCode::SUCCESS);
        let restarted = database
            .pending_cleanups()?
            .into_iter()
            .map(|cleanup| (cleanup.project_slug, cleanup.queued_at.year() > 2000))
            .collect::<Vec<_>>();
        let mut expected = vec![("acme-feat", true), ("acme", true), ("other", false)];
        expected.retain(|(slug, _)| source_has_data || *slug != "acme");
        assert_eq!(
            restarted,
            expected
                .into_iter()
                .map(|(slug, restarted)| (slug.to_owned(), restarted))
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

#[test]
fn link_follows_a_project_whose_folder_moved_while_it_was_linked() -> anyhow::Result<()> {
    for (name, config) in [
        ("served", "php: 8.4\n"),
        ("resource_only", "serve: false\n"),
    ] {
        let (root, paths, path) = acme_project(config)?;
        let environment = TestEnvironment::new(paths.home(), root.path());
        run_pv(
            &["link", path.as_str(), "--hostname", "shop.test"],
            &environment,
        )?;
        let mut database = Database::open(&paths)?;
        let linked = database.projects()?.remove(0);
        let cache = [("cache", "acme.cache.")];
        database.replace_project_resource_allocations(&linked.id, "redis", "8.8", &cache)?;
        database.record_missing_since(&linked.id, Some(SystemTime::UNIX_EPOCH.into()))?;

        // The folder that held the Project was renamed.
        let moved = root.path().join("renamed/acme");
        state::fs::ensure_user_dir(&root.path().join("renamed"))?;
        state::fs::rename(&path, &moved)?;

        // A failed prepare hook leaves the Project where it was.
        let config_path = moved.join("pv.yml");
        let failing = format!("{config}hooks:\n  prepare:\n    - exit 1\n");
        state::fs::write_sensitive_file(&config_path, &failing)?;
        let folder = state::fs::canonicalize(&moved)?;
        database.approve_hook_commands(&folder, &["exit 1".to_owned()])?;
        let failed = run_pv(&["link", moved.as_str()], &environment)?;
        assert_ne!(failed.exit_code, ExitCode::SUCCESS);
        assert_eq!(database.projects()?[0].path, linked.path);
        assert!(database.projects()?[0].removal_at.is_some());

        state::fs::write_sensitive_file(&config_path, config)?;
        let output = run_pv(&["link", moved.as_str()], &environment)?;

        let [followed] = database.projects()?.try_into().unwrap();
        assert_eq!(followed.id, linked.id);
        assert_eq!(followed.slug, linked.slug);
        assert_eq!(followed.primary_hostname, linked.primary_hostname);
        assert_eq!(followed.path, folder);
        assert_eq!(followed.removal_at, None);
        assert_eq!(database.resource_allocations(&linked.id, "redis")?.len(), 1);
        tempdir_settings(root.path())
            .bind(|| assert_debug_snapshot!(format!("link_follows_{name}"), output));
    }
    Ok(())
}

#[test]
fn unlink_succeeds_when_an_env_file_cannot_be_cleared() -> anyhow::Result<()> {
    const BLOCK: &str = "# >>> PV MANAGED\nAPP_NAME=acme\n# <<< PV MANAGED\n";
    const CLEARED: &str = "# >>> PV MANAGED\n# <<< PV MANAGED\n";
    const DAMAGED: &str = "# >>> PV MANAGED\nAPP_NAME=acme\n";
    let mut warnings = Vec::new();
    for (name, config, before, after) in [
        ("cleared", Some("php: 8.4\n"), Some(BLOCK), Some(CLEARED)),
        ("no-config", None, Some(BLOCK), Some(BLOCK)),
        ("no-env-file", Some("php: 8.4\n"), None, None),
        ("damaged", Some("php: 8.4\n"), Some(DAMAGED), Some(DAMAGED)),
        (
            "unreadable-config",
            Some("php: ["),
            Some(BLOCK),
            Some(BLOCK),
        ),
        ("missing-folder", None, None, None),
    ] {
        let (root, paths, source) = linked_project()?;
        // A worktree goes with its source, and its env file is handled the same way.
        let path = root.path().join("worktrees").join(name);
        let input = worktree_input(&source, "w1", &path, ProjectMode::Served);
        let worktree = Database::open(&paths)?.link_discovered_project(input)?;
        let projects = [source.path, worktree.path];
        for project in &projects {
            state::fs::remove_file_if_exists(&project.join("pv.yml"))?;
            for (file, content) in [("pv.yml", config), (".env", before)] {
                if let Some(content) = content {
                    state::fs::write_sensitive_file(&project.join(file), content)?;
                }
            }
            if name == "missing-folder" {
                state::fs::remove_dir_all_if_exists(project)?;
            }
        }

        let environment = TestEnvironment::new(paths.home(), root.path());
        let output = run_pv(&["unlink", "acme"], &environment)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{name}");
        assert!(Database::open(&paths)?.projects()?.is_empty(), "{name}");
        for project in &projects {
            assert_eq!(
                state::fs::read_optional_to_string(&project.join(".env"))?.as_deref(),
                after,
                "{name}"
            );
        }
        let stderr = output.stderr.replace(root.path().as_str(), "<tempdir>");
        warnings.push((name, stderr));
    }
    assert_debug_snapshot!(warnings);
    Ok(())
}

#[test]
fn unlink_names_an_unknown_selector_instead_of_the_directory() -> anyhow::Result<()> {
    let (_tempdir, paths, project) = linked_project()?;
    let environment = TestEnvironment::new(paths.home(), &project.path);

    let hostname = run_pv(&["unlink", "typo.test"], &environment)?;
    let slug = run_pv(&["unlink", "typo"], &environment)?;

    assert_eq!(hostname.exit_code, ExitCode::FAILURE);
    assert_eq!(slug.exit_code, ExitCode::FAILURE);
    assert_eq!(Database::open(&paths)?.projects()?.len(), 1);
    assert_debug_snapshot!((hostname.stderr, slug.stderr));

    Ok(())
}

#[test]
fn commands_in_an_unlinked_worktree_inside_a_project_do_not_resolve_that_project()
-> anyhow::Result<()> {
    let (tempdir, paths, project) = linked_project()?;
    let worktree_path = project.path.join(".claude/worktrees/happy-otter");
    state::fs::ensure_user_dir(&project.path.join(".git"))?;
    state::fs::write_sensitive_file(
        &worktree_path.join(".git"),
        "gitdir: ../../../.git/worktrees/happy-otter\n",
    )?;
    let environment = TestEnvironment::new(paths.home(), &worktree_path.join("app"));

    let outputs = [
        run_pv(&["unlink"], &environment)?,
        run_pv(&["project:env"], &environment)?,
        run_pv(&["open"], &environment)?,
    ];

    assert!(
        outputs
            .iter()
            .all(|output| output.exit_code == ExitCode::FAILURE)
    );
    assert_eq!(Database::open(&paths)?.projects()?.len(), 1);
    tempdir_settings(tempdir.path())
        .bind(|| assert_debug_snapshot!(outputs.map(|output| output.stderr)));

    Ok(())
}
