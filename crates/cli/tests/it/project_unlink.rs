use std::process::ExitCode;

use crate::support::{TestEnvironment, acme_project, run_pv, tempdir_settings};
use camino_tempfile::Utf8TempDir;
use insta::assert_debug_snapshot;
use state::testing::project_input;
use state::{Database, LinkDiscoveredProjectInput, ProjectMode, ProjectRecord, PvPaths};

fn linked_project() -> anyhow::Result<(Utf8TempDir, PvPaths, ProjectRecord)> {
    let (root, paths, path) = acme_project("php: 8.4\n")?;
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
        selected.push(
            database.link_discovered_project(LinkDiscoveredProjectInput {
                source_project_id: source.id.clone(),
                worktree_id: id.to_owned(),
                worktree_name: name.to_owned(),
                config_path: path.join("pv.yml"),
                path,
                mode: ProjectMode::Served,
            })?,
        );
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
fn unlink_resolves_resource_only_slug_and_leaves_managed_env_block() -> anyhow::Result<()> {
    let (tempdir, paths, project_path) = acme_project("serve: false\n")?;
    let env_path = project_path.join(".env");
    let env_before = "USER_VALUE=kept\n# >>> PV MANAGED\nAPP_NAME=acme\n# <<< PV MANAGED\n";
    state::fs::write_sensitive_file(&env_path, env_before)?;
    let environment = TestEnvironment::new(paths.home(), &project_path);

    let link = run_pv(&["link"], &environment)?;
    let unlink = run_pv(&["unlink", "acme"], &environment)?;
    let database = Database::open(&paths)?;

    assert!(database.projects()?.is_empty());
    assert_eq!(state::fs::read_to_string(&env_path)?, env_before);
    tempdir_settings(tempdir.path()).bind(|| assert_debug_snapshot!((link, unlink, env_before)));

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
