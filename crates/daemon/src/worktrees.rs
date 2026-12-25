//! Git worktree discovery: PV reads a source Project's `.git/worktrees/` directly, without running
//! `git`, and links each linked worktree as its own Project. DESIGN.md's Git Worktrees has the
//! rules. The same pass unlinks the ordinary Projects whose folder is gone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use config::{ProjectConfigFile, RenderedProjectEnv};
use platform::clock;
use state::WorktreeDiscoveryIssueKind::{
    CheckoutUnreadable, EntryUnreadable, GitdirMissing, GitdirUnreadable, InvalidPvId,
    RegistrationDirectoryUnreadable, RepeatedPvId,
};
use state::{
    Database, LinkDiscoveredProjectInput, ProjectRecord, PvPaths, StateError, UnlinkedProject,
    WorktreeDiscoveryIssue, WorktreeDiscoveryObservation, WorktreeDiscoveryStatus,
};

use crate::hooks::DaemonHooks;
use crate::unlink::unlink_project;
use crate::watcher::{ConfigModifiedTimes, config_modified_times};
use crate::{DaemonError, Result, structured_log};

/// The PV-owned file in a worktree's Git entry directory that holds its worktree ID.
const WORKTREE_ID_FILE: &str = "pv-id";

/// One change that brings linked Projects in line with the worktrees Git registers.
#[derive(Debug, Eq, Hash, PartialEq)]
pub(crate) enum WorktreeChange {
    /// Links a worktree as a new Project, first writing a new worktree ID if it has none.
    Link {
        source_project_id: String,
        worktree: Worktree,
    },
    /// Writes back the ID of a discovered Project whose ID file is gone, found by its path.
    RestoreId {
        entry_dir: Utf8PathBuf,
        worktree_id: String,
    },
    /// Follows `git worktree move`.
    Move {
        project_id: String,
        path: Utf8PathBuf,
    },
    /// A linked Project's folder, or the checkout of a worktree Git still registers, went missing or
    /// no longer counts as missing.
    Missing { project_id: String, missing: bool },
    /// The folder of an ordinary Project stayed missing too long.
    Unlink { project_id: String },
    /// Git no longer registers the worktree, or its checkout stayed missing too long.
    Remove { project_id: String },
    /// Git no longer registers a worktree the user unlinked.
    ForgetOptOut {
        source_project_id: String,
        worktree_id: String,
    },
}

#[derive(Default)]
pub(crate) struct WorktreePlan {
    pub(crate) changes: Vec<WorktreeChange>,
    pub(crate) discovery_updates: Vec<DiscoveryUpdate>,
    pub(crate) source_errors: Vec<(String, DaemonError)>,
    /// The source and, if PV could read it, the worktree ID of each skipped entry.
    unreadable_entries: Vec<(String, Option<String>)>,
}

pub(crate) struct DiscoveryUpdate {
    source_project_id: String,
    scan: SourceWorktrees,
    previous_issues: Vec<WorktreeDiscoveryIssue>,
}

/// A worktree Git registers, and where the source Project's path falls inside it.
#[derive(Debug, Eq, Hash, PartialEq)]
pub(crate) struct Worktree {
    entry_dir: Utf8PathBuf,
    worktree_id: Option<String>,
    worktree_name: String,
    path: Utf8PathBuf,
    checkout_missing: bool,
}

impl Worktree {
    /// Whether `git worktree add` is still checking the worktree out, when its Project config may
    /// not exist yet. Git locks a new entry first and writes its index after every other file.
    /// `--lock` keeps the lock and `--no-checkout` writes no index, so neither tells alone. PV gives
    /// a worktree its ID only after this, so one with an ID is returning and must link: its data
    /// would be deleted otherwise.
    fn is_being_checked_out(&self) -> bool {
        self.worktree_id.is_none()
            && matches!(
                state::fs::path_entry_exists(&self.entry_dir.join("locked")),
                Ok(true)
            )
            && matches!(
                state::fs::path_entry_exists(&self.entry_dir.join("index")),
                Ok(false)
            )
    }

    fn matches(&self, id: &str, path: &Utf8Path) -> bool {
        match &self.worktree_id {
            Some(registered) => registered == id,
            None => self.path == path,
        }
    }

    /// Whether the folder at the worktree's path is its checkout. Git keeps the entry of a missing
    /// checkout, so a plain folder, a clone, or another worktree's checkout may have taken its
    /// place, and only the folder's `.git` file tells.
    fn owns_checkout(&self) -> bool {
        state::linked_worktree(&self.path).is_some_and(|(_, entry_dir)| {
            match (
                state::fs::canonicalize(&entry_dir),
                state::fs::canonicalize(&self.entry_dir),
            ) {
                (Ok(owner), Ok(entry_dir)) => owner == entry_dir,
                // After the main checkout moved, the file names its old path until
                // `git worktree repair`.
                _ => true,
            }
        })
    }
}

/// The worktrees of a checked source, and the issues found scanning its registrations.
struct SourceWorktrees {
    checkout: Utf8PathBuf,
    worktrees: Vec<Worktree>,
    issues: Vec<WorktreeDiscoveryIssue>,
}

impl SourceWorktrees {
    fn status(&self) -> Option<WorktreeDiscoveryStatus> {
        Some(match self.issues.first()?.kind {
            RegistrationDirectoryUnreadable => WorktreeDiscoveryStatus::Blocked,
            _ => WorktreeDiscoveryStatus::Partial,
        })
    }

    fn matches(&self, observation: Option<&WorktreeDiscoveryObservation>) -> bool {
        match (self.status(), observation) {
            (None, None) => true,
            (Some(status), Some(observation)) => {
                status == observation.status
                    && self.checkout == observation.checkout
                    && self.issues == observation.issues
            }
            _ => false,
        }
    }
}

/// Reads every source Project's worktrees and returns the changes discovery would make, without
/// changing anything.
pub(crate) fn plan_worktree_changes(
    database: &Database,
    projects: &[ProjectRecord],
    hooks: Option<&DaemonHooks>,
) -> Result<WorktreePlan> {
    let mut opt_outs = database.worktree_opt_outs()?;
    let mut observations = database
        .worktree_discovery_observations()?
        .into_iter()
        .map(|record| (record.source_project_id.clone(), record))
        .collect::<BTreeMap<_, _>>();
    let mut children_by_source = BTreeMap::<_, BTreeMap<_, _>>::new();
    for project in projects {
        if let Some(worktree) = &project.worktree {
            children_by_source
                .entry(&worktree.source_project_id)
                .or_default()
                .insert(worktree.worktree_id.as_str(), project);
        }
    }
    let mut plan = WorktreePlan::default();

    // A worktree's source may be on the same drive, and PV doesn't scan the worktrees of a source
    // that isn't there.
    for child in projects.iter().filter(|project| project.worktree.is_some()) {
        if child.removal_at.is_some() && !database.drive_is_mounted(&child.id)? {
            plan.changes.push(WorktreeChange::Missing {
                project_id: child.id.clone(),
                missing: false,
            });
        }
    }
    for source in projects.iter().filter(|project| project.worktree.is_none()) {
        let missing = folder_is_gone(&source.path) && database.drive_is_mounted(&source.id)?;
        if missing && removal_is_due(source) {
            plan.changes.push(WorktreeChange::Unlink {
                project_id: source.id.clone(),
            });
            continue;
        }
        if missing != source.removal_at.is_some() {
            plan.changes.push(WorktreeChange::Missing {
                project_id: source.id.clone(),
                missing,
            });
        }
        let mut scan = match source_worktrees(&source.path) {
            Ok(Some(source_worktrees)) => source_worktrees,
            Ok(None) => continue,
            Err(error) => {
                plan.source_errors.push((source.id.clone(), error));
                continue;
            }
        };
        let children = children_by_source.remove(&source.id).unwrap_or_default();
        let opted_out = opt_outs.remove(&source.id).unwrap_or_default();
        plan_source_changes(
            database,
            &source.id,
            &mut scan,
            &children,
            &opted_out,
            hooks,
            &mut plan.changes,
        )?;
        for issue in &mut scan.issues {
            plan.unreadable_entries
                .push((source.id.clone(), issue.worktree_id.clone()));
            if issue
                .worktree_id
                .as_ref()
                .is_some_and(|id| !opted_out.contains(id) && !children.contains_key(id.as_str()))
            {
                issue.worktree_id = None;
            }
        }
        let previous = observations.remove(&source.id);
        if !scan.matches(previous.as_ref()) {
            plan.discovery_updates.push(DiscoveryUpdate {
                source_project_id: source.id.clone(),
                scan,
                previous_issues: previous.map(|record| record.issues).unwrap_or_default(),
            });
        }
    }

    Ok(plan)
}

/// The worktrees that may still take back their waiting data, with their source's slug: PV has yet to
/// link them, such as while their prepare hook runs, or can't read their Git entry. Without an ID, it
/// may be any worktree of the source.
pub(crate) fn returning_worktrees(
    database: &Database,
) -> Result<BTreeSet<(Option<String>, String)>> {
    let projects = database.projects()?;
    // Without `hooks`, the plan also has the worktrees whose prepare hook runs or failed.
    let plan = plan_worktree_changes(database, &projects, None)?;
    let to_link = plan.changes.into_iter().filter_map(|change| match change {
        // No data waits for a worktree without an ID, because it is new.
        WorktreeChange::Link {
            source_project_id,
            worktree,
        } => Some((source_project_id, Some(worktree.worktree_id?))),
        _ => None,
    });
    let unreadable_sources = plan
        .source_errors
        .into_iter()
        .map(|(source_project_id, _)| source_project_id);
    // Discovery skips a source whose folder is missing. Its worktrees may still be there.
    let missing_sources = projects
        .iter()
        .filter(|project| !matches!(state::fs::path_entry_exists(&project.path), Ok(true)))
        .map(|project| project.id.clone());

    Ok(to_link
        .chain(plan.unreadable_entries)
        .chain(
            unreadable_sources
                .chain(missing_sources)
                .map(|source_project_id| (source_project_id, None)),
        )
        .filter_map(|(source_project_id, worktree_id)| {
            let source = projects
                .iter()
                .find(|project| project.id == source_project_id)?;
            Some((worktree_id, source.slug.clone()))
        })
        .collect())
}

/// Applies discovery's changes while system reconciliation holds the jobs lock. Commands are
/// handed to the independent runner; a discovery change that fails is logged, remembered in
/// `hooks` so the health scan doesn't keep requesting it, and retried by every system
/// reconciliation.
pub(crate) fn discover_worktrees(paths: &PvPaths, hooks: Option<&DaemonHooks>) -> Result<()> {
    let mut database = Database::open(paths)?;
    let plan = plan_worktree_changes(&database, &database.projects()?, hooks)?;
    for DiscoveryUpdate {
        source_project_id,
        scan,
        previous_issues,
    } in plan.discovery_updates
    {
        let Some(status) = scan.status() else {
            database.clear_worktree_discovery(&source_project_id)?;
            continue;
        };
        let log_issues = scan
            .issues
            .iter()
            .filter(|issue| !previous_issues.contains(issue))
            .cloned()
            .collect::<Vec<_>>();
        if database.record_worktree_discovery(
            &source_project_id,
            &scan.checkout,
            status,
            scan.issues,
        )? {
            for issue in log_issues {
                structured_log::worktree_discovery_issue(paths, &source_project_id, &issue);
            }
        }
    }
    let mut failed = FailedChanges::new();
    for change in plan.changes {
        let config = hooks.and_then(|_| change_config(&change));
        if let Err(error) = apply_change(paths, &mut database, &change, hooks) {
            structured_log::worktree_discovery_failed(
                paths,
                change_subject(&change),
                &error.to_string(),
            );
            failed.insert(change, config);
        }
    }
    if let Some(hooks) = hooks {
        hooks.remember_failed_worktree_changes(failed);
    }
    for project in database.projects()? {
        database.record_mount_point(&project)?;
    }

    Ok(())
}

/// Remember a failed link only until its worktree's config changes.
pub(crate) type FailedChanges = HashMap<WorktreeChange, Option<ConfigModifiedTimes>>;

pub(crate) fn change_config(change: &WorktreeChange) -> Option<ConfigModifiedTimes> {
    match change {
        WorktreeChange::Link { worktree, .. } => Some(config_modified_times(&worktree.path)),
        _ => None,
    }
}

/// One scan per source for a single pass over pending hooks.
#[derive(Default)]
pub(crate) struct Registrations {
    sources: HashMap<Utf8PathBuf, Result<Option<SourceWorktrees>>>,
}

impl Registrations {
    pub(crate) fn registered_path(
        &mut self,
        source: Utf8PathBuf,
        path: &Utf8Path,
        worktree_id: &str,
    ) -> std::result::Result<Option<Utf8PathBuf>, &DaemonError> {
        let scan = self
            .sources
            .entry(source)
            .or_insert_with_key(|source| source_worktrees(source));
        // An unavailable source is not evidence of removal, and discovery leaves it alone too.
        let Some(scan) = scan.as_ref()? else {
            return Ok(Some(path.to_owned()));
        };
        let registered = scan
            .worktrees
            .iter()
            .find(|worktree| worktree.matches(worktree_id, path))
            .map(|worktree| worktree.path.clone());
        // A skipped entry may be this worktree's, and discovery doesn't remove it either.
        Ok(registered.or_else(|| (!scan.issues.is_empty()).then(|| path.to_owned())))
    }
}

/// Whether the folder of an ordinary Project was deleted or moved. Only a definite "not found"
/// counts. Without its parent folder that one may have been renamed, and inside a Git checkout it may
/// only be absent from the current branch.
fn folder_is_gone(path: &Utf8Path) -> bool {
    matches!(state::fs::path_entry_exists(path), Ok(false))
        && path.parent().is_some_and(|parent| {
            matches!(state::fs::path_is_directory(parent), Ok(true))
                && matches!(state::fs::git_checkout_root(parent), Ok(None))
        })
}

/// Whether a Project's folder has been missing for as long as PV waits.
fn removal_is_due(project: &ProjectRecord) -> bool {
    project
        .removal_at
        .is_some_and(|removal_at| removal_at <= clock::system_time())
}

fn plan_source_changes(
    database: &Database,
    source_id: &str,
    scan: &mut SourceWorktrees,
    children: &BTreeMap<&str, &ProjectRecord>,
    opted_out: &BTreeSet<String>,
    hooks: Option<&DaemonHooks>,
    changes: &mut Vec<WorktreeChange>,
) -> Result<()> {
    // An unreadable entry may belong to any Project or opt-out. Only remove after a complete scan.
    let complete = scan.status().is_none();
    let mut registered = BTreeSet::new();
    // Applied after the removals, so a re-created worktree can take the name its predecessor had.
    let mut worktree_changes = Vec::new();

    for worktree in scan.worktrees.drain(..) {
        let child = match &worktree.worktree_id {
            Some(id) => children.get_key_value(id.as_str()),
            None => children
                .iter()
                .find(|(_, child)| child.path == worktree.path),
        };
        if let Some((&id, child)) = child {
            // Once the main checkout moved, a relative registration names another folder, but the
            // checkout may be where it was.
            let missing = worktree.checkout_missing
                && matches!(state::fs::path_entry_exists(&child.path), Ok(false));
            // While the drive isn't mounted, the checkout may still be on it.
            let unknown = missing && !database.drive_is_mounted(&child.id)?;
            // A worktree whose checkout stayed missing too long counts as one Git removed.
            if !missing || unknown || !removal_is_due(child) {
                registered.insert(id);
            }
            // A checkout that exists again always stops the wait, but only a complete scan starts
            // one.
            if !unknown && missing != child.removal_at.is_some() && (complete || !missing) {
                worktree_changes.push(WorktreeChange::Missing {
                    project_id: child.id.clone(),
                    missing,
                });
            }
            if worktree.worktree_id.is_none() {
                worktree_changes.push(WorktreeChange::RestoreId {
                    entry_dir: worktree.entry_dir,
                    worktree_id: id.to_owned(),
                });
            } else if child.path != worktree.path && path_is_free(database, &worktree.path)? {
                worktree_changes.push(WorktreeChange::Move {
                    project_id: child.id.clone(),
                    path: worktree.path,
                });
            }
            continue;
        }
        if let Some(id) = &worktree.worktree_id
            && let Some(ignored) = opted_out.get(id)
        {
            registered.insert(ignored.as_str());
            continue;
        }
        if worktree.is_being_checked_out()
            || !path_is_free(database, &worktree.path)?
            || !worktree.owns_checkout()
        {
            continue;
        }
        if let (Some(hooks), Some(id)) = (hooks, &worktree.worktree_id)
            && hooks.prepare_is_blocked(source_id, id)
        {
            continue;
        }
        worktree_changes.push(WorktreeChange::Link {
            source_project_id: source_id.to_owned(),
            worktree,
        });
    }

    if complete {
        for (&id, child) in children {
            if !registered.contains(id) {
                changes.push(WorktreeChange::Remove {
                    project_id: child.id.clone(),
                });
            }
        }
        for worktree_id in opted_out {
            if !registered.contains(worktree_id.as_str()) {
                changes.push(WorktreeChange::ForgetOptOut {
                    source_project_id: source_id.to_owned(),
                    worktree_id: worktree_id.clone(),
                });
            }
        }
    }
    changes.append(&mut worktree_changes);

    Ok(())
}

/// An existing directory no Project is linked at yet.
fn path_is_free(database: &Database, path: &Utf8Path) -> Result<bool> {
    Ok(state::fs::path_is_directory(path)? && database.project_by_path(path)?.is_none())
}

/// The worktrees of the repository whose main checkout holds `source_path`, or `None` when it
/// isn't a source: a missing directory, or one outside a main checkout.
fn source_worktrees(source_path: &Utf8Path) -> Result<Option<SourceWorktrees>> {
    // A missing source changes nothing: its disk might just not be mounted.
    if !state::fs::path_is_directory(source_path)? {
        return Ok(None);
    }
    let Some((main_checkout, relative_path)) = main_checkout(source_path)? else {
        return Ok(None);
    };
    let mut scan = SourceWorktrees {
        checkout: main_checkout.to_owned(),
        worktrees: Vec::new(),
        issues: Vec::new(),
    };
    let registrations = main_checkout.join(".git/worktrees");

    // Git deletes `worktrees/` with its last worktree, so a missing directory means none.
    let Ok(entries) = state::fs::read_dir_paths(&registrations) else {
        scan.issues
            .push(RegistrationDirectoryUnreadable.at(registrations));
        return Ok(Some(scan));
    };
    for entry_dir in entries {
        match read_entry(&entry_dir, relative_path) {
            Ok(Some(worktree)) => scan.worktrees.push(worktree),
            Ok(None) => {}
            Err(mut issue) => {
                if matches!(
                    issue.kind,
                    GitdirMissing | GitdirUnreadable | CheckoutUnreadable
                ) {
                    issue.worktree_id = read_worktree_id(&entry_dir).ok().flatten();
                }
                scan.issues.push(issue);
            }
        }
    }

    // Two entries with one ID, such as a copied `pv-id`, would both claim one Project, and
    // nothing tells which one owns it.
    let mut claims = BTreeMap::<_, usize>::new();
    for worktree in &scan.worktrees {
        if let Some(id) = &worktree.worktree_id {
            *claims.entry(id.clone()).or_default() += 1;
        }
    }
    let repeated = scan.worktrees.extract_if(.., |worktree| {
        worktree
            .worktree_id
            .as_ref()
            .is_some_and(|id| claims[id] > 1)
    });
    scan.issues
        .extend(repeated.map(|worktree| WorktreeDiscoveryIssue {
            worktree_path: Some(worktree.path),
            ..RepeatedPvId.at(worktree.entry_dir)
        }));

    // Skipped entries can only lose an ambiguous diagnostic ID. They never disqualify a readable entry.
    for issue in &scan.issues {
        if let Some(id) = &issue.worktree_id {
            *claims.entry(id.clone()).or_default() += 1;
        }
    }
    for issue in &mut scan.issues {
        if issue.worktree_id.as_ref().is_some_and(|id| claims[id] > 1) {
            issue.worktree_id = None;
        }
    }
    scan.issues.sort();
    Ok(Some(scan))
}

/// Reads one entry of `.git/worktrees/`, or `None` when it isn't a directory.
fn read_entry(
    entry_dir: &Utf8Path,
    relative_path: &Utf8Path,
) -> std::result::Result<Option<Worktree>, WorktreeDiscoveryIssue> {
    if !state::fs::path_is_directory(entry_dir).map_err(|_| EntryUnreadable.at(entry_dir))? {
        return Ok(None);
    }
    let gitdir = state::fs::read_optional_to_string(&entry_dir.join("gitdir"))
        .map_err(|_| GitdirUnreadable.at(entry_dir))?
        .ok_or_else(|| GitdirMissing.at(entry_dir))?;
    // `gitdir` names the checkout's `.git` file, relative to the entry directory when Git's
    // `worktree.useRelativePaths` is on. Git truncates the file before rewriting it, so an
    // empty or partly written path is uncertain rather than a move.
    let checkout_git_file = state::fs::normalize(&entry_dir.join(gitdir.trim()));
    if checkout_git_file.file_name() != Some(".git") {
        return Err(GitdirUnreadable.at(entry_dir));
    }
    let checkout = checkout_git_file
        .parent()
        .ok_or_else(|| GitdirUnreadable.at(entry_dir))?;
    let worktree_name = checkout
        .file_name()
        .ok_or_else(|| GitdirUnreadable.at(entry_dir))?;
    let path = checkout.join(relative_path);
    let checkout_unreadable = |_| WorktreeDiscoveryIssue {
        worktree_path: Some(path.clone()),
        ..CheckoutUnreadable.at(entry_dir)
    };
    let path = if state::fs::path_is_directory(&path).map_err(checkout_unreadable)? {
        state::fs::canonicalize(&path).map_err(checkout_unreadable)?
    } else {
        path
    };

    // Only a definite "not found" counts, for the whole checkout: its branch may lack the source's
    // subfolder. Git doesn't prune a locked worktree either.
    let checkout_missing = matches!(state::fs::path_entry_exists(checkout), Ok(false))
        && matches!(
            state::fs::path_entry_exists(&entry_dir.join("locked")),
            Ok(false)
        );

    let worktree_id = read_worktree_id(entry_dir).map_err(|_| WorktreeDiscoveryIssue {
        worktree_path: Some(path.clone()),
        ..InvalidPvId.at(entry_dir)
    })?;
    Ok(Some(Worktree {
        worktree_id,
        worktree_name: worktree_name.to_string(),
        entry_dir: entry_dir.to_owned(),
        path,
        checkout_missing,
    }))
}

/// The main checkout holding `path` and `path` relative to it. The nearest `.git` decides: a
/// directory is a main checkout, and a file is a linked worktree or a submodule.
pub(crate) fn main_checkout(path: &Utf8Path) -> Result<Option<(&Utf8Path, &Utf8Path)>> {
    for ancestor in path.ancestors() {
        let git = ancestor.join(".git");
        if state::fs::path_is_directory(&git)? {
            let relative = path
                .strip_prefix(ancestor)
                .expect("an ancestor is always a prefix of its path");
            return Ok(Some((ancestor, relative)));
        }
        if state::fs::path_entry_exists(&git)? {
            return Ok(None);
        }
    }

    Ok(None)
}

fn read_worktree_id(entry_dir: &Utf8Path) -> Result<Option<String>> {
    let path = entry_dir.join(WORKTREE_ID_FILE);
    if !state::fs::path_entry_exists(&path)? {
        return Ok(None);
    }
    let worktree_id = state::fs::read_to_string(&path)?.trim().to_string();
    state::validate_worktree_id(&worktree_id)
        .map_err(|_| invalid_entry(entry_dir, InvalidPvId.reason()))?;

    Ok(Some(worktree_id))
}

fn apply_change(
    paths: &PvPaths,
    database: &mut Database,
    change: &WorktreeChange,
    hooks: Option<&DaemonHooks>,
) -> Result<()> {
    match change {
        WorktreeChange::Link {
            source_project_id,
            worktree,
        } => {
            let path = &worktree.path;
            // Linking needs the worktree's Project config, and the env copy needs the source's too.
            // If either can't be read, the entry stays as it is, so the next scan plans the same
            // change and the health scan knows it already failed.
            let config_file = ProjectConfigFile::read_from_root(path)?;
            // PV makes the initial env copy to spare each Project a hook that locates the main
            // checkout and copies the file.
            copy_source_env_file(database, source_project_id, path, &config_file)?;
            let worktree_id = match &worktree.worktree_id {
                Some(worktree_id) => worktree_id,
                None => &write_new_worktree_id(&worktree.entry_dir)?,
            };
            // Linking never waits for approval: unapproved hooks are skipped, not the worktree.
            let hooks_approved =
                crate::hooks::hooks_approved(database, path, &config_file.config.hooks)?;
            // Prepare can replace the copied env file. Defer linking until the hook finishes
            // so it cannot erase the managed block written by reconciliation.
            let prepare = hooks.filter(|_| !config_file.config.hooks.prepare.is_empty());
            if let Some(hooks) = prepare
                && hooks_approved
                && !hooks.is_prepared(source_project_id, worktree_id)
            {
                hooks.queue_prepare(
                    source_project_id,
                    worktree_id,
                    path,
                    config_file.config.hooks,
                )?;
                return Ok(());
            }
            let mode = config_file.config.project_mode();
            let linked = database.link_discovered_project(LinkDiscoveredProjectInput {
                source_project_id: source_project_id.clone(),
                worktree_id: worktree_id.clone(),
                worktree_name: worktree.worktree_name.clone(),
                path: path.clone(),
                config_path: config_file.path,
                mode,
            })?;
            if prepare.is_some() && !hooks_approved {
                database.record_hook_run(
                    &format!("project:{}", linked.id),
                    Ok(&format!(
                        "prepare skipped: hook commands aren't approved; run `pv hooks:trust` in {} to review them",
                        linked.path
                    )),
                    false,
                )?;
            }
            if let Some(hooks) = hooks {
                hooks.forget_prepare(source_project_id, worktree_id);
            }
        }
        WorktreeChange::RestoreId {
            entry_dir,
            worktree_id,
        } => {
            state::fs::write_new_file(
                &entry_dir.join(WORKTREE_ID_FILE),
                &format!("{worktree_id}\n"),
            )?;
        }
        WorktreeChange::Move { project_id, path } => {
            let config_path = match ProjectConfigFile::read_from_root(path) {
                Ok(config_file) => config_file.path,
                Err(_error) => path.join(ProjectConfigFile::NAMES[0]),
            };
            database.move_discovered_project(project_id, path, &config_path)?;
        }
        WorktreeChange::Missing {
            project_id,
            missing,
        } => {
            let since = missing.then(|| clock::system_time().into());
            database.record_missing_since(project_id, since)?;
        }
        WorktreeChange::Unlink { project_id } => {
            // `pv link` may have followed the folder since the change was planned.
            if !removal_is_due(&database.require_project(project_id)?) {
                return Ok(());
            }
            for (UnlinkedProject { project, .. }, env_error) in
                unlink_project(paths, database, project_id)?
            {
                structured_log::missing_project_unlinked(
                    paths,
                    &project.slug,
                    project.path.as_str(),
                );
                if let Some(error) = env_error {
                    structured_log::env_not_cleared(paths, &project.slug, &error.to_string());
                }
            }
        }
        WorktreeChange::Remove { project_id } => {
            if let Some(discovered) = database
                .project_by_id(project_id)?
                .and_then(|project| project.worktree)
            {
                crate::hooks::delete_log(
                    &paths
                        .worktree_hook_log(&discovered.source_project_id, &discovered.worktree_id),
                )?;
            }
            crate::hooks::delete_log(&paths.project_hook_log(project_id))?;
            state::fs::remove_dir_all_if_exists(&paths.project_tls_dir(project_id))?;
            database.remove_discovered_project(project_id)?;
        }
        WorktreeChange::ForgetOptOut {
            source_project_id,
            worktree_id,
        } => {
            database.forget_worktree_opt_out(source_project_id, worktree_id)?;
        }
    }

    Ok(())
}

/// Copies the source Project's configured env file to a new worktree that has none. The copy gets
/// the user's `# pv: ` lines back and an empty PV-managed block, so nothing in it points at the
/// source's databases before reconciliation renders the worktree's own block.
fn copy_source_env_file(
    database: &Database,
    source_project_id: &str,
    path: &Utf8Path,
    config_file: &ProjectConfigFile,
) -> Result<()> {
    let target = config::resolve_project_env_file_path(path, &config_file.config)?;
    let Some(source) = database.project_by_id(source_project_id)? else {
        return Ok(());
    };
    if state::fs::path_entry_exists(&target)? {
        return Ok(());
    }
    let source_config = ProjectConfigFile::read_from_root(&source.path)?;
    let source_env_file =
        config::resolve_project_env_file_path(&source.path, &source_config.config)?;
    if !state::fs::path_entry_exists(&source_env_file)? {
        return Ok(());
    }
    let copy = config::transform_managed_env_block(
        Some(&state::fs::read_to_string(&source_env_file)?),
        &RenderedProjectEnv::default(),
    )?;
    state::fs::write_new_file(&target, &copy.content)?;

    Ok(())
}

fn write_new_worktree_id(entry_dir: &Utf8Path) -> Result<String> {
    let worktree_id = crate::random_hex().map_err(|source| {
        DaemonError::unexpected(format!("failed to generate a worktree ID: {source}"))
    })?;
    match state::fs::write_new_file(
        &entry_dir.join(WORKTREE_ID_FILE),
        &format!("{worktree_id}\n"),
    ) {
        Ok(()) => Ok(worktree_id),
        // Another source in the same repository linked this worktree earlier in the run.
        Err(StateError::Filesystem { source, .. })
            if source.kind() == io::ErrorKind::AlreadyExists =>
        {
            read_worktree_id(entry_dir)?
                .ok_or_else(|| invalid_entry(entry_dir, "its pv-id file disappeared"))
        }
        Err(error) => Err(error.into()),
    }
}

fn change_subject(change: &WorktreeChange) -> &str {
    match change {
        WorktreeChange::Link { worktree, .. } => worktree.entry_dir.as_str(),
        WorktreeChange::RestoreId { entry_dir, .. } => entry_dir.as_str(),
        WorktreeChange::Move { project_id, .. }
        | WorktreeChange::Missing { project_id, .. }
        | WorktreeChange::Unlink { project_id }
        | WorktreeChange::Remove { project_id } => project_id,
        WorktreeChange::ForgetOptOut {
            source_project_id, ..
        } => source_project_id,
    }
}

fn invalid_entry(entry_dir: &Utf8Path, reason: &str) -> DaemonError {
    StateError::Filesystem {
        path: entry_dir.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidData, reason.to_string()),
    }
    .into()
}
