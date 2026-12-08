//! Git worktree discovery: PV reads a source Project's `.git/worktrees/` directly, without running
//! `git`, and links each linked worktree as its own Project. DESIGN.md's Git Worktrees has the
//! rules.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use config::{ProjectConfigFile, RenderedProjectEnv};
use state::WorktreeDiscoveryIssueKind::{
    CheckoutUnreadable, EntryUnreadable, GitdirMissing, GitdirUnreadable, InvalidPvId,
    RegistrationDirectoryUnreadable, RepeatedPvId,
};
use state::{
    Database, DiscoveredProjectRecord, LinkDiscoveredProjectInput, ProjectMode, ProjectRecord,
    PvPaths, StateError, WorktreeDiscoveryIssue, WorktreeDiscoveryIssueKind,
    WorktreeDiscoveryObservation, WorktreeDiscoveryStatus,
};

use crate::hooks::DaemonHooks;
use crate::watcher::{ConfigModifiedTimes, config_modified_times};
use crate::{DaemonError, structured_log};

/// The PV-owned file in a worktree's Git entry directory that holds its worktree ID.
const WORKTREE_ID_FILE: &str = "pv-id";
const CONFIG_FILE: &str = "pv.yml";

/// One change that brings linked Projects in line with the worktrees Git registers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WorktreeChange {
    /// Links a worktree as a new Project, first writing a new worktree ID if it has none.
    Link {
        source_project_id: String,
        entry_dir: Utf8PathBuf,
        worktree_id: Option<String>,
        worktree_name: String,
        path: Utf8PathBuf,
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
    /// Git no longer registers the worktree.
    Remove { project_id: String },
    /// Git no longer registers a worktree the user unlinked.
    ForgetOptOut {
        source_project_id: String,
        worktree_id: String,
    },
}

pub(crate) struct WorktreePlan {
    pub(crate) changes: Vec<WorktreeChange>,
    pub(crate) discovery_updates: Vec<DiscoveryUpdate>,
    pub(crate) source_errors: Vec<(String, DaemonError)>,
}

pub(crate) struct DiscoveryUpdate {
    source_project_id: String,
    scan: SourceWorktrees,
    previous: Option<WorktreeDiscoveryObservation>,
}

/// A worktree Git registers, and where the source Project's path falls inside it.
struct Worktree {
    entry_dir: Utf8PathBuf,
    worktree_id: Option<String>,
    worktree_name: String,
    path: Utf8PathBuf,
}

/// The worktrees of a checked source, and the issues found scanning its registrations.
struct SourceWorktrees {
    checkout: Utf8PathBuf,
    worktrees: Vec<Worktree>,
    issues: Vec<WorktreeDiscoveryIssue>,
    blocked: bool,
}

impl SourceWorktrees {
    fn status(&self) -> Option<WorktreeDiscoveryStatus> {
        if self.blocked {
            Some(WorktreeDiscoveryStatus::Blocked)
        } else {
            (!self.issues.is_empty()).then_some(WorktreeDiscoveryStatus::Partial)
        }
    }

    fn matches(&self, observation: Option<&WorktreeDiscoveryObservation>) -> bool {
        match (self.status(), observation) {
            (None, None) => true,
            (Some(status), Some(observation)) => {
                status == observation.status
                    && self.checkout == observation.checkout
                    && self
                        .issues
                        .iter()
                        .eq(observation.issues.iter().map(|row| &row.issue))
            }
            _ => false,
        }
    }
}

/// Reads every source Project's worktrees and returns the changes discovery would make, without
/// changing anything.
pub(crate) fn plan_worktree_changes(database: &Database) -> Result<WorktreePlan, DaemonError> {
    let discovered = database.discovered_projects()?;
    let opt_outs = database.worktree_opt_outs()?;
    let mut observations = database
        .worktree_discovery_observations()?
        .into_iter()
        .map(|record| (record.source_project_id.clone(), record))
        .collect::<BTreeMap<_, _>>();
    let discovered_ids = discovered
        .iter()
        .map(|project| project.project_id.as_str())
        .collect::<BTreeSet<_>>();
    let mut plan = WorktreePlan {
        changes: Vec::new(),
        discovery_updates: Vec::new(),
        source_errors: Vec::new(),
    };

    for source in database.projects()? {
        if discovered_ids.contains(source.id.as_str()) {
            continue;
        }
        let mut scan = match source_worktrees(&source.path) {
            Ok(Some(source_worktrees)) => source_worktrees,
            Ok(None) => continue,
            Err(error) => {
                plan.source_errors.push((source.id, error));
                continue;
            }
        };
        let children = discovered
            .iter()
            .filter(|project| project.source_project_id == source.id)
            .collect::<Vec<_>>();
        let opted_out = opt_outs
            .iter()
            .filter(|opt_out| opt_out.source_project_id == source.id)
            .map(|opt_out| opt_out.worktree_id.as_str())
            .collect::<BTreeSet<_>>();
        if !scan.blocked {
            plan_source_changes(
                database,
                &source,
                &scan.worktrees,
                scan.issues.is_empty(),
                &children,
                &opted_out,
                &mut plan.changes,
            )?;
        }
        for issue in &mut scan.issues {
            if issue.worktree_id.as_ref().is_some_and(|id| {
                !opted_out.contains(id.as_str())
                    && !children.iter().any(|child| child.worktree_id == *id)
            }) {
                issue.worktree_id = None;
            }
        }
        let previous = observations.remove(&source.id);
        if !scan.matches(previous.as_ref()) {
            plan.discovery_updates.push(DiscoveryUpdate {
                source_project_id: source.id,
                scan,
                previous,
            });
        }
    }

    Ok(plan)
}

pub(crate) fn plan_worktree_changes_with_hooks(
    database: &Database,
    hooks: Option<&DaemonHooks>,
) -> Result<WorktreePlan, DaemonError> {
    let mut plan = plan_worktree_changes(database)?;
    if let Some(hooks) = hooks {
        plan.changes.retain(|change| {
            !matches!(change,
            WorktreeChange::Link { source_project_id, worktree_id: Some(worktree_id), .. }
                if hooks.prepare_is_blocked(source_project_id, worktree_id))
        });
    }
    Ok(plan)
}

#[cfg(test)]
pub(crate) fn discover_worktrees(paths: &PvPaths) -> Result<(), DaemonError> {
    discover_worktrees_with_hooks(paths, None)
}

/// Applies discovery's changes while system reconciliation holds the jobs lock. Commands are
/// handed to the independent runner; a discovery change that fails is logged, remembered in
/// `hooks` so the health scan doesn't keep requesting it, and retried by every system
/// reconciliation.
pub(crate) fn discover_worktrees_with_hooks(
    paths: &PvPaths,
    hooks: Option<&DaemonHooks>,
) -> Result<(), DaemonError> {
    let mut database = Database::open(paths)?;
    let plan = plan_worktree_changes_with_hooks(&database, hooks)?;
    for update in plan.discovery_updates {
        let DiscoveryUpdate {
            source_project_id,
            scan,
            previous,
        } = update;
        let Some(status) = scan.status() else {
            database.clear_worktree_discovery(&source_project_id)?;
            continue;
        };
        let log_issues = scan
            .issues
            .iter()
            .filter(|issue| {
                !previous
                    .as_ref()
                    .is_some_and(|record| record.issues.iter().any(|old| &old.issue == *issue))
            })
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
    let mut failed = Vec::new();
    for change in plan.changes {
        let subject = change_subject(&change).to_string();
        let attempt = change_attempt(&change);
        if let Err(error) = apply_change(paths, &mut database, change, hooks) {
            structured_log::worktree_discovery_failed(paths, &subject, &error.to_string());
            failed.push(attempt);
        }
    }
    if let Some(hooks) = hooks {
        hooks.remember_failed_worktree_changes(failed);
    }

    Ok(())
}

/// A discovery change and, for a link, the modified times of the worktree's config files. A
/// failed change is worth retrying once this differs.
pub(crate) type ChangeAttempt = (WorktreeChange, Option<ConfigModifiedTimes>);

pub(crate) fn change_attempt(change: &WorktreeChange) -> ChangeAttempt {
    let config = match change {
        WorktreeChange::Link { path, .. } => Some(config_modified_times(path)),
        _ => None,
    };
    (change.clone(), config)
}

pub(crate) fn registered_worktree_path(
    source: &Utf8Path,
    path: &Utf8Path,
    worktree_id: &str,
) -> Result<Option<Utf8PathBuf>, DaemonError> {
    // An unavailable source is not evidence of removal, and discovery leaves it alone too.
    let Some(SourceWorktrees {
        worktrees, issues, ..
    }) = source_worktrees(source)?
    else {
        return Ok(Some(path.to_owned()));
    };
    let registered = worktrees
        .into_iter()
        .find(|worktree| {
            worktree.worktree_id.as_deref() == Some(worktree_id)
                || (worktree.worktree_id.is_none() && worktree.path == path)
        })
        .map(|worktree| worktree.path);
    // A skipped entry may be this worktree's, and discovery doesn't remove it either.
    Ok(registered.or_else(|| (!issues.is_empty()).then(|| path.to_owned())))
}

/// Plans the changes for one source. `all_entries_read` is false when discovery skipped an entry,
/// which may be the one a discovered Project or an opt-out belongs to, so nothing is removed.
fn plan_source_changes(
    database: &Database,
    source: &ProjectRecord,
    worktrees: &[Worktree],
    all_entries_read: bool,
    children: &[&DiscoveredProjectRecord],
    opted_out: &BTreeSet<&str>,
    changes: &mut Vec<WorktreeChange>,
) -> Result<(), DaemonError> {
    let mut registered = BTreeSet::new();
    // Applied after the removals, so a re-created worktree can take the name its predecessor had.
    let mut worktree_changes = Vec::new();

    for worktree in worktrees {
        let child = match &worktree.worktree_id {
            Some(worktree_id) => children
                .iter()
                .find(|child| child.worktree_id == *worktree_id),
            None => children.iter().find(|child| child.path == worktree.path),
        };
        if let Some(child) = child {
            registered.insert(child.worktree_id.clone());
            if worktree.worktree_id.is_none() {
                worktree_changes.push(WorktreeChange::RestoreId {
                    entry_dir: worktree.entry_dir.clone(),
                    worktree_id: child.worktree_id.clone(),
                });
            } else if child.path != worktree.path && path_is_free(database, &worktree.path)? {
                worktree_changes.push(WorktreeChange::Move {
                    project_id: child.project_id.clone(),
                    path: worktree.path.clone(),
                });
            }
            continue;
        }
        if let Some(worktree_id) = &worktree.worktree_id {
            registered.insert(worktree_id.clone());
            if opted_out.contains(worktree_id.as_str()) {
                continue;
            }
        }
        if path_is_free(database, &worktree.path)? {
            worktree_changes.push(WorktreeChange::Link {
                source_project_id: source.id.clone(),
                entry_dir: worktree.entry_dir.clone(),
                worktree_id: worktree.worktree_id.clone(),
                worktree_name: worktree.worktree_name.clone(),
                path: worktree.path.clone(),
            });
        }
    }

    if all_entries_read {
        for child in children {
            if !registered.contains(&child.worktree_id) {
                changes.push(WorktreeChange::Remove {
                    project_id: child.project_id.clone(),
                });
            }
        }
        for worktree_id in opted_out {
            if !registered.contains(*worktree_id) {
                changes.push(WorktreeChange::ForgetOptOut {
                    source_project_id: source.id.clone(),
                    worktree_id: (*worktree_id).to_string(),
                });
            }
        }
    }
    changes.append(&mut worktree_changes);

    Ok(())
}

/// An existing directory no Project is linked at yet.
fn path_is_free(database: &Database, path: &Utf8Path) -> Result<bool, DaemonError> {
    Ok(state::fs::path_is_directory(path)? && database.project_by_path(path)?.is_none())
}

/// The worktrees of the repository whose main checkout holds `source_path`, or `None` when it
/// isn't a source: a missing directory, or one outside a main checkout.
fn source_worktrees(source_path: &Utf8Path) -> Result<Option<SourceWorktrees>, DaemonError> {
    // A missing source changes nothing: its disk might just not be mounted.
    if !state::fs::path_is_directory(source_path)? {
        return Ok(None);
    }
    let Some((main_checkout, relative_path)) = main_checkout(source_path)? else {
        return Ok(None);
    };
    let mut worktrees = Vec::new();
    let mut issues = Vec::new();
    let registrations = main_checkout.join(".git/worktrees");

    // Git deletes `worktrees/` with its last worktree, so a missing directory means none.
    let Ok(entries) = state::fs::read_dir_paths(&registrations) else {
        return Ok(Some(SourceWorktrees {
            checkout: main_checkout,
            worktrees,
            issues: vec![discovery_issue(
                registrations,
                RegistrationDirectoryUnreadable,
            )],
            blocked: true,
        }));
    };
    for entry_dir in entries {
        match read_entry(&entry_dir, &relative_path) {
            Ok(Some(worktree)) => worktrees.push(worktree),
            Ok(None) => {}
            Err(mut issue) => {
                if matches!(
                    issue.kind,
                    GitdirMissing | GitdirUnreadable | CheckoutUnreadable
                ) {
                    issue.worktree_id = read_worktree_id(&entry_dir).ok().flatten();
                }
                issues.push(issue);
            }
        }
    }

    // Two entries with one ID, such as a copied `pv-id`, would both claim one Project, and
    // nothing tells which one owns it.
    let mut worktree_ids = BTreeSet::new();
    let repeated_ids = worktrees
        .iter()
        .filter_map(|worktree| worktree.worktree_id.clone())
        .filter(|worktree_id| !worktree_ids.insert(worktree_id.clone()))
        .collect::<BTreeSet<_>>();
    let (repeated, worktrees): (Vec<_>, Vec<_>) = worktrees.into_iter().partition(|worktree| {
        worktree
            .worktree_id
            .as_ref()
            .is_some_and(|worktree_id| repeated_ids.contains(worktree_id))
    });
    // A skipped entry's ID is only a diagnostic association. It must not change which readable
    // entries discovery can use, and it is ambiguous if any other entry claims it.
    let ambiguous_ids = issues
        .iter()
        .filter_map(|issue| issue.worktree_id.clone())
        .filter(|id| !worktree_ids.insert(id.clone()))
        .collect::<BTreeSet<_>>();
    for issue in &mut issues {
        if issue
            .worktree_id
            .as_ref()
            .is_some_and(|id| ambiguous_ids.contains(id))
        {
            issue.worktree_id = None;
        }
    }
    issues.extend(repeated.into_iter().map(|worktree| WorktreeDiscoveryIssue {
        worktree_path: Some(worktree.path),
        ..discovery_issue(worktree.entry_dir, RepeatedPvId)
    }));
    issues.sort();

    Ok(Some(SourceWorktrees {
        checkout: main_checkout,
        worktrees,
        issues,
        blocked: false,
    }))
}

/// Reads one entry of `.git/worktrees/`, or `None` when it isn't a directory.
fn read_entry(
    entry_dir: &Utf8Path,
    relative_path: &Utf8Path,
) -> Result<Option<Worktree>, WorktreeDiscoveryIssue> {
    let issue = |kind| discovery_issue(entry_dir.to_owned(), kind);
    if !state::fs::path_is_directory(entry_dir).map_err(|_| issue(EntryUnreadable))? {
        return Ok(None);
    }
    let gitdir =
        state::fs::read_to_string(&entry_dir.join("gitdir")).map_err(|error| match error {
            StateError::Filesystem { source, .. } if source.kind() == io::ErrorKind::NotFound => {
                issue(GitdirMissing)
            }
            _ => issue(GitdirUnreadable),
        })?;
    // `gitdir` names the checkout's `.git` file, relative to the entry directory when Git's
    // `worktree.useRelativePaths` is on. Git truncates the file before rewriting it, so an
    // empty or partly written path is uncertain rather than a move.
    let checkout_git_file = normalize(&entry_dir.join(gitdir.trim()));
    if checkout_git_file.file_name() != Some(".git") {
        return Err(issue(GitdirUnreadable));
    }
    let Some(checkout) = checkout_git_file.parent() else {
        return Err(issue(GitdirUnreadable));
    };
    let Some(worktree_name) = checkout.file_name() else {
        return Err(issue(GitdirUnreadable));
    };
    let path = checkout.join(relative_path);
    let checkout_unreadable = |_| WorktreeDiscoveryIssue {
        worktree_path: Some(path.clone()),
        ..issue(CheckoutUnreadable)
    };
    let path = if state::fs::path_is_directory(&path).map_err(checkout_unreadable)? {
        state::fs::canonicalize(&path).map_err(checkout_unreadable)?
    } else {
        path
    };

    let worktree_id = read_worktree_id(entry_dir).map_err(|_| WorktreeDiscoveryIssue {
        worktree_path: Some(path.clone()),
        ..issue(InvalidPvId)
    })?;
    Ok(Some(Worktree {
        worktree_id,
        worktree_name: worktree_name.to_string(),
        entry_dir: entry_dir.to_owned(),
        path,
    }))
}

fn discovery_issue(
    entry_dir: Utf8PathBuf,
    kind: WorktreeDiscoveryIssueKind,
) -> WorktreeDiscoveryIssue {
    WorktreeDiscoveryIssue {
        entry_dir,
        kind,
        worktree_path: None,
        worktree_id: None,
    }
}

/// The main checkout holding `path` and `path` relative to it. The nearest `.git` decides: a
/// directory is a main checkout, and a file is a linked worktree or a submodule.
pub(crate) fn main_checkout(
    path: &Utf8Path,
) -> Result<Option<(Utf8PathBuf, Utf8PathBuf)>, DaemonError> {
    for ancestor in path.ancestors() {
        let git = ancestor.join(".git");
        if state::fs::path_is_directory(&git)? {
            let relative_path = path
                .strip_prefix(ancestor)
                .map_or_else(|_error| Utf8PathBuf::new(), Utf8Path::to_path_buf);
            return Ok(Some((ancestor.to_path_buf(), relative_path)));
        }
        if state::fs::path_entry_exists(&git)? {
            return Ok(None);
        }
    }

    Ok(None)
}

/// The folder whose hook approvals cover a Project at `path`: the same folder in the
/// repository's main checkout, wherever a registered linked worktree lives on disk. Anything PV
/// can't confirm, such as a submodule, a bare repository's worktree or an unreadable entry, keeps
/// `path`, so PV asks again instead of borrowing another folder's approvals.
pub fn hook_approval_folder(path: &Utf8Path) -> Utf8PathBuf {
    linked_worktree_main_folder(path).unwrap_or_else(|| path.to_owned())
}

fn linked_worktree_main_folder(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let checkout = path
        .ancestors()
        .find(|ancestor| state::fs::path_entry_exists(&ancestor.join(".git")).unwrap_or(false))?;
    let git_file = checkout.join(".git");
    // A main checkout's `.git` is a directory, which reads as an error here.
    let gitdir = state::fs::read_to_string(&git_file).ok()?;
    let entry_dir = normalize(&checkout.join(gitdir.trim().strip_prefix("gitdir:")?.trim()));
    // Git's entry names the checkout it registered. Comparing checkout folders, not `.git` files,
    // rejects a hand-made `.git` file and a `.git` symlinked to a registered worktree's.
    let registered = state::fs::read_to_string(&entry_dir.join("gitdir")).ok()?;
    let registered_git = normalize(&entry_dir.join(registered.trim()));
    if state::fs::canonicalize(registered_git.parent()?).ok()?
        != state::fs::canonicalize(checkout).ok()?
    {
        return None;
    }
    let common_dir = state::fs::read_to_string(&entry_dir.join("commondir")).ok()?;
    let common_dir =
        state::fs::canonicalize(&normalize(&entry_dir.join(common_dir.trim()))).ok()?;
    // A bare repository has no main checkout.
    if common_dir.file_name() != Some(".git") {
        return None;
    }
    // Git keeps the entry inside that repository; a folder elsewhere could name any repository.
    if state::fs::canonicalize(&entry_dir).ok()?.parent()
        != Some(common_dir.join("worktrees").as_path())
    {
        return None;
    }

    Some(common_dir.parent()?.join(path.strip_prefix(checkout).ok()?))
}

fn read_worktree_id(entry_dir: &Utf8Path) -> Result<Option<String>, DaemonError> {
    let path = entry_dir.join(WORKTREE_ID_FILE);
    if !state::fs::path_entry_exists(&path)? {
        return Ok(None);
    }
    let worktree_id = state::fs::read_to_string(&path)?.trim().to_string();
    state::validate_worktree_id(&worktree_id)
        .map_err(|_| invalid_entry(entry_dir, InvalidPvId.reason()))?;

    Ok(Some(worktree_id))
}

/// Resolves `.` and `..` without touching the filesystem, since the checkout may be gone.
fn normalize(path: &Utf8Path) -> Utf8PathBuf {
    let mut normalized = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component),
        }
    }

    normalized
}

fn apply_change(
    paths: &PvPaths,
    database: &mut Database,
    change: WorktreeChange,
    hooks: Option<&DaemonHooks>,
) -> Result<(), DaemonError> {
    match change {
        WorktreeChange::Link {
            source_project_id,
            entry_dir,
            worktree_id,
            worktree_name,
            path,
        } => {
            // Linking needs the worktree's Project config, and the env copy needs the source's too.
            // If either can't be read, the entry stays as it is, so the next scan plans the same
            // change and the health scan knows it already failed.
            let config_file = ProjectConfigFile::read_from_root(&path)?;
            // PV makes the initial env copy to spare each Project a hook that locates the main
            // checkout and copies the file.
            copy_source_env_file(database, &source_project_id, &path, &config_file)?;
            let worktree_id = match worktree_id {
                Some(worktree_id) => worktree_id,
                None => write_new_worktree_id(&entry_dir)?,
            };
            // Linking never waits for approval: unapproved hooks are skipped, not the worktree.
            let hooks_approved = crate::hooks::hooks_approved(
                database,
                &path,
                &crate::hooks::all_hook_commands(&config_file.config.hooks),
            )?;
            // Prepare can replace the copied env file. Defer linking until the hook finishes
            // so it cannot erase the managed block written by reconciliation.
            if let Some(hooks) = hooks
                && hooks_approved
                && !config_file.config.hooks.prepare.is_empty()
                && !hooks.is_prepared(&source_project_id, &worktree_id)
            {
                hooks.queue_prepare(
                    &source_project_id,
                    &worktree_id,
                    &path,
                    &config_file.config.hooks,
                )?;
                return Ok(());
            }
            let skipped_prepare =
                hooks.is_some() && !hooks_approved && !config_file.config.hooks.prepare.is_empty();
            let skipped_path = path.clone();
            let mode = if config_file.config.serve {
                ProjectMode::Served
            } else {
                ProjectMode::ResourceOnly
            };
            let linked = database.link_discovered_project(LinkDiscoveredProjectInput {
                source_project_id: source_project_id.clone(),
                worktree_id: worktree_id.clone(),
                worktree_name,
                path,
                config_path: config_file.path,
                mode,
            })?;
            if skipped_prepare {
                database.record_finished_job(
                    "hooks",
                    &format!("project:{}", linked.id),
                    Ok(&format!(
                        "prepare skipped: hook commands aren't approved; run `pv hooks:trust` in {skipped_path} to review them"
                    )),
                    &[],
                )?;
            }
            if let Some(hooks) = hooks {
                hooks.forget_prepare(&source_project_id, &worktree_id);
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
            let config_path = match ProjectConfigFile::read_from_root(&path) {
                Ok(config_file) => config_file.path,
                Err(_error) => path.join(CONFIG_FILE),
            };
            database.move_discovered_project(&project_id, &path, &config_path)?;
        }
        WorktreeChange::Remove { project_id } => {
            if let Some(discovered) = database
                .discovered_projects()?
                .into_iter()
                .find(|project| project.project_id == project_id)
            {
                crate::hooks::delete_log(
                    &paths
                        .worktree_hook_log(&discovered.source_project_id, &discovered.worktree_id),
                )?;
            }
            crate::hooks::delete_log(&paths.project_hook_log(&project_id))?;
            match state::fs::delete_dir_all(&paths.project_tls_dir(&project_id)) {
                Ok(()) => {}
                Err(StateError::Filesystem { source, .. })
                    if source.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            database.remove_discovered_project(&project_id)?;
        }
        WorktreeChange::ForgetOptOut {
            source_project_id,
            worktree_id,
        } => {
            database.forget_worktree_opt_out(&source_project_id, &worktree_id)?;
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
) -> Result<(), DaemonError> {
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

fn write_new_worktree_id(entry_dir: &Utf8Path) -> Result<String, DaemonError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|source| DaemonError::UnexpectedProtocolResponse {
        reason: format!("failed to generate a worktree ID: {source}"),
    })?;
    let worktree_id = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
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
        WorktreeChange::Link { entry_dir, .. } | WorktreeChange::RestoreId { entry_dir, .. } => {
            entry_dir.as_str()
        }
        WorktreeChange::Move { project_id, .. } | WorktreeChange::Remove { project_id } => {
            project_id
        }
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
