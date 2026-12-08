use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use state::{
    Database, LinkProjectInput, ProjectRecord, PvPaths, ResourceAllocationInput,
    WorktreeDiscoveryIssue, WorktreeDiscoveryIssueKind, WorktreeDiscoveryStatus,
};

#[cfg(target_os = "macos")]
use crate::hooks::DaemonHooks;
#[cfg(target_os = "macos")]
use crate::worktrees::discover_worktrees_with_hooks;
use crate::worktrees::{
    WorktreeChange, discover_worktrees, hook_approval_folder, plan_worktree_changes,
};

/// A discovered Project's worktree ID, slug, hostname, and path under the fixture root.
type Discovered = (String, String, Option<String>, String);

/// A PV home and a code directory holding repositories in the layout Git 2.53 writes for
/// worktrees.
struct Fixture {
    _tempdir: Utf8TempDir,
    root: Utf8PathBuf,
    paths: PvPaths,
}

impl Fixture {
    fn new() -> Result<Self> {
        let tempdir = tempdir()?;
        // Discovery compares canonical paths, and macOS temporary directories sit behind a
        // symlink.
        let root = state::fs::canonicalize(tempdir.path())?;
        let paths = PvPaths::for_home(root.join("home"));

        Ok(Self {
            _tempdir: tempdir,
            root,
            paths,
        })
    }

    /// A main checkout: a directory holding a `.git` directory.
    fn main_checkout(&self, name: &str) -> Result<Utf8PathBuf> {
        let checkout = self.root.join(name);
        state::fs::ensure_user_dir(&checkout.join(".git"))?;

        Ok(checkout)
    }

    /// Registers a linked worktree the way `git worktree add` does: an entry directory under the
    /// main checkout's `.git/worktrees/` whose `gitdir` names the checkout's `.git` file.
    fn add_worktree(&self, main: &Utf8Path, entry: &str, checkout: &str) -> Result<Utf8PathBuf> {
        let entry_dir = main.join(".git/worktrees").join(entry);
        let checkout = self.root.join(checkout);
        state::fs::write_sensitive_file(&entry_dir.join("gitdir"), &format!("{checkout}/.git\n"))?;
        state::fs::write_sensitive_file(&entry_dir.join("commondir"), "../..\n")?;
        state::fs::write_sensitive_file(&checkout.join(".git"), &format!("gitdir: {entry_dir}\n"))?;

        Ok(entry_dir)
    }

    fn link(&self, path: &str, hostname: &str) -> Result<ProjectRecord> {
        let path = self.root.join(path);
        state::fs::ensure_user_dir(&path)?;

        Ok(Database::open(&self.paths)?
            .link_project(LinkProjectInput {
                original_path: path.clone(),
                primary_hostname: hostname.to_string(),
                config_path: path.join("pv.yml"),
                desired_php_track: None,
                path,
            })?
            .project)
    }

    fn discovered(&self) -> Result<Vec<Discovered>> {
        let database = Database::open(&self.paths)?;

        database
            .discovered_projects()?
            .into_iter()
            .map(|discovered| {
                let project = database
                    .project_by_id(&discovered.project_id)?
                    .ok_or_else(|| {
                        anyhow!("discovered Project {} is missing", discovered.project_id)
                    })?;
                Ok((
                    discovered.worktree_id,
                    project.slug,
                    project.primary_hostname,
                    project.path.strip_prefix(&self.root)?.to_string(),
                ))
            })
            .collect()
    }

    fn pending_changes(&self) -> Result<Vec<WorktreeChange>> {
        Ok(plan_worktree_changes(&Database::open(&self.paths)?)?.changes)
    }

    fn remove(&self, path: &Utf8Path) -> Result<()> {
        Ok(state::fs::delete_dir_all(path)?)
    }
}

fn worktree_id(entry_dir: &Utf8Path) -> Result<String> {
    Ok(state::fs::read_to_string(&entry_dir.join("pv-id"))?
        .trim()
        .to_string())
}

#[test]
fn discovery_links_follows_and_unlinks_worktrees() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo", "repo.test")?;
    let entry = fixture.add_worktree(&repo, "feat", "worktrees/feat")?;

    discover_worktrees(&fixture.paths)?;
    let worktree_id = worktree_id(&entry)?;
    let linked = fixture.discovered()?;
    let settled = fixture.pending_changes()?;

    // `git worktree move` rewrites the entry's `gitdir` and moves the checkout.
    fixture.remove(&fixture.root.join("worktrees/feat"))?;
    fixture.add_worktree(&repo, "feat", "moved/feat")?;
    discover_worktrees(&fixture.paths)?;
    let moved = fixture.discovered()?;

    // `git worktree remove` deletes the checkout and the entry.
    fixture.remove(&fixture.root.join("moved/feat"))?;
    fixture.remove(&entry)?;
    discover_worktrees(&fixture.paths)?;
    let removed = fixture.discovered()?;

    let feat = |path: &str| {
        (
            worktree_id.clone(),
            "repo-feat".to_string(),
            Some("repo-feat.test".to_string()),
            path.to_string(),
        )
    };
    assert_eq!(linked, [feat("worktrees/feat")]);
    assert!(settled.is_empty(), "nothing left to change: {settled:?}");
    assert_eq!(moved, [feat("moved/feat")]);
    assert!(removed.is_empty());
    assert!(
        Database::open(&fixture.paths)?
            .project_by_path(&repo)?
            .is_some(),
        "the source stays linked"
    );

    Ok(())
}

#[test]
fn discovery_tells_a_recreated_worktree_from_one_that_lost_its_id() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo", "repo.test")?;
    let entry = fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    discover_worktrees(&fixture.paths)?;
    let first_id = worktree_id(&entry)?;

    // Removed and added again while PV wasn't running: Git reuses the entry name, and the new
    // entry has no ID file.
    fixture.remove(&fixture.root.join("worktrees/feat"))?;
    fixture.remove(&entry)?;
    fixture.add_worktree(&repo, "feat", "worktrees/feat-again")?;
    discover_worktrees(&fixture.paths)?;
    let second_id = worktree_id(&entry)?;
    let recreated = fixture.discovered()?;

    // An entry that lost its ID file is the same worktree while its path still matches.
    state::fs::remove_file(&entry.join("pv-id"))?;
    discover_worktrees(&fixture.paths)?;
    let restored_id = worktree_id(&entry)?;

    assert_ne!(first_id, second_id);
    assert_eq!(
        recreated,
        [(
            second_id.clone(),
            "repo-feat-again".to_string(),
            Some("repo-feat-again.test".to_string()),
            "worktrees/feat-again".to_string()
        )]
    );
    assert_eq!(restored_id, second_id);
    assert_eq!(fixture.discovered()?, recreated);

    Ok(())
}

#[test]
fn discovery_maps_a_subfolder_source_and_skips_what_it_does_not_own() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo/apps/web", "web.test")?;
    fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    state::fs::ensure_user_dir(&fixture.root.join("worktrees/feat/apps/web"))?;
    // This worktree's branch has no `apps/web` yet.
    fixture.add_worktree(&repo, "early", "worktrees/early")?;
    // The user linked this one by hand.
    fixture.add_worktree(&repo, "mine", "worktrees/mine")?;
    fixture.link("worktrees/mine/apps/web", "mine.test")?;
    // A Project inside a linked worktree, whose `.git` is a file, is never a source.
    fixture.link("worktrees/early", "early.test")?;

    discover_worktrees(&fixture.paths)?;
    let discovered = fixture.discovered()?;

    assert_eq!(
        discovered
            .into_iter()
            .map(|(_worktree_id, slug, _hostname, path)| (slug, path))
            .collect::<Vec<_>>(),
        [(
            "web-feat".to_string(),
            "worktrees/feat/apps/web".to_string()
        )]
    );
    assert!(fixture.pending_changes()?.is_empty());

    Ok(())
}

#[test]
fn discovery_removes_nothing_but_still_links_while_an_entry_is_unreadable() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    let source = fixture.link("repo", "repo.test")?;
    let old = ["old-a", "old-b", "old-c", "old-d"];
    let paths = old.map(|name| fixture.root.join("worktrees").join(name));
    let entries = old
        .iter()
        .map(|name| fixture.add_worktree(&repo, name, &format!("worktrees/{name}")))
        .collect::<Result<Vec<_>>>()?;
    let removed = fixture.add_worktree(&repo, "removed", "worktrees/removed")?;
    let opted_out = fixture.add_worktree(&repo, "opted-out", "worktrees/opted-out")?;
    discover_worktrees(&fixture.paths)?;
    let mut database = Database::open(&fixture.paths)?;
    let removed_project = database
        .project_by_path(&fixture.root.join("worktrees/removed"))?
        .ok_or_else(|| anyhow!("missing removed Project"))?;
    database.replace_project_resource_allocations(
        &removed_project.id,
        "mysql",
        "8.4",
        &[ResourceAllocationInput {
            allocation_name: "app".to_owned(),
            generated_name: "repo_removed_app".to_owned(),
        }],
    )?;
    let opted_out_project = database
        .project_by_path(&fixture.root.join("worktrees/opted-out"))?
        .ok_or_else(|| anyhow!("missing opted-out Project"))?;
    database.unlink_project(&opted_out_project.id)?;

    // Some tools leave the entry directories and PV IDs when they discard checkouts.
    for (entry, path) in entries.iter().zip(&paths) {
        fixture.remove(path)?;
        state::fs::remove_file(&entry.join("gitdir"))?;
    }
    fixture.remove(&removed)?;
    fixture.remove(&opted_out)?;
    let added = ["new-a", "new-b", "new-c", "new-d"];
    for name in added {
        fixture.add_worktree(&repo, name, &format!("worktrees/{name}"))?;
    }
    // Git writes a relative gitdir when worktree.useRelativePaths is on.
    state::fs::write_sensitive_file(
        &repo.join(".git/worktrees/new-a/gitdir"),
        "../../../../worktrees/new-a/.git\n",
    )?;
    discover_worktrees(&fixture.paths)?;
    let observations = database.worktree_discovery_observations()?;
    let [observation] = observations.as_slice() else {
        return Err(anyhow!("expected one observation, got {observations:?}"));
    };
    assert_eq!(observation.source_project_id, source.id);
    assert_eq!(observation.checkout, repo);
    assert_eq!(observation.status, WorktreeDiscoveryStatus::Partial);
    let expected = entries
        .iter()
        .map(|entry| {
            Ok(WorktreeDiscoveryIssue {
                entry_dir: entry.clone(),
                kind: WorktreeDiscoveryIssueKind::GitdirMissing,
                worktree_path: None,
                worktree_id: Some(worktree_id(entry)?),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(
        observation
            .issues
            .iter()
            .map(|record| &record.issue)
            .collect::<Vec<_>>(),
        expected.iter().collect::<Vec<_>>()
    );
    assert_eq!(fixture.discovered()?.len(), 9);
    assert_eq!(database.worktree_opt_outs()?.len(), 1);
    assert!(database.pending_cleanups()?.is_empty());
    for name in added {
        assert!(
            database
                .project_by_path(&fixture.root.join("worktrees").join(name))?
                .is_some()
        );
    }

    // A relative gitdir is valid even when the checkout is absent. One recovered entry must
    // not allow cleanup while the other registrations remain unreadable.
    state::fs::write_sensitive_file(
        &entries[0].join("gitdir"),
        "../../../../worktrees/old-a/.git\n",
    )?;
    discover_worktrees(&fixture.paths)?;
    let remaining = database.worktree_discovery_observations()?;
    assert_eq!(
        remaining[0]
            .issues
            .iter()
            .map(|record| &record.issue)
            .collect::<Vec<_>>(),
        expected[1..].iter().collect::<Vec<_>>()
    );
    assert_eq!(fixture.discovered()?.len(), 9);
    assert_eq!(database.worktree_opt_outs()?.len(), 1);
    assert!(database.pending_cleanups()?.is_empty());

    for entry in &entries[1..] {
        fixture.remove(entry)?;
    }
    discover_worktrees(&fixture.paths)?;
    assert_eq!(fixture.discovered()?.len(), 5);
    assert!(database.project_by_path(&paths[0])?.is_some());
    assert!(database.worktree_opt_outs()?.is_empty());
    assert_eq!(
        database.pending_cleanups()?[0].generated_name,
        "repo_removed_app"
    );
    assert!(database.worktree_discovery_observations()?.is_empty());

    Ok(())
}

#[test]
fn blocked_discovery_is_kept_while_the_source_is_unavailable_and_cleared_on_unlink() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    let source = fixture.link("repo", "repo.test")?;
    fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    discover_worktrees(&fixture.paths)?;
    let before = fixture.discovered()?;
    let registrations = repo.join(".git/worktrees");
    state::fs::rename(&registrations, &repo.join(".git/saved-worktrees"))?;
    // A file in place of the directory makes enumeration fail even for a privileged test runner.
    state::fs::write_sensitive_file(&registrations, "")?;
    discover_worktrees(&fixture.paths)?;
    let mut database = Database::open(&fixture.paths)?;
    let observations = database.worktree_discovery_observations()?;
    let [blocked] = observations.as_slice() else {
        return Err(anyhow!("expected one observation, got {observations:?}"));
    };
    assert_eq!(blocked.status, WorktreeDiscoveryStatus::Blocked);
    assert_eq!(
        blocked.issues[0].issue.kind,
        WorktreeDiscoveryIssueKind::RegistrationDirectoryUnreadable
    );
    assert_eq!(blocked.issues[0].issue.entry_dir, registrations);
    assert_eq!(fixture.discovered()?, before);

    state::fs::rename(&repo, &fixture.root.join("unavailable"))?;
    discover_worktrees(&fixture.paths)?;
    assert_eq!(database.worktree_discovery_observations()?, observations);
    assert_eq!(fixture.discovered()?, before);

    database.unlink_project(&source.id)?;
    let recorded = database.record_worktree_discovery(
        &source.id,
        &repo,
        blocked.status,
        blocked
            .issues
            .iter()
            .map(|record| record.issue.clone())
            .collect(),
    )?;
    assert!(!recorded);
    assert_eq!(
        state::testing::query_i64(
            &database,
            "SELECT count(*) FROM observed_states WHERE subject_kind = 'project_worktree_discovery'"
        )?,
        0
    );
    assert!(fixture.discovered()?.is_empty());

    Ok(())
}

#[test]
fn discovery_changes_nothing_while_an_entry_is_half_written_or_corrupt() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo", "repo.test")?;
    let entry = fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    discover_worktrees(&fixture.paths)?;
    let before = fixture.discovered()?;
    let database = Database::open(&fixture.paths)?;
    let gitdir = state::fs::read_to_string(&entry.join("gitdir"))?;
    let worktree_id = worktree_id(&entry)?;

    // Git truncates `gitdir` before writing it during `git worktree move` or `repair`.
    for contents in ["", "/Users/me/Co"] {
        state::fs::write_sensitive_file(&entry.join("gitdir"), contents)?;
        discover_worktrees(&fixture.paths)?;
        assert_eq!(fixture.discovered()?, before, "gitdir {contents:?}");
        let observation = database.worktree_discovery_observations()?;
        assert_eq!(
            observation[0].issues[0].issue.kind,
            WorktreeDiscoveryIssueKind::GitdirUnreadable
        );
    }
    state::fs::write_sensitive_file(&entry.join("gitdir"), &gitdir)?;
    // A `pv-id` PV would never write, such as one longer than a worktree ID can be.
    state::fs::write_sensitive_file(&entry.join("pv-id"), &"a".repeat(64))?;
    discover_worktrees(&fixture.paths)?;
    let after_corrupt_id = fixture.discovered()?;
    let invalid = database.worktree_discovery_observations()?;
    assert_eq!(
        invalid[0].issues[0].issue,
        WorktreeDiscoveryIssue {
            entry_dir: entry.clone(),
            kind: WorktreeDiscoveryIssueKind::InvalidPvId,
            worktree_path: Some(fixture.root.join("worktrees/feat")),
            worktree_id: None,
        }
    );
    state::fs::write_sensitive_file(&entry.join("pv-id"), &worktree_id)?;
    let after_repair = fixture.discovered()?;
    // Two entries holding one ID, as after copying a `pv-id` by hand.
    let copy = fixture.add_worktree(&repo, "copy", "worktrees/copy")?;
    discover_worktrees(&fixture.paths)?;
    let with_copy = fixture.discovered()?;
    state::fs::write_sensitive_file(&copy.join("pv-id"), &worktree_id)?;
    discover_worktrees(&fixture.paths)?;

    assert_eq!(after_corrupt_id, before);
    let repeated = database.worktree_discovery_observations()?;
    let repeated = repeated[0]
        .issues
        .iter()
        .map(|record| {
            (
                record.issue.kind,
                record.issue.entry_dir.as_path(),
                record.issue.worktree_id.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        repeated,
        [
            (
                WorktreeDiscoveryIssueKind::RepeatedPvId,
                copy.as_path(),
                None
            ),
            (
                WorktreeDiscoveryIssueKind::RepeatedPvId,
                entry.as_path(),
                None
            ),
        ]
    );
    assert_eq!(after_repair, before);
    assert_eq!(with_copy.len(), 2);
    assert_eq!(fixture.discovered()?, with_copy);

    Ok(())
}

#[test]
fn every_source_in_a_repository_links_its_part_of_a_new_worktree_in_one_run() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo/apps/web", "web.test")?;
    fixture.link("repo/apps/api", "api.test")?;
    let entry = fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    for app in ["web", "api"] {
        state::fs::ensure_user_dir(&fixture.root.join("worktrees/feat/apps").join(app))?;
    }

    discover_worktrees(&fixture.paths)?;
    let worktree_id = worktree_id(&entry)?;

    assert_eq!(
        fixture
            .discovered()?
            .into_iter()
            .map(|(id, slug, _hostname, path)| (id == worktree_id, slug, path))
            .collect::<std::collections::BTreeSet<_>>(),
        [
            (
                true,
                "api-feat".to_string(),
                "worktrees/feat/apps/api".to_string()
            ),
            (
                true,
                "web-feat".to_string(),
                "worktrees/feat/apps/web".to_string()
            ),
        ]
        .into_iter()
        .collect()
    );

    Ok(())
}

#[test]
fn an_unlinked_worktree_stays_unlinked_until_git_drops_it() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    let source = fixture.link("repo", "repo.test")?;
    let entry = fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    discover_worktrees(&fixture.paths)?;
    let Some((_worktree_id, slug, _hostname, _path)) = fixture.discovered()?.pop() else {
        return Err(anyhow!("feat wasn't discovered"));
    };
    let mut database = Database::open(&fixture.paths)?;
    let Some(feat) = database.project_by_slug(&slug)? else {
        return Err(anyhow!("feat has no Project"));
    };

    database.unlink_project(&feat.id)?;
    discover_worktrees(&fixture.paths)?;
    let after_unlink = (fixture.discovered()?, fixture.pending_changes()?);
    fixture.remove(&entry)?;
    discover_worktrees(&fixture.paths)?;
    let opt_outs = Database::open(&fixture.paths)?.worktree_opt_outs()?;

    assert_eq!(after_unlink, (Vec::new(), Vec::new()));
    assert!(
        opt_outs.is_empty(),
        "Git dropped the worktree: {opt_outs:?}"
    );
    assert!(
        Database::open(&fixture.paths)?
            .project_by_id(&source.id)?
            .is_some()
    );

    Ok(())
}

#[test]
fn discovery_copies_the_source_env_file_without_the_sources_pv_values() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo", "repo.test")?;
    state::fs::write_sensitive_file(
        &repo.join(".env"),
        "# pv: APP_URL=https://user.test\nAPP_KEY=base64:secret\n# >>> PV MANAGED\n\
         APP_URL=https://repo.test\nDB_DATABASE=repo_app\n# <<< PV MANAGED\n",
    )?;
    fixture.add_worktree(&repo, "feat", "worktrees/feat")?;

    discover_worktrees(&fixture.paths)?;

    // Reconciliation fills the empty block with the worktree's own values.
    assert_eq!(
        state::fs::read_to_string(&fixture.root.join("worktrees/feat/.env"))?,
        "APP_URL=https://user.test\nAPP_KEY=base64:secret\n# >>> PV MANAGED\n# <<< PV MANAGED\n"
    );
    assert_eq!(fixture.discovered()?.len(), 1);

    Ok(())
}

#[test]
fn the_env_copy_respects_env_file_and_never_overwrites() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo", "repo.test")?;
    state::fs::write_sensitive_file(&repo.join(".env"), "APP_KEY=base64:secret\n")?;
    // This branch keeps its env in `.env.local`.
    fixture.add_worktree(&repo, "custom", "worktrees/custom")?;
    let custom = fixture.root.join("worktrees/custom");
    state::fs::write_sensitive_file(&custom.join("pv.yml"), "env_file: .env.local\n")?;
    // This worktree already has its own env file.
    fixture.add_worktree(&repo, "own", "worktrees/own")?;
    let own = fixture.root.join("worktrees/own/.env");
    state::fs::write_sensitive_file(&own, "APP_KEY=base64:mine\n")?;

    discover_worktrees(&fixture.paths)?;

    assert_eq!(
        state::fs::read_to_string(&custom.join(".env.local"))?,
        "APP_KEY=base64:secret\n"
    );
    assert!(!state::fs::path_entry_exists(&custom.join(".env"))?);
    assert_eq!(state::fs::read_to_string(&own)?, "APP_KEY=base64:mine\n");
    assert_eq!(fixture.discovered()?.len(), 2);

    Ok(())
}

#[test]
fn a_worktree_waits_while_the_source_env_file_cannot_be_copied() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo", "repo.test")?;
    // Without a source env file there is nothing to copy, and the worktree is linked as is.
    fixture.add_worktree(&repo, "plain", "worktrees/plain")?;
    discover_worktrees(&fixture.paths)?;
    let without_source_env = fixture.discovered()?.len();
    // A PV block with no end marker can't be copied safely.
    state::fs::write_sensitive_file(&repo.join(".env"), "# >>> PV MANAGED\nAPP_URL=x\n")?;
    fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    discover_worktrees(&fixture.paths)?;
    let while_broken = fixture.discovered()?.len();
    state::fs::write_sensitive_file(&repo.join(".env"), "APP_KEY=base64:secret\n")?;
    discover_worktrees(&fixture.paths)?;

    assert_eq!(without_source_env, 1);
    assert!(!state::fs::path_entry_exists(
        &fixture.root.join("worktrees/plain/.env")
    )?);
    assert_eq!(while_broken, 1);
    assert_eq!(fixture.discovered()?.len(), 2);
    assert_eq!(
        state::fs::read_to_string(&fixture.root.join("worktrees/feat/.env"))?,
        "APP_KEY=base64:secret\n"
    );

    Ok(())
}

#[test]
fn a_held_worktree_stays_eligible_for_tls_repair() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo", "repo.test")?;
    fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    state::fs::write_sensitive_file(
        &fixture.root.join("worktrees/feat/pv.yml"),
        "env:\n  APP_CERT: \"${tls.cert}\"\n",
    )?;
    state::fs::write_sensitive_file(&fixture.paths.ca_certificate(), "unused certificate")?;
    state::fs::write_sensitive_file(&fixture.paths.ca_private_key(), "unused private key")?;
    discover_worktrees(&fixture.paths)?;
    let database = Database::open(&fixture.paths)?;

    // Its first reconciliation hasn't written TLS files yet, so the health scan retries it.
    let held = database.held_project_ids()?;
    let scopes = crate::health::collect_project_tls_health_scopes(&fixture.paths, &database)?;

    let Some(worktree_id) = held.iter().next() else {
        return Err(anyhow!("the worktree isn't held"));
    };
    assert_eq!(held.len(), 1);
    assert_eq!(scopes, [crate::ReconciliationScope::project(worktree_id)?]);

    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_health_scan_requests_system_reconciliation_for_worktree_changes() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    fixture.link("repo", "repo.test")?;
    fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    // This branch's config predates `root:`, so it can't be linked until it's updated.
    fixture.add_worktree(&repo, "old", "worktrees/old")?;
    let old_config = fixture.root.join("worktrees/old/pv.yml");
    state::fs::write_sensitive_file(&old_config, "document_root: public\n")?;
    let hooks = DaemonHooks::new(fixture.paths.clone());
    let catalog = std::sync::Arc::new(
        crate::managed_resources::ManagedResourceRuntimeCatalog::without_adapters()?,
    );
    let gateway_ports = test_gateway_listeners()?.source().ports();
    let scan = || {
        crate::health::scan_runtime_health(
            fixture.paths.clone(),
            Some(catalog.clone()),
            Some(hooks.clone()),
            gateway_ports,
        )
    };
    let system = crate::ReconciliationScope::System;

    let before = scan().await?.maintenance_scopes;
    discover_worktrees_with_hooks(&fixture.paths, Some(&hooks))?;
    let while_failing = scan().await?.maintenance_scopes;
    state::fs::write_sensitive_file(&old_config, "serve: false\n")?;
    let after_fix = scan().await?.maintenance_scopes;
    discover_worktrees_with_hooks(&fixture.paths, Some(&hooks))?;
    let after = scan().await?.maintenance_scopes;
    // An entry without `gitdir` changes the observation without any pending link or removal.
    let incomplete = repo.join(".git/worktrees/new");
    state::fs::ensure_user_dir(&incomplete)?;
    let database = Database::open(&fixture.paths)?;
    let unreadable = scan().await?;
    assert!(unreadable.maintenance_scopes.contains(&system));
    assert!(
        unreadable
            .errors
            .iter()
            .all(|error| error.subject != "worktrees")
    );
    assert!(database.worktree_discovery_observations()?.is_empty());
    discover_worktrees_with_hooks(&fixture.paths, Some(&hooks))?;
    let observations = database.worktree_discovery_observations()?;
    assert_eq!(observations[0].status, WorktreeDiscoveryStatus::Partial);
    assert!(!scan().await?.maintenance_scopes.contains(&system));
    fixture.remove(&incomplete)?;
    assert!(fixture.pending_changes()?.is_empty());
    assert!(scan().await?.maintenance_scopes.contains(&system));
    assert_eq!(database.worktree_discovery_observations()?, observations);
    discover_worktrees_with_hooks(&fixture.paths, Some(&hooks))?;
    assert!(database.worktree_discovery_observations()?.is_empty());
    assert!(!scan().await?.maintenance_scopes.contains(&system));

    assert!(before.contains(&system));
    assert!(!while_failing.contains(&system));
    assert!(after_fix.contains(&system));
    assert!(!after.contains(&system));
    assert_eq!(fixture.discovered()?.len(), 2);

    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_health_scan_leaves_pending_prepares_alone_and_ordinary_links_forget_them() -> Result<()>
{
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    let source = fixture.link("repo", "repo.test")?;
    let entry = fixture.add_worktree(&repo, "feat", "worktrees/feat")?;
    state::fs::write_sensitive_file(&repo.join("pv.yml"), "serve: false\n")?;
    state::fs::write_sensitive_file(
        &fixture.root.join("worktrees/feat/pv.yml"),
        "serve: false\nhooks:\n  prepare:\n    - echo pending\n",
    )?;
    Database::open(&fixture.paths)?.approve_hook_commands(
        &hook_approval_folder(&fixture.root.join("worktrees/feat")),
        &["echo pending".to_owned()],
    )?;
    let hooks = DaemonHooks::new(fixture.paths.clone());
    discover_worktrees_with_hooks(&fixture.paths, Some(&hooks))?;
    let worktree = worktree_id(&entry)?;
    assert!(hooks.prepare_is_blocked(&source.id, &worktree));
    let scan = crate::health::scan_runtime_health(
        fixture.paths.clone(),
        Some(std::sync::Arc::new(
            crate::managed_resources::ManagedResourceRuntimeCatalog::without_adapters()?,
        )),
        Some(hooks.clone()),
        test_gateway_listeners()?.source().ports(),
    )
    .await?;
    assert!(
        !scan
            .maintenance_scopes
            .contains(&crate::ReconciliationScope::System)
    );
    fixture.link("worktrees/feat", "ordinary.test")?;
    // System reconciliation stops obsolete hook runs before discovery.
    hooks.stop_obsolete().await?;
    discover_worktrees_with_hooks(&fixture.paths, Some(&hooks))?;
    assert!(!hooks.prepare_is_blocked(&source.id, &worktree));
    assert!(!hooks.is_prepared(&source.id, &worktree));
    assert!(fixture.discovered()?.is_empty());
    Ok(())
}

#[test]
fn hook_approvals_use_the_folder_in_the_main_checkout() -> Result<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.main_checkout("repo")?;
    state::fs::ensure_user_dir(&repo.join("apps/web"))?;
    // A main checkout and a folder outside Git keep their own folder.
    assert_eq!(
        hook_approval_folder(&repo.join("apps/web")),
        repo.join("apps/web")
    );
    let plain = fixture.root.join("plain");
    assert_eq!(hook_approval_folder(&plain), plain);
    // A worktree outside the main checkout maps back to it, keeping the subfolder.
    let entry = fixture.add_worktree(&repo, "feat", "elsewhere/feat")?;
    let worktree_web = fixture.root.join("elsewhere/feat/apps/web");
    state::fs::ensure_user_dir(&worktree_web)?;
    assert_eq!(
        hook_approval_folder(&worktree_web),
        state::fs::canonicalize(&repo)?.join("apps/web")
    );
    // A hand-made `.git` file that Git's entry doesn't point back at keeps its own folder.
    let impostor = fixture.root.join("impostor");
    state::fs::write_sensitive_file(&impostor.join(".git"), &format!("gitdir: {entry}\n"))?;
    assert_eq!(hook_approval_folder(&impostor), impostor);
    // A forged entry outside the repository can't claim it, even when its back-reference matches
    // and its `commondir` names the repository.
    let forged = fixture.root.join("forged");
    let forged_entry = fixture.root.join("forged-entry");
    state::fs::write_sensitive_file(&forged.join(".git"), &format!("gitdir: {forged_entry}\n"))?;
    state::fs::write_sensitive_file(&forged_entry.join("gitdir"), &format!("{forged}/.git\n"))?;
    state::fs::write_sensitive_file(&forged_entry.join("commondir"), &format!("{repo}/.git\n"))?;
    assert_eq!(hook_approval_folder(&forged), forged);
    // A folder whose `.git` is a symlink to a registered worktree's `.git` isn't that worktree.
    let symlinked = fixture.root.join("symlinked");
    state::fs::ensure_user_dir(&symlinked)?;
    state::fs::symlink_file(
        &fixture.root.join("elsewhere/feat/.git"),
        &symlinked.join(".git"),
    )?;
    assert_eq!(hook_approval_folder(&symlinked), symlinked);
    Ok(())
}

/// Two test ports for the Gateway, shared by every reconciliation in a test, as the daemon
/// shares its listeners.
#[cfg(target_os = "macos")]
fn test_gateway_listeners() -> anyhow::Result<crate::GatewayListenerHolder> {
    let [http_port, https_port] = pv_fake::ports()?;

    Ok(crate::GatewayListenerHolder::new(
        platform::GatewayListenerSource::Bind {
            http_port,
            https_port,
        },
    ))
}
