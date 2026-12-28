//! Follows linked Projects' config files, and the Git worktree entries of worktree discovery
//! sources, through OS file events, so an idle daemon does no watcher work. DESIGN.md has the
//! rules.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};
use config::ProjectConfigFile;
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use state::{Database, ProjectConfigWatch, PvPaths, StateError, fs};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::reconciliation::{ReconciliationDebouncer, ReconciliationScope};
use crate::{Result, structured_log};

pub(crate) struct ProjectConfigWatcher {
    paths: PvPaths,
    state: Mutex<WatchState>,
}

pub(crate) enum WatchMessage {
    Event(notify::Result<Event>),
    /// The watched paths changed, which restarts FSEvents' stream, so events may have been
    /// missed.
    Restarted,
}

struct WatchState {
    /// `None` until the OS provides one. Linux limits how many a user's programs hold together.
    watcher: Option<RecommendedWatcher>,
    messages: UnboundedSender<WatchMessage>,
    watched: BTreeMap<Utf8PathBuf, RecursiveMode>,
    projects: BTreeMap<String, WatchedProject>,
}

struct WatchedProject {
    path: Utf8PathBuf,
    /// The canonical paths whose events request the Project's job: `pv.yml` and `pv.yaml` in the
    /// Project directory, the files they link to, and on Linux the repository's `.git`. Events
    /// name canonical paths.
    direct_paths: BTreeSet<Utf8PathBuf>,
    config: ConfigModifiedTimes,
    /// For a discovery source, its repository's `.git/worktrees` directory and the entries last
    /// read there.
    worktrees: Option<(Utf8PathBuf, WorktreeEntries)>,
}

pub(crate) type ConfigModifiedTimes = [Option<SystemTime>; 2];

/// What worktree discovery would act on in a repository's `.git/worktrees/`: each entry, with the
/// modified times of its `gitdir` file, which Git rewrites when it moves the worktree, and its
/// `locked` file, which Git deletes once `git worktree add` has checked the worktree out. Git
/// rewrites an entry's other files, such as its index, for every command run in that worktree,
/// and FSEvents reports the entry directory itself with them. So only whether the index exists
/// counts: it completes the checkout of a worktree that `git worktree add --lock` keeps locked.
type WorktreeEntries = BTreeMap<Utf8PathBuf, ([Option<SystemTime>; 2], bool)>;

impl ProjectConfigWatcher {
    /// Watches the Projects linked in `database`. The daemon calls this before it serves, so the
    /// first command it answers finds them watched.
    pub(crate) fn start(
        paths: PvPaths,
        database: &Database,
    ) -> Result<(Arc<Self>, UnboundedReceiver<WatchMessage>)> {
        let (messages, receiver) = unbounded_channel();
        let watcher = Arc::new(Self {
            paths,
            state: Mutex::new(WatchState {
                watcher: None,
                messages,
                watched: BTreeMap::new(),
                projects: BTreeMap::new(),
            }),
        });
        watcher.watch(database.project_config_watches()?);
        // Startup reconciliation discovers the worktrees that exist now.
        watcher.scopes([WatchMessage::Restarted]);

        Ok((watcher, receiver))
    }

    /// Re-reads the linked Projects from `pv.db` and follows them. The job queue calls this when
    /// it admits a job, after the command that asked for it committed its change, and when a job
    /// ends, after worktree discovery linked, moved, or unlinked Projects.
    pub(crate) fn reload(&self) {
        match load_project_config_watches(&self.paths) {
            Ok(Some(projects)) => self.watch(projects),
            Ok(None) => {}
            Err(error) => {
                structured_log::file_watch_failed(
                    &self.paths,
                    self.paths.db().as_str(),
                    &error.to_string(),
                );
            }
        }
    }

    /// Requests reconciliation for what each file event changed, until the daemon stops.
    pub(crate) async fn run(
        self: Arc<Self>,
        mut messages: UnboundedReceiver<WatchMessage>,
        debouncer: Arc<ReconciliationDebouncer>,
    ) -> Result<()> {
        while let Some(message) = messages.recv().await {
            // One save is a dozen events. Checking them in one trip keeps their requests inside
            // one debounce window on a busy machine, where each trip to a blocking thread costs
            // milliseconds.
            let mut batch = vec![message];
            while let Ok(message) = messages.try_recv() {
                batch.push(message);
            }
            let watcher = self.clone();
            // Checking a config reads its modified time, which can block on a slow disk.
            let scopes = tokio::task::spawn_blocking(move || watcher.scopes(batch)).await?;
            for scope in scopes {
                debouncer.request(scope);
            }
        }

        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, WatchState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn watch(&self, projects: Vec<ProjectConfigWatch>) {
        let mut state = self.lock();
        let state = &mut *state;
        let mut watched = BTreeMap::new();
        let mut watched_projects = BTreeMap::new();

        for project in projects {
            // A new Project's times are read before its directory is watched, so the check after
            // the restart catches a save in between. A worktree Project that discovery moved keeps
            // its times for the same reason: its config may have changed while that job ran.
            let (config, previous_worktrees) = match state.projects.remove(&project.project_id) {
                Some(watched) => (watched.config, watched.worktrees),
                None => (config_modified_times(&project.project_path), None),
            };
            let mut direct_paths = BTreeSet::new();
            let mut worktrees = None;
            if let Some(directory) = existing_directory(&self.paths, &project.project_path) {
                watched.insert(directory.clone(), RecursiveMode::NonRecursive);
                for file_name in ProjectConfigFile::NAMES {
                    let config_path = directory.join(file_name);
                    // Editing the file a config links to doesn't touch the link.
                    if let Some(target) = link_target(&config_path)
                        && let Some(target_directory) = target.parent()
                    {
                        watched.insert(target_directory.to_path_buf(), RecursiveMode::NonRecursive);
                        direct_paths.insert(target);
                    }
                    direct_paths.insert(config_path);
                }
                let git = if project.discovered {
                    None
                } else {
                    repository_git_dir(&self.paths, &directory)
                };
                // inotify loses a `.git` that is moved, even away and straight back. The Project
                // directory shows one that comes back later.
                if cfg!(target_os = "linux") && !project.discovered {
                    direct_paths.insert(git.clone().unwrap_or_else(|| directory.join(".git")));
                }
                if let Some(git) = git {
                    // `.git` shows `worktrees/` appearing with the first worktree.
                    let worktrees_directory = git.join("worktrees");
                    watched.insert(git, RecursiveMode::NonRecursive);
                    if matches!(fs::path_is_directory(&worktrees_directory), Ok(true)) {
                        watched.insert(worktrees_directory.clone(), RecursiveMode::Recursive);
                    }
                    // A new source's worktrees are new to discovery too, even in a repository
                    // that another source already watches.
                    let entries = previous_worktrees
                        .filter(|(previous, _entries)| *previous == worktrees_directory)
                        .map_or_else(WorktreeEntries::new, |(_directory, entries)| entries);
                    worktrees = Some((worktrees_directory, entries));
                }
            }
            watched_projects.insert(
                project.project_id,
                WatchedProject {
                    path: project.project_path,
                    direct_paths,
                    config,
                    worktrees,
                },
            );
        }
        state.projects = watched_projects;
        if watched == state.watched {
            return;
        }

        if state.watcher.is_none() {
            let events = state.messages.clone();
            // notify calls this on its own thread, which a reload stops while it holds the watch
            // state, so it must never wait for that state.
            state.watcher = notify::recommended_watcher(move |event| {
                let _result = events.send(WatchMessage::Event(event));
            })
            .inspect_err(|error| {
                structured_log::file_watch_failed(&self.paths, "file watcher", &error.to_string());
            })
            .ok();
        }
        // The next reload tries again.
        let Some(watcher) = &mut state.watcher else {
            return;
        };

        // FSEvents restarts its stream for each change, so they're applied together.
        let mut failed = Vec::new();
        let mut changes = watcher.paths_mut();
        for (path, mode) in &state.watched {
            if watched.get(path) != Some(mode) {
                // A deleted directory may already be unwatched.
                let _result = changes.remove(path.as_std_path());
            }
        }
        for (path, mode) in &watched {
            if state.watched.get(path) != Some(mode)
                && let Err(error) = changes.add(path.as_std_path(), *mode)
            {
                structured_log::file_watch_failed(&self.paths, path.as_str(), &error.to_string());
                failed.push(path.clone());
            }
        }
        if let Err(error) = changes.commit() {
            structured_log::file_watch_failed(&self.paths, "watch list", &error.to_string());
        }
        // The next reload tries these again.
        for path in failed {
            watched.remove(&path);
        }
        state.watched = watched;
        let _result = state.messages.send(WatchMessage::Restarted);
    }

    fn scopes(
        &self,
        messages: impl IntoIterator<Item = WatchMessage>,
    ) -> BTreeSet<ReconciliationScope> {
        // Git reports many paths under the same worktree in a single batch. Read each
        // Project's config times and worktree entries at most once for the whole batch.
        let mut paths = HashSet::new();
        let mut gone = HashSet::new();
        let mut rescan = false;
        for message in messages {
            match message {
                WatchMessage::Event(Ok(event)) if !event.need_rescan() => {
                    // Reconciliation reads the config, and reading doesn't change it.
                    if !matches!(event.kind, EventKind::Access(_)) {
                        let changed = event
                            .paths
                            .into_iter()
                            .filter_map(|path| Utf8PathBuf::try_from(path).ok());
                        // FSEvents follows paths, so only inotify loses a replaced directory.
                        if cfg!(target_os = "linux")
                            && matches!(
                                event.kind,
                                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                            )
                        {
                            gone.extend(changed.clone());
                        }
                        paths.extend(changed);
                    }
                }
                message => {
                    if let WatchMessage::Event(Err(error)) = message {
                        structured_log::file_watch_failed(
                            &self.paths,
                            "file events",
                            &error.to_string(),
                        );
                    }
                    // A restart, overflow or error may have lost events. Recheck every project.
                    rescan = true;
                }
            }
        }
        let mut scopes = BTreeSet::new();
        if !rescan && paths.is_empty() {
            return scopes;
        }
        let mut state = self.lock();
        let state = &mut *state;
        // inotify follows a directory, not its path, where another directory may be by now, so
        // the next reload must watch the path again. Only the moved directory itself reports a
        // move, not the watched ones inside it.
        let is_gone = |path: &Utf8Path| path.ancestors().any(|ancestor| gone.contains(ancestor));
        for (directory, _mode) in state
            .watched
            .extract_if(.., |directory, _mode| is_gone(directory))
        {
            if let Some(watcher) = &mut state.watcher {
                // A deleted directory is already unwatched.
                let _result = watcher.unwatch(directory.as_std_path());
            }
        }
        for (project_id, project) in &mut state.projects {
            // Every direct save counts, even one the timestamp can't distinguish. So does a
            // directory that inotify lost, because the Project's job makes that reload. Any other
            // directory event can mean a move to the Trash or just a change to the directory's
            // metadata.
            let direct = project
                .direct_paths
                .iter()
                .any(|path| paths.contains(path) || is_gone(path));
            if rescan
                || direct
                || project
                    .direct_paths
                    .iter()
                    .filter_map(|file| file.parent())
                    .any(|parent| paths.contains(parent))
            {
                let config = config_modified_times(&project.path);
                if direct || config != project.config {
                    project.config = config;
                    scopes.extend(ReconciliationScope::project(project_id.clone()).ok());
                }
            }
            if let Some((directory, entries)) = &mut project.worktrees
                && (rescan
                    || paths
                        .iter()
                        .any(|path| path.starts_with(directory.as_path())))
            {
                let current = worktree_entries(directory);
                if current != *entries {
                    *entries = current;
                    scopes.insert(ReconciliationScope::System);
                }
            }
        }
        scopes
    }
}

/// Reads [`WorktreeEntries`]. Git deletes `worktrees/` with its last worktree, and an unreadable
/// directory reads as empty too; discovery reports why it can't read it.
fn worktree_entries(directory: &Utf8Path) -> WorktreeEntries {
    let Ok(entries) = fs::read_dir_paths(directory) else {
        return WorktreeEntries::new();
    };

    entries
        .into_iter()
        .map(|entry| {
            let times = [entry.join("gitdir"), entry.join("locked")]
                .map(|path| fs::modified_at(&path).ok().flatten());
            let has_index = fs::path_entry_exists(&entry.join("index")).unwrap_or(false);
            (entry, (times, has_index))
        })
        .collect()
}

fn load_project_config_watches(paths: &PvPaths) -> Result<Option<Vec<ProjectConfigWatch>>> {
    let Some(database) = Database::open_read_only(paths)? else {
        return Ok(None);
    };

    Ok(Some(database.project_config_watches()?))
}

/// The canonical directory at `path`. A missing Project is already reported as missing, and is
/// watched again on the first reload after it's back.
fn existing_directory(paths: &PvPaths, path: &Utf8Path) -> Option<Utf8PathBuf> {
    let directory = match fs::canonicalize(path) {
        Ok(directory) => directory,
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return None;
        }
        Err(error) => {
            structured_log::file_watch_failed(paths, path.as_str(), &error.to_string());
            return None;
        }
    };

    matches!(fs::path_is_directory(&directory), Ok(true)).then_some(directory)
}

/// The `.git` directory of the main checkout holding `directory`, which makes a Project linked
/// there a discovery source.
fn repository_git_dir(paths: &PvPaths, directory: &Utf8Path) -> Option<Utf8PathBuf> {
    match crate::worktrees::main_checkout(directory) {
        Ok(main_checkout) => main_checkout.map(|(main_checkout, _path)| main_checkout.join(".git")),
        Err(error) => {
            structured_log::file_watch_failed(paths, directory.as_str(), &error.to_string());
            None
        }
    }
}

/// The canonical file `config_path` links to, or `None` when it isn't a link. A link whose target
/// is gone still names the file, so recreating it is an event in a watched directory.
fn link_target(config_path: &Utf8Path) -> Option<Utf8PathBuf> {
    match fs::canonicalize(config_path) {
        Ok(target) => (target != config_path).then_some(target),
        Err(_error) => {
            let target = config_path.parent()?.join(fs::read_link(config_path).ok()?);
            Some(
                fs::canonicalize(target.parent()?)
                    .ok()?
                    .join(target.file_name()?),
            )
        }
    }
}

/// An unreadable config counts as missing; reconciliation reports why it can't be read.
pub(crate) fn config_modified_times(project_path: &Utf8Path) -> ConfigModifiedTimes {
    ProjectConfigFile::NAMES.map(|name| fs::modified_at(&project_path.join(name)).ok().flatten())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result, anyhow};
    use camino::{Utf8Path, Utf8PathBuf};
    use camino_tempfile::{Utf8TempDir, tempdir};
    use notify::Event;
    use notify::event::{AccessKind, EventKind, Flag};
    use platform::clock::real;
    use pv_fake::file_events::wait_for_file_events_before_now;
    #[cfg(target_os = "linux")]
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    use state::testing::{execute, project_input};
    use state::{Database, PvPaths};
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::task::JoinHandle;

    use super::{ProjectConfigWatcher, WatchMessage};
    use crate::reconciliation::{ReconciliationDebouncer, ReconciliationScope};

    /// Long enough for FSEvents to deliver an event on a busy CI runner.
    const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
    /// How long nothing must arrive to show that a change requested no reconciliation.
    const QUIET_PERIOD: Duration = Duration::from_millis(500);

    struct Fixture {
        _tempdir: Utf8TempDir,
        root: Utf8PathBuf,
        paths: PvPaths,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let tempdir = tempdir()?;
            // macOS temporary directories sit behind a symlink.
            let root = state::fs::canonicalize(tempdir.path())?;
            let paths = PvPaths::for_home(root.join("home"));

            Ok(Self {
                _tempdir: tempdir,
                root,
                paths,
            })
        }

        /// Links a Project at `name` and returns its directory and reconciliation scope.
        fn link(&self, name: &str) -> Result<(Utf8PathBuf, String)> {
            let path = self.root.join(name);
            let project = Database::open(&self.paths)?
                .link_project(project_input(
                    &path,
                    &format!("{}.test", name.replace('/', "-")),
                    None,
                ))?
                .project;

            Ok((path, format!("project:{}", project.id)))
        }

        fn watch(&self) -> Result<(Arc<ProjectConfigWatcher>, UnboundedReceiver<WatchMessage>)> {
            Ok(ProjectConfigWatcher::start(
                self.paths.clone(),
                &Database::open(&self.paths)?,
            )?)
        }

        /// Watches the linked Projects and records the scopes the watcher requests. Returns once
        /// the check after startup has run without requesting anything, so a test's change can
        /// only reach the watcher as an event.
        async fn run(&self) -> Result<RunningWatcher> {
            wait_for_file_events_before_now().await?;
            let mut running = RunningWatcher::new(self.watch()?);
            let startup = running.settle().await;
            if !startup.is_empty() {
                return Err(anyhow!("startup requested {startup:?}"));
            }

            Ok(running)
        }
    }

    struct RunningWatcher {
        watcher: Arc<ProjectConfigWatcher>,
        scopes: UnboundedReceiver<ReconciliationScope>,
        task: JoinHandle<crate::Result<()>>,
    }

    impl RunningWatcher {
        fn new(
            (watcher, messages): (Arc<ProjectConfigWatcher>, UnboundedReceiver<WatchMessage>),
        ) -> Self {
            let (debouncer, scopes) = ReconciliationDebouncer::channel();
            let task = tokio::spawn(watcher.clone().run(messages, debouncer));

            Self {
                watcher,
                scopes,
                task,
            }
        }

        async fn next_scope(&mut self) -> Result<String> {
            real::timeout(EVENT_TIMEOUT, self.scopes.recv())
                .await?
                .map(|scope| scope.to_string())
                .context("watcher scope recorder closed")
        }

        /// The distinct scopes requested, in the order they first arrive, waiting up to
        /// [`EVENT_TIMEOUT`] for the first one and then until nothing arrives for
        /// [`QUIET_PERIOD`].
        ///
        /// FSEvents can deliver the last events of one save after the debounce window closes, so
        /// a save may request its scope twice.
        async fn requested(&mut self) -> Result<Vec<String>> {
            let mut scopes = vec![self.next_scope().await?];
            for scope in self.settle().await {
                if !scopes.contains(&scope) {
                    scopes.push(scope);
                }
            }

            Ok(scopes)
        }

        /// The scopes requested until nothing arrives for [`QUIET_PERIOD`].
        async fn settle(&mut self) -> Vec<String> {
            let mut scopes = Vec::new();
            while let Ok(Some(scope)) = real::timeout(QUIET_PERIOD, self.scopes.recv()).await {
                scopes.push(scope.to_string());
            }

            scopes
        }

        /// Reloads for the jobs requested, as the job queue does, until none is.
        async fn run_jobs(&mut self) {
            while !self.settle().await.is_empty() {
                self.watcher.reload();
            }
        }
    }

    impl Drop for RunningWatcher {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn write(path: &Utf8Path, content: &str) -> Result<()> {
        Ok(state::fs::write_sensitive_file(path, content)?)
    }

    type ConfigChange = fn(&Utf8Path) -> Result<()>;

    #[tokio::test]
    async fn watcher_enqueues_a_config_that_appears_conflicts_or_is_edited_in_place() -> Result<()>
    {
        let rows: [(&str, Option<&str>, ConfigChange); 4] = [
            ("preferred config appears", None, |project| {
                write(&project.join("pv.yml"), "php: '8.4'\n")
            }),
            ("alternate config appears", None, |project| {
                write(&project.join("pv.yaml"), "php: '8.4'\n")
            }),
            ("config conflict appears", Some("php: '8.3'\n"), |project| {
                write(&project.join("pv.yaml"), "php: '8.4'\n")
            }),
            ("config edited in place", Some("php: '8.3'\n"), |project| {
                Ok(
                    state::fs::open_private_append_file(&project.join("pv.yml"))?
                        .write_all(b"serve: true\n")?,
                )
            }),
        ];

        for (name, existing_config, change) in rows {
            let fixture = Fixture::new()?;
            let (project_path, scope) = fixture.link("project")?;
            match existing_config {
                Some(config) => write(&project_path.join("pv.yml"), config)?,
                None => state::fs::ensure_user_dir(&project_path)?,
            }
            let mut watcher = fixture.run().await?;

            change(&project_path)?;

            assert_eq!(watcher.next_scope().await?, scope, "{name}");
        }

        Ok(())
    }

    #[tokio::test]
    async fn watcher_enqueues_an_edit_to_the_file_a_config_links_to() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, scope) = fixture.link("project")?;
        let target = project_path.join("config/project.yml");
        write(&target, "php: '8.3'\n")?;
        state::fs::symlink_file(&target, &project_path.join("pv.yml"))?;
        let mut watcher = fixture.run().await?;

        write(&target, "php: '8.4'\n")?;

        assert_eq!(watcher.requested().await?, vec![scope]);

        Ok(())
    }

    #[tokio::test]
    async fn watcher_enqueues_a_linked_config_recreated_after_a_reload() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, scope) = fixture.link("project")?;
        let target = project_path.join("config/project.yml");
        write(&target, "php: '8.3'\n")?;
        state::fs::symlink_file(&target, &project_path.join("pv.yml"))?;
        let mut watcher = fixture.run().await?;

        state::fs::remove_file(&target)?;
        assert_eq!(watcher.requested().await?, vec![scope.clone()]);
        // The reconciliation's jobs re-read the watch list while the link dangles.
        watcher.watcher.reload();
        assert_eq!(watcher.settle().await, Vec::<String>::new());
        write(&target, "php: '8.4'\n")?;

        assert_eq!(watcher.requested().await?, vec![scope]);

        Ok(())
    }

    #[tokio::test]
    async fn watcher_enqueues_a_project_directory_moved_away() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, scope) = fixture.link("project")?;
        write(&project_path.join("pv.yml"), "php: '8.4'\n")?;
        let mut watcher = fixture.run().await?;

        // Moving a directory, or putting it in the Trash, reports only the directory.
        state::fs::rename(&project_path, &fixture.root.join("moved"))?;

        assert_eq!(watcher.requested().await?, vec![scope]);

        Ok(())
    }

    #[tokio::test]
    async fn reload_follows_a_project_directory_that_was_replaced() -> Result<()> {
        let rows: [(&str, ConfigChange); 2] = [
            ("another directory moved into place", |project| {
                let replacement = project.with_file_name("replacement");
                write(&replacement.join("pv.yml"), "php: '8.4'\n")?;
                state::fs::ensure_user_dir(&replacement.join(".git"))?;
                state::fs::rename(project, &project.with_file_name("previous"))?;
                Ok(state::fs::rename(&replacement, project)?)
            }),
            ("deleted and cloned again", |project| {
                state::fs::delete_dir_all(project)?;
                state::fs::ensure_user_dir(&project.join(".git"))?;
                write(&project.join("pv.yml"), "php: '8.4'\n")
            }),
        ];

        for (name, replace) in rows {
            let fixture = Fixture::new()?;
            let (project_path, scope) = fixture.link("project")?;
            write(&project_path.join("pv.yml"), "php: '8.3'\n")?;
            state::fs::ensure_user_dir(&project_path.join(".git"))?;
            let mut watcher = fixture.run().await?;

            replace(&project_path)?;
            assert_eq!(watcher.requested().await?, vec![scope.clone()], "{name}");
            // The reconciliation's jobs re-read the watch list. The check after it changed may
            // find the new config as well.
            watcher.watcher.reload();
            watcher.settle().await;
            // The directory that was moved away is no longer the Project's.
            write(&fixture.root.join("previous/pv.yml"), "php: '8.5'\n")?;
            assert_eq!(watcher.settle().await, Vec::<String>::new(), "{name}");
            write(&project_path.join("pv.yml"), "php: '8.5'\n")?;
            assert_eq!(watcher.requested().await?, vec![scope], "{name}");
            write(
                &project_path.join(".git/worktrees/feature/gitdir"),
                "/elsewhere/feature/.git\n",
            )?;

            assert_eq!(
                watcher.requested().await?,
                vec!["system".to_string()],
                "{name}"
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn reload_keeps_config_times_when_a_project_moves() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, scope) = fixture.link("feature")?;
        write(&project_path.join("pv.yml"), "php: '8.3'\n")?;
        let moved_path = fixture.root.join("moved/feature");
        write(&moved_path.join("pv.yml"), "php: '8.3'\n")?;
        let (watcher, _messages) = fixture.watch()?;

        // Discovery follows `git worktree move`, and the config changes before its job ends.
        let mut database = Database::open(&fixture.paths)?;
        execute(
            &mut database,
            "UPDATE projects SET path = ?1 WHERE id = ?2",
            rusqlite::params![moved_path.as_str(), scope.trim_start_matches("project:")],
        )?;
        write(&moved_path.join("pv.yml"), "php: '8.4'\n")?;
        watcher.reload();
        let scopes = watcher
            .scopes([WatchMessage::Restarted])
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        assert_eq!(scopes, vec![scope]);

        Ok(())
    }

    #[tokio::test]
    async fn atomic_save_enqueues_its_project_and_ignores_other_files() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, scope) = fixture.link("project")?;
        write(&project_path.join("pv.yml"), "php: '8.3'\n")?;
        let mut watcher = fixture.run().await?;

        write(&project_path.join(".env"), "APP_NAME=unwatched\n")?;
        assert_eq!(watcher.settle().await, Vec::<String>::new());
        // Editors save through a temporary file renamed over the config.
        write(&project_path.join(".pv.yml.swp"), "php: '8.4'\n")?;
        state::fs::rename(
            &project_path.join(".pv.yml.swp"),
            &project_path.join("pv.yml"),
        )?;

        assert_eq!(watcher.requested().await?, vec![scope]);

        Ok(())
    }

    #[tokio::test]
    async fn reload_follows_linked_and_unlinked_projects() -> Result<()> {
        let fixture = Fixture::new()?;
        let mut watcher = fixture.run().await?;
        let (project_path, scope) = fixture.link("project")?;
        state::fs::ensure_user_dir(&project_path)?;

        watcher.watcher.reload();
        write(&project_path.join("pv.yml"), "php: '8.4'\n")?;
        assert_eq!(watcher.requested().await?, vec![scope.clone()]);

        let project_id = scope.trim_start_matches("project:");
        Database::open(&fixture.paths)?.unlink_project(project_id)?;
        watcher.watcher.reload();
        write(&project_path.join("pv.yml"), "php: '8.3'\n")?;

        assert_eq!(watcher.settle().await, Vec::<String>::new());

        Ok(())
    }

    #[tokio::test]
    async fn reload_watches_a_project_directory_that_appeared() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, scope) = fixture.link("project")?;
        let mut watcher = fixture.run().await?;

        write(&project_path.join("pv.yml"), "php: '8.4'\n")?;
        assert_eq!(watcher.settle().await, Vec::<String>::new());
        // The check after the watch list restarts finds the config written before.
        watcher.watcher.reload();
        assert_eq!(watcher.next_scope().await?, scope);
        write(&project_path.join("pv.yml"), "php: '8.3'\n")?;

        assert_eq!(watcher.requested().await?, vec![scope]);

        Ok(())
    }

    #[tokio::test]
    async fn rescan_requests_changed_configs_and_worktree_discovery() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, scope) = fixture.link("repo")?;
        state::fs::ensure_user_dir(&project_path.join(".git"))?;
        let (watcher, _messages) = fixture.watch()?;
        let rescan =
            || WatchMessage::Event(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)));

        write(&project_path.join("pv.yml"), "php: '8.4'\n")?;
        write(
            &project_path.join(".git/worktrees/feature/gitdir"),
            "/elsewhere/feature/.git\n",
        )?;
        let changed = watcher
            .scopes([rescan()])
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let unchanged = watcher
            .scopes([WatchMessage::Restarted])
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        assert_eq!(changed, vec!["system".to_string(), scope.clone()]);
        assert_eq!(unchanged, Vec::<String>::new());

        // A direct save in the same batch still counts when the timestamp hasn't changed.
        let save =
            Event::new(EventKind::Any).add_path(project_path.join("pv.yml").into_std_path_buf());
        let saved = watcher
            .scopes([rescan(), WatchMessage::Event(Ok(save))])
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(saved, vec![scope]);

        Ok(())
    }

    #[tokio::test]
    async fn reading_a_config_requests_nothing() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, _scope) = fixture.link("project")?;
        write(&project_path.join("pv.yml"), "php: '8.4'\n")?;
        let (watcher, _messages) = fixture.watch()?;
        // inotify reports opening a file, and reconciliation opens the config to read it.
        let open = Event::new(EventKind::Access(AccessKind::Any))
            .add_path(project_path.join("pv.yml").into_std_path_buf());

        assert!(watcher.scopes([WatchMessage::Event(Ok(open))]).is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn worktree_entry_changes_request_system_reconciliation() -> Result<()> {
        let fixture = Fixture::new()?;
        let (main_checkout, _scope) = fixture.link("repo")?;
        let git = main_checkout.join(".git");
        state::fs::ensure_user_dir(&git)?;
        let mut watcher = fixture.run().await?;
        let entry = git.join("worktrees/feature");
        let system = vec!["system".to_string()];

        // The first worktree creates `.git/worktrees/`, which the system job's reload watches.
        write(&entry.join("gitdir"), "/elsewhere/feature/.git\n")?;
        write(&entry.join("locked"), "initializing\n")?;
        assert_eq!(watcher.requested().await?, system);
        watcher.watcher.reload();
        assert_eq!(watcher.settle().await, Vec::<String>::new());
        // The checkout is complete, even if `--lock` keeps the entry locked.
        write(&entry.join("index"), "index\n")?;
        assert_eq!(watcher.requested().await?, system);
        // Every Git command run in the worktree rewrites its index.
        write(&entry.join("index"), "rewritten\n")?;
        assert_eq!(watcher.settle().await, Vec::<String>::new());
        // `git worktree add` without `--lock`, or `git worktree unlock`.
        state::fs::remove_file(&entry.join("locked"))?;
        assert_eq!(watcher.requested().await?, system);
        // `git worktree move`.
        write(&entry.join("gitdir"), "/moved/feature/.git\n")?;
        assert_eq!(watcher.requested().await?, system);
        // `git worktree remove`.
        state::fs::delete_dir_all(&entry)?;

        assert_eq!(watcher.requested().await?, system);

        Ok(())
    }

    #[tokio::test]
    async fn reload_follows_git_directories_that_were_moved_or_recreated() -> Result<()> {
        // Where the Project is linked, and whether a job runs while its `.git` is away.
        for (project, away_for_a_job) in [("repo", true), ("repo/apps/api", false)] {
            let fixture = Fixture::new()?;
            let (project_path, _scope) = fixture.link(project)?;
            state::fs::ensure_user_dir(&project_path)?;
            let git = fixture.root.join("repo/.git");
            let worktrees = git.join("worktrees");
            write(&worktrees.join("first/gitdir"), "/elsewhere/a/.git\n")?;
            let mut watcher = fixture.run().await?;
            let system = vec!["system".to_string()];

            let away = fixture.root.join("repo/.git.bak");
            state::fs::rename(&git, &away)?;
            if away_for_a_job {
                watcher.run_jobs().await;
            }
            state::fs::rename(&away, &git)?;
            watcher.run_jobs().await;
            // Git deletes `worktrees/` with the last worktree and creates it with the next one.
            state::fs::delete_dir_all(&worktrees)?;
            write(&worktrees.join("second/gitdir"), "/elsewhere/b/.git\n")?;
            assert_eq!(watcher.requested().await?, system, "{project}");
            watcher.watcher.reload();
            watcher.settle().await;
            write(&worktrees.join("third/gitdir"), "/elsewhere/c/.git\n")?;

            assert_eq!(watcher.requested().await?, system, "{project}");
        }

        Ok(())
    }

    /// Without a free file descriptor Linux refuses another watcher with the same error as when
    /// the user's programs hold too many of them.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reload_starts_watching_once_linux_allows_another_watcher() -> Result<()> {
        let fixture = Fixture::new()?;
        let (project_path, scope) = fixture.link("project")?;
        state::fs::ensure_user_dir(&project_path)?;
        let database = Database::open(&fixture.paths)?;
        let limit = getrlimit(Resource::Nofile);
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(0),
                ..limit
            },
        )?;
        let started = ProjectConfigWatcher::start(fixture.paths.clone(), &database);
        setrlimit(Resource::Nofile, limit)?;
        let mut watcher = RunningWatcher::new(started?);

        write(&project_path.join("pv.yml"), "php: '8.4'\n")?;
        assert_eq!(watcher.settle().await, Vec::<String>::new());
        watcher.watcher.reload();
        assert_eq!(watcher.requested().await?, vec![scope.clone()]);
        write(&project_path.join("pv.yml"), "php: '8.3'\n")?;

        assert_eq!(watcher.requested().await?, vec![scope]);

        Ok(())
    }

    #[tokio::test]
    async fn reload_requests_discovery_for_newly_linked_sources_with_worktrees() -> Result<()> {
        let fixture = Fixture::new()?;
        let worktree_entry = ".git/worktrees/feature/gitdir";
        let (startup_source, _scope) = fixture.link("startup")?;
        write(&startup_source.join(worktree_entry), "/elsewhere/a/.git\n")?;
        // Startup reconciliation discovers the worktrees that already exist, so `run` finds no
        // request.
        let mut watcher = fixture.run().await?;

        let (linked_source, _scope) = fixture.link("linked")?;
        write(&linked_source.join(worktree_entry), "/elsewhere/b/.git\n")?;
        watcher.watcher.reload();
        assert_eq!(watcher.requested().await?, vec!["system".to_string()]);
        // A second source in a repository another source already watches, such as another app
        // in a monorepo.
        let (second_source, _scope) = fixture.link("startup/apps/api")?;
        state::fs::ensure_user_dir(&second_source)?;
        watcher.watcher.reload();

        assert_eq!(watcher.requested().await?, vec!["system".to_string()]);

        Ok(())
    }
}
