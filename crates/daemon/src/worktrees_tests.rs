use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use platform::clock::{self, Limit};
use pv_fake::register_worktree;
use resources::testing::ScriptedClient;
use state::WorktreeDiscoveryIssueKind::{
    GitdirMissing, GitdirUnreadable, InvalidPvId, RegistrationDirectoryUnreadable, RepeatedPvId,
};
use state::testing::{execute_batch, project_input};
use state::{
    CleanupReason, Database, PendingCleanupRecord, ProjectRecord, PvPaths, WorktreeDiscoveryIssue,
    WorktreeDiscoveryIssueKind, WorktreeDiscoveryStatus, fs, hook_approval_folder,
};

use crate::hooks::DaemonHooks;
use crate::managed_resources::{RuntimeCatalog, clean_up_removed_allocations, cleanups_to_request};
#[cfg(target_os = "macos")]
use crate::test_host::test_gateway_listeners;
use crate::worktrees::{WorktreeChange, discover_worktrees, plan_worktree_changes};

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);

/// Moves PV's clock, which only advances past a wait.
fn wait(duration: Duration) {
    let limit = Limit::new("time passing", duration);
    clock::install_fake_for_test().advance_when_waiting_in_background(&limit);
    clock::sleep_blocking(&limit);
}

/// A discovered Project's worktree ID, slug, hostname, and path under the fixture root.
type Discovered = (String, String, Option<String>, String);

fn served(id: &str, slug: &str, path: &str) -> Discovered {
    (
        id.into(),
        slug.into(),
        Some(format!("{slug}.test")),
        path.into(),
    )
}

/// A PV home and a code directory holding repositories in the layout Git 2.53 writes for
/// worktrees.
struct Fixture {
    _tempdir: Utf8TempDir,
    root: Utf8PathBuf,
    repo: Utf8PathBuf,
    paths: PvPaths,
}

impl Fixture {
    fn new() -> Result<Self> {
        let tempdir = tempdir()?;
        // Discovery compares canonical paths, and macOS temporary directories sit behind a
        // symlink.
        let root = fs::canonicalize(tempdir.path())?;
        let paths = PvPaths::for_home(root.join("home"));
        let repo = root.join("repo");
        fs::ensure_user_dir(&repo.join(".git"))?;

        Ok(Self {
            _tempdir: tempdir,
            root,
            repo,
            paths,
        })
    }

    fn with_worktree() -> Result<(Self, ProjectRecord, Utf8PathBuf)> {
        let fixture = Self::new()?;
        let source = fixture.link("repo", "repo.test")?;
        let entry = fixture.add_worktree("feat")?;
        Ok((fixture, source, entry))
    }

    fn discover(&self) -> Result<()> {
        Ok(discover_worktrees(&self.paths, None)?)
    }

    fn add_worktree(&self, name: &str) -> Result<Utf8PathBuf> {
        register_worktree(&self.repo, name, &self.root.join("worktrees").join(name))
    }

    fn link(&self, path: &str, hostname: &str) -> Result<ProjectRecord> {
        let path = self.root.join(path);
        fs::ensure_user_dir(&path)?;

        Ok(Database::open(&self.paths)?
            .link_project(project_input(&path, hostname, None))?
            .project)
    }

    fn discovered(&self) -> Result<Vec<Discovered>> {
        let mut discovered = Vec::new();
        for project in Database::open(&self.paths)?.projects()? {
            if let Some(worktree) = project.worktree {
                discovered.push((
                    worktree.worktree_id,
                    project.slug,
                    project.primary_hostname,
                    project.path.strip_prefix(&self.root)?.to_string(),
                ));
            }
        }
        Ok(discovered)
    }

    fn discover_partial(
        &self,
        source: &ProjectRecord,
        expected: &[WorktreeDiscoveryIssue],
    ) -> Result<()> {
        self.discover()?;
        let observations = Database::open(&self.paths)?.worktree_discovery_observations()?;
        let [observation] = observations.as_slice() else {
            return Err(anyhow!("expected one observation, got {observations:?}"));
        };
        assert_eq!(observation.source_project_id, source.id);
        assert_eq!(observation.checkout, self.repo);
        assert_eq!(observation.status, WorktreeDiscoveryStatus::Partial);
        assert_eq!(observation.issues, expected);
        Ok(())
    }

    /// Makes PV remember that every Project's drive was mounted at `path`.
    fn record_mount_point(&self, path: &Utf8Path) -> Result<()> {
        let mut database = Database::open(&self.paths)?;
        let update = format!("UPDATE projects SET mount_point = '{path}'");
        Ok(execute_batch(&mut database, &update)?)
    }

    fn pending_changes(&self) -> Result<Vec<WorktreeChange>> {
        let database = Database::open(&self.paths)?;
        Ok(plan_worktree_changes(&database, &database.projects()?, None)?.changes)
    }

    /// Links the worktree at `worktrees/feat` with one allocation, and returns its Project ID.
    fn discover_with_data(&self) -> Result<String> {
        self.discover()?;
        let mut database = Database::open(&self.paths)?;
        let project = database
            .project_by_slug("repo-feat")?
            .context("missing worktree Project")?;
        let cache = [("cache", "repo-feat.cache.")];
        database.replace_project_resource_allocations(&project.id, "redis", "8.8", &cache)?;
        Ok(project.id)
    }

    /// Checks the changes a health scan would request reconciliation for, and that making them
    /// leaves none.
    fn discover_only(&self, expected: &[WorktreeChange]) -> Result<()> {
        assert_eq!(self.pending_changes()?, expected);
        self.discover()?;
        assert_eq!(self.pending_changes()?, []);
        Ok(())
    }
}

fn missing(project_id: &str, missing: bool) -> WorktreeChange {
    WorktreeChange::Missing {
        project_id: project_id.to_owned(),
        missing,
    }
}

fn worktree_id(entry_dir: &Utf8Path) -> Result<String> {
    Ok(fs::read_to_string(&entry_dir.join("pv-id"))?
        .trim()
        .to_string())
}

#[test]
fn discovery_links_follows_and_unlinks_worktrees() -> Result<()> {
    let (fixture, _, entry) = Fixture::with_worktree()?;

    fixture.discover()?;
    let worktree_id = worktree_id(&entry)?;
    let linked = fixture.discovered()?;
    let settled = fixture.pending_changes()?;

    // `git worktree move` rewrites the entry's `gitdir` and moves the checkout.
    fs::delete_dir_all(&fixture.root.join("worktrees/feat"))?;
    register_worktree(&fixture.repo, "feat", &fixture.root.join("moved/feat"))?;
    fixture.discover()?;
    let moved = fixture.discovered()?;

    // `git worktree remove` deletes the checkout and the entry.
    fs::delete_dir_all(&fixture.root.join("moved/feat"))?;
    fs::delete_dir_all(&entry)?;
    fixture.discover()?;
    let removed = fixture.discovered()?;

    let feat = |path: &str| served(&worktree_id, "repo-feat", path);
    assert_eq!(linked, [feat("worktrees/feat")]);
    assert!(settled.is_empty(), "nothing left to change: {settled:?}");
    assert_eq!(moved, [feat("moved/feat")]);
    assert!(removed.is_empty());
    assert!(
        Database::open(&fixture.paths)?
            .project_by_path(&fixture.repo)?
            .is_some(),
        "the source stays linked"
    );

    Ok(())
}

#[test]
fn discovery_links_a_worktree_once_git_has_checked_it_out() -> Result<()> {
    // `git worktree add --lock` keeps the lock, and `--no-checkout` never writes an index.
    for (option, index, unlocked) in [
        ("none", true, true),
        ("--lock", true, false),
        ("--no-checkout", false, true),
    ] {
        let (fixture, source, entry) = Fixture::with_worktree()?;
        let locked = entry.join("locked");
        fs::write_sensitive_file(&locked, "initializing")?;
        fixture.discover_only(&[])?;
        assert_eq!(fixture.discovered()?, [], "{option}");

        if index {
            fs::write_sensitive_file(&entry.join("index"), "")?;
        }
        if unlocked {
            fs::remove_file(&locked)?;
        }
        fixture.discover()?;
        let linked = fixture.discovered()?;
        assert_eq!(linked.len(), 1, "{option}");

        // `git worktree lock` on a worktree PV already knows doesn't stop it from coming back.
        fs::write_sensitive_file(&locked, "")?;
        Database::open(&fixture.paths)?.unlink_project(&source.id)?;
        fixture.link("repo", "repo.test")?;
        fixture.discover()?;
        assert_eq!(fixture.discovered()?, linked, "{option}");
    }

    Ok(())
}

#[test]
fn discovery_tells_a_recreated_worktree_from_one_that_lost_its_id() -> Result<()> {
    let (fixture, _, entry) = Fixture::with_worktree()?;
    fixture.discover()?;
    let first_id = worktree_id(&entry)?;

    // Removed and added again while PV wasn't running: Git reuses the entry name, and the new
    // entry has no ID file.
    fs::delete_dir_all(&fixture.root.join("worktrees/feat"))?;
    fs::delete_dir_all(&entry)?;
    register_worktree(
        &fixture.repo,
        "feat",
        &fixture.root.join("worktrees/feat-again"),
    )?;
    fixture.discover()?;
    let second_id = worktree_id(&entry)?;
    let recreated = fixture.discovered()?;

    // An entry that lost its ID file is the same worktree while its path still matches.
    fs::remove_file(&entry.join("pv-id"))?;
    fixture.discover()?;
    let restored_id = worktree_id(&entry)?;

    assert_ne!(first_id, second_id);
    assert_eq!(
        recreated,
        [served(
            &second_id,
            "repo-feat-again",
            "worktrees/feat-again"
        )]
    );
    assert_eq!(restored_id, second_id);
    assert_eq!(fixture.discovered()?, recreated);

    Ok(())
}

#[test]
fn discovery_maps_each_source_subfolder_and_respects_per_source_opt_outs() -> Result<()> {
    let fixture = Fixture::new()?;
    let web = fixture.link("repo/apps/web", "web.test")?;
    let api = fixture.link("repo/apps/api", "api.test")?;
    let entry = fixture.add_worktree("feat")?;
    for app in ["web", "api"] {
        fs::ensure_user_dir(&fixture.root.join("worktrees/feat/apps").join(app))?;
    }
    // Neither the missing folders nor one the user linked by hand belongs to discovery.
    fixture.add_worktree("early")?;
    fixture.add_worktree("mine")?;
    fixture.link("worktrees/mine/apps/web", "mine.test")?;
    // A Project inside a linked worktree, whose .git is a file, is never a source.
    fixture.link("worktrees/early", "early.test")?;

    fixture.discover()?;
    let id = worktree_id(&entry)?;
    let app = |name: &str| {
        served(
            &id,
            &format!("{name}-feat"),
            &format!("worktrees/feat/apps/{name}"),
        )
    };
    assert_eq!(fixture.discovered()?, [app("api"), app("web")]);
    assert!(fixture.pending_changes()?.is_empty());

    let mut database = Database::open(&fixture.paths)?;
    let project = database
        .project_by_slug("web-feat")?
        .context("missing web worktree")?;
    database.unlink_project(&project.id)?;
    fixture.discover()?;
    assert_eq!(fixture.discovered()?, [app("api")]);
    assert!(fixture.pending_changes()?.is_empty());
    assert_eq!(
        database.worktree_opt_outs()?,
        [(web.id.clone(), [id].into())].into()
    );

    fs::delete_dir_all(&entry)?;
    fixture.discover()?;
    assert!(database.worktree_opt_outs()?.is_empty());
    assert!(fixture.discovered()?.is_empty());
    for source in [web, api] {
        assert_eq!(database.project_by_id(&source.id)?, Some(source));
    }
    Ok(())
}

#[test]
fn discovery_removes_nothing_but_still_links_while_an_entry_is_unreadable() -> Result<()> {
    let fixture = Fixture::new()?;
    let source = fixture.link("repo", "repo.test")?;
    let old = ["old-a", "old-b", "old-c", "old-d"];
    let paths = old.map(|name| fixture.root.join("worktrees").join(name));
    let entries = old
        .iter()
        .map(|name| fixture.add_worktree(name))
        .collect::<Result<Vec<_>>>()?;
    let removed = fixture.add_worktree("removed")?;
    let opted_out = fixture.add_worktree("opted-out")?;
    fixture.discover()?;
    let mut database = Database::open(&fixture.paths)?;
    let removed_project = database
        .project_by_path(&fixture.root.join("worktrees/removed"))?
        .context("missing removed Project")?;
    database.replace_project_resource_allocations(
        &removed_project.id,
        "mysql",
        "8.4",
        &[("app", "repo_removed_app")],
    )?;
    let opted_out_project = database
        .project_by_path(&fixture.root.join("worktrees/opted-out"))?
        .context("missing opted-out Project")?;
    database.unlink_project(&opted_out_project.id)?;
    let expected_opt_outs = [(
        source.id.clone(),
        [opted_out_project.worktree.unwrap().worktree_id].into(),
    )]
    .into();

    // Some tools leave the entry directories and PV IDs when they discard checkouts.
    for (entry, path) in entries.iter().zip(&paths) {
        fs::delete_dir_all(path)?;
        fs::remove_file(&entry.join("gitdir"))?;
    }
    fs::delete_dir_all(&removed)?;
    fs::delete_dir_all(&opted_out)?;
    let added = ["new-a", "new-b", "new-c", "new-d"];
    for name in added {
        fixture.add_worktree(name)?;
    }
    // Git writes a relative gitdir when worktree.useRelativePaths is on.
    fs::write_sensitive_file(
        &fixture.repo.join(".git/worktrees/new-a/gitdir"),
        "../../../../worktrees/new-a/.git\n",
    )?;
    let expected = entries
        .iter()
        .map(|entry| {
            Ok(WorktreeDiscoveryIssue {
                worktree_id: Some(worktree_id(entry)?),
                ..GitdirMissing.at(entry.as_path())
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let check_partial = |remaining: &[WorktreeDiscoveryIssue]| -> Result<()> {
        fixture.discover_partial(&source, remaining)?;
        assert_eq!(fixture.discovered()?.len(), 9);
        assert_eq!(database.worktree_opt_outs()?, expected_opt_outs);
        assert!(database.pending_cleanups()?.is_empty());
        for name in added {
            assert!(
                database
                    .project_by_path(&fixture.root.join("worktrees").join(name))?
                    .is_some()
            );
        }
        Ok(())
    };
    check_partial(&expected)?;
    // One repaired entry with an absent checkout does not unblock cleanup.
    fs::write_sensitive_file(
        &entries[0].join("gitdir"),
        "../../../../worktrees/old-a/.git\n",
    )?;
    check_partial(&expected[1..])?;

    for entry in &entries[1..] {
        fs::delete_dir_all(entry)?;
    }
    fixture.discover()?;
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
    let (fixture, source, _) = Fixture::with_worktree()?;
    fixture.discover()?;
    let before = fixture.discovered()?;
    let registrations = fixture.repo.join(".git/worktrees");
    fs::rename(&registrations, &fixture.repo.join(".git/saved-worktrees"))?;
    // A file in place of the directory makes enumeration fail even for a privileged test runner.
    fs::write_sensitive_file(&registrations, "")?;
    fixture.discover()?;
    let mut database = Database::open(&fixture.paths)?;
    let observations = database.worktree_discovery_observations()?;
    let [blocked] = observations.as_slice() else {
        return Err(anyhow!("expected one observation, got {observations:?}"));
    };
    assert_eq!(blocked.status, WorktreeDiscoveryStatus::Blocked);
    assert_eq!(blocked.issues[0].kind, RegistrationDirectoryUnreadable);
    assert_eq!(blocked.issues[0].entry_dir, registrations);
    assert_eq!(fixture.discovered()?, before);

    fs::rename(&fixture.repo, &fixture.root.join("unavailable"))?;
    fixture.discover()?;
    assert_eq!(database.worktree_discovery_observations()?, observations);
    assert_eq!(fixture.discovered()?, before);

    database.unlink_project(&source.id)?;
    let recorded = database.record_worktree_discovery(
        &source.id,
        &fixture.repo,
        blocked.status,
        blocked.issues.clone(),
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
    let (fixture, source, entry) = Fixture::with_worktree()?;
    fixture.discover()?;
    let before = fixture.discovered()?;
    let gitdir = entry.join("gitdir");
    let registered = fs::read_to_string(&gitdir)?;
    let id = worktree_id(&entry)?;

    // Git truncates gitdir before rewriting it on a move or repair.
    for contents in ["", "/Users/me/Co"] {
        fs::write_sensitive_file(&gitdir, contents)?;
        fixture.discover_partial(
            &source,
            &[WorktreeDiscoveryIssue {
                worktree_id: Some(id.clone()),
                ..GitdirUnreadable.at(entry.as_path())
            }],
        )?;
        assert_eq!(fixture.discovered()?, before, "gitdir {contents:?}");
    }
    fs::write_sensitive_file(&gitdir, &registered)?;
    let issue = |name: &str, kind: WorktreeDiscoveryIssueKind| WorktreeDiscoveryIssue {
        worktree_path: Some(fixture.root.join("worktrees").join(name)),
        ..kind.at(fixture.repo.join(".git/worktrees").join(name))
    };
    fs::write_sensitive_file(&entry.join("pv-id"), &"a".repeat(64))?;
    fixture.discover_partial(&source, &[issue("feat", InvalidPvId)])?;
    assert_eq!(fixture.discovered()?, before);
    fs::write_sensitive_file(&entry.join("pv-id"), &id)?;
    fixture.discover()?;
    assert_eq!(fixture.discovered()?, before);

    // A copied ID belongs to neither entry until repaired.
    let copy = fixture.add_worktree("copy")?;
    fixture.discover()?;
    let with_copy = fixture.discovered()?;
    assert_eq!(with_copy.len(), 2);
    fs::write_sensitive_file(&copy.join("pv-id"), &id)?;
    let repeated = ["copy", "feat"].map(|name| issue(name, RepeatedPvId));
    fixture.discover_partial(&source, &repeated)?;
    assert_eq!(fixture.discovered()?, with_copy);

    // A skipped entry can't claim the ID of a readable one in the diagnostic.
    fs::remove_file(&copy.join("gitdir"))?;
    fixture.discover_partial(&source, &[GitdirMissing.at(copy)])?;
    assert_eq!(fixture.discovered()?, with_copy);
    Ok(())
}

#[test]
fn a_checkout_missing_for_fifteen_minutes_is_removed_until_it_comes_back() -> Result<()> {
    clock::install_fake_for_test();
    let (fixture, _, _) = Fixture::with_worktree()?;
    let id = fixture.discover_with_data()?;
    let linked = fixture.discovered()?;
    let checkout = fixture.root.join("worktrees/feat");

    fs::delete_dir_all(&checkout)?;
    fixture.discover_only(&[missing(&id, true)])?;
    wait(14 * MINUTE);
    assert_eq!(fixture.pending_changes()?, []);
    // The folder comes back just in time, and when it goes again a new period starts.
    fixture.add_worktree("feat")?;
    fixture.discover_only(&[missing(&id, false)])?;
    fs::delete_dir_all(&checkout)?;
    fixture.discover_only(&[missing(&id, true)])?;
    wait(14 * MINUTE);
    fixture.discover_only(&[])?;
    assert_eq!(fixture.discovered()?, linked);

    wait(MINUTE);
    fixture.discover_only(&[WorktreeChange::Remove { project_id: id }])?;
    assert_eq!(fixture.discovered()?, []);
    let database = Database::open(&fixture.paths)?;
    let [cleanup] = database.pending_cleanups()?.try_into().unwrap();
    assert_eq!(cleanup.generated_name, "repo-feat.cache.");
    assert_eq!(cleanup.reason, CleanupReason::WorktreeRemoved);

    // Neither a plain folder nor a clone at its path is the checkout.
    fs::ensure_user_dir(&checkout)?;
    assert_eq!(fixture.pending_changes()?, []);
    fs::ensure_user_dir(&checkout.join(".git"))?;
    assert_eq!(fixture.pending_changes()?, []);
    fs::delete_dir_all(&checkout)?;

    // Git still registers the worktree, so it is linked again as it was once its folder is back.
    fixture.add_worktree("feat")?;
    assert!(matches!(
        fixture.pending_changes()?.as_slice(),
        [WorktreeChange::Link { .. }]
    ));
    fixture.discover()?;
    assert_eq!(fixture.pending_changes()?, []);
    assert_eq!(fixture.discovered()?, linked);
    assert_eq!(database.pending_cleanups()?, []);
    Ok(())
}

#[test]
fn a_missing_checkout_is_kept_while_pv_cannot_be_sure() -> Result<()> {
    type Doubt = fn(&Fixture, &Utf8Path) -> Result<()>;
    let doubts: [(&str, Doubt); 6] = [
        // Its mount folder is still there, but nothing is mounted on it.
        ("drive not mounted", |fixture, _| {
            fixture.record_mount_point(&fixture.root.join("worktrees"))
        }),
        ("drive of the whole repository not mounted", |fixture, _| {
            fs::delete_dir_all(&fixture.repo)?;
            fixture.record_mount_point(&fixture.root)
        }),
        ("locked", |_, entry| {
            Ok(fs::write_sensitive_file(&entry.join("locked"), "usb\n")?)
        }),
        // A relative registration resolves to another folder once the main checkout moved.
        ("registration names another folder", |fixture, entry| {
            fs::ensure_user_dir(&fixture.root.join("worktrees/feat"))?;
            let gitdir = format!("{}\n", fixture.root.join("elsewhere/feat/.git"));
            Ok(fs::write_sensitive_file(&entry.join("gitdir"), &gitdir)?)
        }),
        ("another entry skipped", |fixture, _| {
            let entry = fixture.repo.join(".git/worktrees/incomplete");
            Ok(fs::ensure_user_dir(&entry)?)
        }),
        // A file in place of a parent folder makes the lookup fail even for a privileged test runner.
        ("checkout can't be looked up", |fixture, _| {
            let parent = fixture.root.join("worktrees");
            fs::delete_dir_all(&parent)?;
            Ok(fs::write_sensitive_file(&parent, "")?)
        }),
    ];
    clock::install_fake_for_test();
    for (name, doubt) in doubts {
        for seen_missing in [false, true] {
            let (fixture, _, entry) = Fixture::with_worktree()?;
            let id = fixture.discover_with_data()?;
            let linked = fixture.discovered()?;
            fs::delete_dir_all(&fixture.root.join("worktrees/feat"))?;
            if seen_missing {
                fixture.discover()?;
            }
            doubt(&fixture, &entry)?;
            fixture.discover()?;
            wait(30 * 24 * HOUR);
            fixture.discover_only(&[])?;
            let case = format!("{name}, seen missing first: {seen_missing}");
            assert_eq!(fixture.discovered()?, linked, "{case}");
            // Doubt never starts the period. Only a lock, a checkout that is still there and an
            // unmounted drive end one.
            let project = Database::open(&fixture.paths)?.require_project(&id)?;
            assert_eq!(
                project.removal_at.is_some(),
                seen_missing
                    && !["locked", "registration names another folder"].contains(&name)
                    && !name.starts_with("drive"),
                "{case}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_project_whose_folder_is_gone_for_two_hours_is_unlinked_with_its_worktrees() -> Result<()> {
    clock::install_fake_for_test();
    let (fixture, source, _) = Fixture::with_worktree()?;
    fixture.discover_with_data()?;
    let mut database = Database::open(&fixture.paths)?;
    let app = [("app", "repo_app")];
    database.replace_project_resource_allocations(&source.id, "postgres", "17", &app)?;
    let kept = fixture.link("kept", "kept.test")?;
    let elsewhere = fixture.root.join("elsewhere");

    // The folder comes back just in time, and when it goes again a new period starts. `pv link` can
    // find it before discovery does.
    for relinked in [false, true] {
        fs::rename(&fixture.repo, &elsewhere)?;
        fixture.discover_only(&[missing(&source.id, true)])?;
        wait(2 * HOUR - MINUTE);
        assert_eq!(fixture.pending_changes()?, []);
        fs::rename(&elsewhere, &fixture.repo)?;
        if relinked {
            fixture.link("repo", "repo.test")?;
        } else {
            fixture.discover_only(&[missing(&source.id, false)])?;
        }
    }
    fs::rename(&fixture.repo, &elsewhere)?;
    fixture.discover_only(&[missing(&source.id, true)])?;
    wait(2 * HOUR - MINUTE);
    fixture.discover_only(&[])?;
    assert_eq!(database.projects()?.len(), 3);
    assert_eq!(database.pending_cleanups()?, []);

    wait(MINUTE);
    fixture.discover_only(&[WorktreeChange::Unlink {
        project_id: source.id,
    }])?;
    assert_eq!(database.projects()?, [kept]);
    let waiting = database
        .pending_cleanups()?
        .into_iter()
        .map(|cleanup| (cleanup.generated_name, cleanup.reason))
        .collect::<Vec<_>>();
    assert_eq!(
        waiting,
        [
            ("repo_app".to_owned(), CleanupReason::Unlinked),
            ("repo-feat.cache.".to_owned(), CleanupReason::Unlinked),
        ]
    );
    Ok(())
}

#[test]
fn a_missing_project_stays_linked_while_pv_cannot_be_sure() -> Result<()> {
    clock::install_fake_for_test();
    // The Project's folder, the folder deleted with it, whether a file takes that one's place, and
    // where the drive was mounted if it no longer is.
    for (name, folder, deleted, replaced, unmounted) in [
        ("parent folder gone", "code/acme", "code", false, None),
        (
            "drive gone from its mount folder",
            "mnt/drive/acme",
            "mnt/drive/acme",
            false,
            Some("mnt/drive"),
        ),
        (
            "Project at the top of a drive gone with its mount folder",
            "mnt/drive",
            "mnt/drive",
            false,
            Some("mnt/drive"),
        ),
        (
            "branch without the folder",
            "repo/apps/web",
            "repo/apps/web",
            false,
            None,
        ),
        ("folder can't be looked up", "code/acme", "code", true, None),
    ] {
        let fixture = Fixture::new()?;
        let project = fixture.link(folder, "acme.test")?;
        let deleted = fixture.root.join(deleted);
        fs::delete_dir_all(&deleted)?;
        if replaced {
            fs::write_sensitive_file(&deleted, "")?;
        }
        if let Some(drive) = unmounted {
            let drive = fixture.root.join(drive);
            fixture.record_mount_point(&drive)?;
            // An empty mount folder may stay behind for a while.
            fs::ensure_user_dir(&drive)?;
            fixture.discover()?;
            fs::remove_dir_all_if_exists(&deleted)?;
        }

        fixture.discover_only(&[]).context(name)?;
        wait(30 * 24 * HOUR);
        fixture.discover_only(&[]).context(name)?;
        let left = Database::open(&fixture.paths)?.projects()?;
        assert_eq!(left, [project], "{name}");
    }
    Ok(())
}

#[test]
fn only_a_missing_checkout_counts_not_a_subfolder_its_branch_lacks() -> Result<()> {
    clock::install_fake_for_test();
    let fixture = Fixture::new()?;
    fixture.link("repo/apps/web", "web.test")?;
    fixture.add_worktree("feat")?;
    let checkout = fixture.root.join("worktrees/feat");
    fs::ensure_user_dir(&checkout.join("apps/web"))?;
    fixture.discover()?;
    let project = Database::open(&fixture.paths)?
        .project_by_slug("web-feat")?
        .context("missing worktree Project")?;

    fs::delete_dir_all(&checkout.join("apps"))?;
    fixture.discover_only(&[])?;
    wait(30 * 24 * HOUR);
    fixture.discover_only(&[])?;
    fs::delete_dir_all(&checkout)?;
    fixture.discover_only(&[missing(&project.id, true)])
}

#[test]
fn another_worktree_at_a_removed_ones_path_gets_none_of_its_data() -> Result<()> {
    clock::install_fake_for_test();
    let (fixture, _, _) = Fixture::with_worktree()?;
    let id = fixture.discover_with_data()?;
    let checkout = fixture.root.join("worktrees/feat");
    fs::delete_dir_all(&checkout)?;
    fixture.discover()?;
    wait(15 * MINUTE);
    fixture.discover_only(&[WorktreeChange::Remove { project_id: id }])?;

    // `mv` and `git worktree repair` leave two entries that name this path.
    let other = fixture.add_worktree("other")?;
    fixture.discover()?;
    let database = Database::open(&fixture.paths)?;
    let project = database
        .project_by_slug("repo-other")?
        .context("missing other worktree Project")?;
    fs::delete_dir_all(&fixture.root.join("worktrees/other"))?;
    register_worktree(&fixture.repo, "other", &checkout)?;
    fixture.discover_only(&[WorktreeChange::Move {
        project_id: project.id,
        path: checkout,
    }])?;
    assert_eq!(
        fixture.discovered()?,
        [served(
            &worktree_id(&other)?,
            "repo-other",
            "worktrees/feat"
        )]
    );
    assert_eq!(database.pending_cleanups()?.len(), 1);
    Ok(())
}

#[test]
fn discovery_copies_the_source_env_file_without_the_sources_pv_values() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.link("repo", "repo.test")?;
    fs::write_sensitive_file(
        &fixture.repo.join(".env"),
        "# pv: APP_URL=https://user.test\nAPP_KEY=base64:secret\n# >>> PV MANAGED\n\
         APP_URL=https://repo.test\nDB_DATABASE=repo_app\n# <<< PV MANAGED\n",
    )?;
    fixture.add_worktree("feat")?;

    fixture.discover()?;

    // Reconciliation fills the empty block with the worktree's own values.
    assert_eq!(
        fs::read_to_string(&fixture.root.join("worktrees/feat/.env"))?,
        "APP_URL=https://user.test\nAPP_KEY=base64:secret\n# >>> PV MANAGED\n# <<< PV MANAGED\n"
    );
    assert_eq!(fixture.discovered()?.len(), 1);

    Ok(())
}

#[test]
fn the_env_copy_respects_env_file_and_never_overwrites() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.link("repo", "repo.test")?;
    fs::write_sensitive_file(&fixture.repo.join(".env"), "APP_KEY=base64:secret\n")?;
    // This branch keeps its env in `.env.local`.
    fixture.add_worktree("custom")?;
    let custom = fixture.root.join("worktrees/custom");
    fs::write_sensitive_file(&custom.join("pv.yml"), "env_file: .env.local\n")?;
    // This worktree already has its own env file.
    fixture.add_worktree("own")?;
    let own = fixture.root.join("worktrees/own/.env");
    fs::write_sensitive_file(&own, "APP_KEY=base64:mine\n")?;

    fixture.discover()?;

    assert_eq!(
        fs::read_to_string(&custom.join(".env.local"))?,
        "APP_KEY=base64:secret\n"
    );
    assert!(!fs::path_entry_exists(&custom.join(".env"))?);
    assert_eq!(fs::read_to_string(&own)?, "APP_KEY=base64:mine\n");
    assert_eq!(fixture.discovered()?.len(), 2);

    Ok(())
}

#[test]
fn a_worktree_waits_while_the_source_env_file_cannot_be_copied() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.link("repo", "repo.test")?;
    // Without a source env file there is nothing to copy, and the worktree is linked as is.
    fixture.add_worktree("plain")?;
    fixture.discover()?;
    let without_source_env = fixture.discovered()?.len();
    // A PV block with no end marker can't be copied safely.
    fs::write_sensitive_file(&fixture.repo.join(".env"), "# >>> PV MANAGED\nAPP_URL=x\n")?;
    fixture.add_worktree("feat")?;
    fixture.discover()?;
    let while_broken = fixture.discovered()?.len();
    fs::write_sensitive_file(&fixture.repo.join(".env"), "APP_KEY=base64:secret\n")?;
    fixture.discover()?;

    assert_eq!(without_source_env, 1);
    assert!(!fs::path_entry_exists(
        &fixture.root.join("worktrees/plain/.env")
    )?);
    assert_eq!(while_broken, 1);
    assert_eq!(fixture.discovered()?.len(), 2);
    assert_eq!(
        fs::read_to_string(&fixture.root.join("worktrees/feat/.env"))?,
        "APP_KEY=base64:secret\n"
    );

    Ok(())
}

#[test]
fn a_held_worktree_stays_eligible_for_tls_repair() -> Result<()> {
    let (fixture, _, _) = Fixture::with_worktree()?;
    fs::write_sensitive_file(
        &fixture.root.join("worktrees/feat/pv.yml"),
        "env:\n  APP_CERT: \"${tls.cert}\"\n",
    )?;
    pv_fake::seed_local_ca(&fixture.paths)?;
    fixture.discover()?;
    let database = Database::open(&fixture.paths)?;

    // Its first reconciliation hasn't written TLS files yet, so the health scan retries it.
    let projects = database.projects()?;
    let mut held = projects.iter().filter(|project| project.is_held());
    let (Some(worktree), None) = (held.next(), held.next()) else {
        return Err(anyhow!("expected one held worktree"));
    };
    let scopes =
        crate::health::collect_project_tls_health(&fixture.paths, &projects)?.maintenance_scopes;
    assert_eq!(scopes, [crate::ReconciliationScope::project(&worktree.id)?]);

    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_health_scan_requests_system_reconciliation_for_worktree_changes() -> Result<()> {
    let (fixture, _, _) = Fixture::with_worktree()?;
    // Two branches predate `root:`. Repairing one should leave the other failure remembered.
    for (name, file) in [("old", "pv.yml"), ("older", "pv.yaml")] {
        register_worktree(&fixture.repo, name, &fixture.root.join(name))?;
        fs::write_sensitive_file(
            &fixture.root.join(name).join(file),
            "document_root: public\n",
        )?;
    }
    let hooks = DaemonHooks::new(fixture.paths.clone());
    let catalog = std::sync::Arc::new(crate::managed_resources::RuntimeCatalog::new(
        ScriptedClient::default(),
    )?);
    let gateway_ports = test_gateway_listeners()?.source().ports();
    let scan = || {
        crate::health::scan_runtime_health(
            fixture.paths.clone(),
            catalog.clone(),
            Some(hooks.clone()),
            gateway_ports,
        )
    };
    let system = crate::ReconciliationScope::System;

    assert!(scan().await?.maintenance_scopes.contains(&system));
    discover_worktrees(&fixture.paths, Some(&hooks))?;
    for config in ["old/pv.yml", "older/pv.yaml"] {
        assert!(!scan().await?.maintenance_scopes.contains(&system));
        fs::write_sensitive_file(&fixture.root.join(config), "serve: false\n")?;
        assert!(scan().await?.maintenance_scopes.contains(&system));
        discover_worktrees(&fixture.paths, Some(&hooks))?;
    }
    assert!(!scan().await?.maintenance_scopes.contains(&system));
    assert_eq!(fixture.discovered()?.len(), 3);
    // An entry without `gitdir` changes the observation without any pending link or removal.
    let incomplete = fixture.repo.join(".git/worktrees/new");
    fs::ensure_user_dir(&incomplete)?;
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
    discover_worktrees(&fixture.paths, Some(&hooks))?;
    let observations = database.worktree_discovery_observations()?;
    assert_eq!(observations[0].status, WorktreeDiscoveryStatus::Partial);
    assert!(!scan().await?.maintenance_scopes.contains(&system));
    fs::delete_dir_all(&incomplete)?;
    assert!(fixture.pending_changes()?.is_empty());
    assert!(scan().await?.maintenance_scopes.contains(&system));
    assert_eq!(database.worktree_discovery_observations()?, observations);
    discover_worktrees(&fixture.paths, Some(&hooks))?;
    assert!(database.worktree_discovery_observations()?.is_empty());
    assert!(!scan().await?.maintenance_scopes.contains(&system));

    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_health_scan_leaves_pending_prepares_alone_and_ordinary_links_forget_them() -> Result<()>
{
    let (fixture, source, entry) = Fixture::with_worktree()?;
    fs::write_sensitive_file(&fixture.repo.join("pv.yml"), "serve: false\n")?;
    fs::write_sensitive_file(
        &fixture.root.join("worktrees/feat/pv.yml"),
        "serve: false\nhooks:\n  prepare:\n    - echo pending\n",
    )?;
    Database::open(&fixture.paths)?.approve_hook_commands(
        &hook_approval_folder(&fixture.root.join("worktrees/feat")),
        &["echo pending".to_owned()],
    )?;
    let hooks = DaemonHooks::new(fixture.paths.clone());
    discover_worktrees(&fixture.paths, Some(&hooks))?;
    let worktree = worktree_id(&entry)?;
    assert!(hooks.prepare_is_blocked(&source.id, &worktree));
    let scan = crate::health::scan_runtime_health(
        fixture.paths.clone(),
        std::sync::Arc::new(crate::managed_resources::RuntimeCatalog::new(
            ScriptedClient::default(),
        )?),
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
    discover_worktrees(&fixture.paths, Some(&hooks))?;
    assert!(!hooks.prepare_is_blocked(&source.id, &worktree));
    assert!(!hooks.is_prepared(&source.id, &worktree));
    assert!(fixture.discovered()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn data_waits_while_its_returning_worktree_cannot_be_linked_yet() -> Result<()> {
    type Hold = fn(&Utf8Path, &Utf8Path) -> state::Result<()>;
    let catalog = RuntimeCatalog::new(ScriptedClient::default())?;
    // What keeps PV from linking the worktree, given its checkout and its Git entry, and whether
    // that also leaves open if another source's worktree in the repository returns.
    let holds: [(&str, bool, Hold); 4] = [
        ("prepare hook pending", false, |checkout, _| {
            let config = "hooks:\n  prepare:\n    - echo pending\n";
            fs::write_sensitive_file(&checkout.join("pv.yml"), config)
        }),
        ("entry can't be read", true, |_, entry| {
            fs::write_sensitive_file(&entry.join("gitdir"), "")
        }),
        ("entries can't be read", true, |_, entry| {
            let registrations = entry.parent().expect("an entry has a parent");
            fs::rename(registrations, &registrations.with_extension("moved"))?;
            fs::write_sensitive_file(registrations, "")
        }),
        ("source folder missing", true, |_, entry| {
            let repo = entry
                .ancestors()
                .nth(3)
                .expect("an entry is in its repository");
            Ok(fs::rename(repo, &repo.with_extension("moved"))?)
        }),
    ];
    for (name, holds_other, hold) in holds {
        let fixture = Fixture::new()?;
        let source = fixture.link("repo", "repo.test")?;
        fixture.link("repo/api", "api.test")?;
        let entry = fixture.add_worktree("feat")?;
        let checkout = fixture.root.join("worktrees/feat");
        fs::ensure_user_dir(&checkout.join("api"))?;
        fixture.discover()?;
        let mut database = Database::open(&fixture.paths)?;
        for slug in ["repo-feat", "api-feat"] {
            let worktree = database.project_by_slug(slug)?.context("not discovered")?;
            let prefix = format!("{slug}.");
            let cache = [("cache", prefix.as_str())];
            database.replace_project_resource_allocations(&worktree.id, "redis", "8.8", &cache)?;
            if slug == "api-feat" {
                database.unlink_project(&worktree.id)?;
            }
        }
        // PV drops a cleanup whose track has no data left.
        fs::ensure_user_dir(&fixture.paths.resource_data_dir("redis", "8.8"))?;
        database.unlink_project(&source.id)?;
        // PV tries to delete data that nothing takes back, but fails without the track. The health
        // scan asks for no more than that.
        let tried = async || -> Result<Vec<String>> {
            let slugs = |cleanups: Vec<PendingCleanupRecord>| {
                let slugs = cleanups.into_iter().map(|cleanup| cleanup.project_slug);
                slugs.collect::<Vec<_>>()
            };
            let database = Database::open(&fixture.paths)?;
            let untried = slugs(cleanups_to_request(&database)?);
            clean_up_removed_allocations(&fixture.paths, &catalog).await?;
            assert!(cleanups_to_request(&database)?.is_empty());
            let mut tried = database.pending_cleanups()?;
            tried.retain(|cleanup| cleanup.last_error.is_some());
            let tried = slugs(tried);
            assert!(untried.iter().all(|slug| tried.contains(slug)));
            assert_eq!(untried.is_empty(), tried.is_empty());
            Ok(tried)
        };

        fixture.link("repo", "repo.test")?;
        execute_batch(
            &mut database,
            "UPDATE pending_cleanups SET created_at = '2000-01-01T00:00:00Z'",
        )?;
        database.approve_hook_commands(&fixture.repo, &["echo pending".to_owned()])?;
        hold(&checkout, &entry)?;
        let hooks = DaemonHooks::new(fixture.paths.clone());
        discover_worktrees(&fixture.paths, Some(&hooks))?;
        assert!(fixture.discovered()?.is_empty(), "{name}");
        let expected: &[&str] = if holds_other { &[] } else { &["api-feat"] };
        assert_eq!(tried().await?, expected, "{name}");

        fs::delete_dir_all(&checkout)?;
        let moved = fixture.repo.with_extension("moved");
        if fs::path_is_directory(&moved)? {
            fs::rename(&moved, &fixture.repo)?;
        }
        fs::remove_file_if_exists(&fixture.repo.join(".git/worktrees"))
            .or_else(|_| fs::delete_dir_all(&fixture.repo.join(".git/worktrees")))?;
        let mut all = tried().await?;
        all.sort();
        assert_eq!(all, ["api-feat", "repo-feat"], "{name}");
    }
    Ok(())
}

#[test]
fn hook_approvals_use_the_folder_in_the_main_checkout() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::ensure_user_dir(&fixture.repo.join("apps/web"))?;
    // A main checkout and a folder outside Git keep their own folder.
    assert_eq!(
        hook_approval_folder(&fixture.repo.join("apps/web")),
        fixture.repo.join("apps/web")
    );
    let plain = fixture.root.join("plain");
    assert_eq!(hook_approval_folder(&plain), plain);
    // A worktree outside the main checkout maps back to it, keeping the subfolder.
    let entry = register_worktree(&fixture.repo, "feat", &fixture.root.join("elsewhere/feat"))?;
    let worktree_web = fixture.root.join("elsewhere/feat/apps/web");
    fs::ensure_user_dir(&worktree_web)?;
    assert_eq!(
        hook_approval_folder(&worktree_web),
        fs::canonicalize(&fixture.repo)?.join("apps/web")
    );
    // Approvals match the folder's text, so a trailing slash would make it another folder.
    assert_eq!(
        hook_approval_folder(&fixture.root.join("elsewhere/feat")).as_str(),
        fs::canonicalize(&fixture.repo)?.as_str()
    );
    // A hand-made `.git` file that Git's entry doesn't point back at keeps its own folder.
    let impostor = fixture.root.join("impostor");
    fs::write_sensitive_file(&impostor.join(".git"), &format!("gitdir: {entry}\n"))?;
    assert_eq!(hook_approval_folder(&impostor), impostor);
    // A forged entry outside the repository can't claim it, even when its back-reference matches
    // and its `commondir` names the repository.
    let forged = fixture.root.join("forged");
    let forged_entry = fixture.root.join("forged-entry");
    fs::write_sensitive_file(&forged.join(".git"), &format!("gitdir: {forged_entry}\n"))?;
    fs::write_sensitive_file(&forged_entry.join("gitdir"), &format!("{forged}/.git\n"))?;
    fs::write_sensitive_file(
        &forged_entry.join("commondir"),
        &format!("{}/.git\n", fixture.repo),
    )?;
    assert_eq!(hook_approval_folder(&forged), forged);
    // A folder whose `.git` is a symlink to a registered worktree's `.git` isn't that worktree.
    let symlinked = fixture.root.join("symlinked");
    fs::ensure_user_dir(&symlinked)?;
    fs::symlink_file(
        &fixture.root.join("elsewhere/feat/.git"),
        &symlinked.join(".git"),
    )?;
    assert_eq!(hook_approval_folder(&symlinked), symlinked);
    Ok(())
}
