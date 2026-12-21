use std::io;
use std::os::fd::OwnedFd;
use std::time::UNIX_EPOCH;

use camino::{Utf8Path, Utf8PathBuf};
use platform::{BootSessionId, ProcessStartIdentity, clock};
use protocol::{ProfileMetrics, ProfileStatus, WebProfile};
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use state::{ProjectRecord, PvPaths, fs};

use super::{Result, error};
use crate::structured_log;

/// Retire whole recordings so a numbered collection never silently loses a request.
const STORAGE_BYTES: u64 = 256 * 1024 * 1024;
const MANIFEST: &str = "recording.json";
const PROGRESS: &str = "status.json";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Recording {
    pub id: String,
    pub project_id: String,
    pub host: String,
    pub started_at_ms: u64,
    pub(super) source: Source,
    pub(super) process: Process,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) enum Source {
    Web {
        worker: String,
        settings: WebProfile,
    },
    Command {
        metrics: ProfileMetrics,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Process {
    pid: u32,
    boot: BootSessionId,
    start: ProcessStartIdentity,
}

impl Process {
    fn identify(pid: u32) -> Result<Self> {
        Ok(Self {
            pid,
            boot: platform::current_boot_session_id()?,
            start: platform::inspect_process_start_identity(pid)?
                .ok_or_else(|| error("PHP process exited before recording could start"))?,
        })
    }

    pub(super) fn running(&self) -> Result<bool> {
        Ok(
            platform::inspect_process_start_identity(self.pid)? == Some(self.start)
                && platform::current_boot_session_id()? == self.boot
                && !platform::process_is_zombie(self.pid)?,
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Progress {
    #[serde(flatten)]
    pub status: ProfileStatus,
    pub completed_at_ms: Option<u64>,
    pub interrupted: bool,
}

#[derive(Default)]
pub(super) struct Traces {
    pub highest: u32,
    pub writing: bool,
}

impl Progress {
    pub fn complete(&self) -> bool {
        self.completed_at_ms.is_some()
    }

    pub(super) fn drained(&self) -> bool {
        !self.status.active && self.status.pending == 0
    }

    pub(super) fn finish(&mut self) -> Result<()> {
        self.completed_at_ms = Some(timestamp_ms()?);
        Ok(())
    }

    pub(super) fn new(status: ProfileStatus) -> Self {
        Self {
            status,
            completed_at_ms: None,
            interrupted: false,
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn root(paths: &PvPaths) -> Result<Utf8PathBuf> {
    let root = paths.profiles();
    if fs::path_entry_exists(&root)? && !fs::path_is_directory(&root)? {
        return Err(error("profile storage must be a private directory"));
    }
    Ok(root)
}

fn timestamp_ms() -> Result<u64> {
    let elapsed = clock::system_time()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    Ok(u64::try_from(elapsed.as_millis()).map_err(io::Error::other)?)
}

impl Recording {
    pub(super) fn new(project: ProjectRecord, source: Source, pid: u32) -> Result<Self> {
        Ok(Self {
            id: crate::random_hex().map_err(io::Error::other)?,
            started_at_ms: timestamp_ms()?,
            process: Process::identify(pid)?,
            host: project.hostname_or_default(),
            project_id: project.id,
            source,
        })
    }

    pub(super) fn initial_status(&self) -> ProfileStatus {
        let command = u32::from(self.web().is_none());
        ProfileStatus {
            id: self.id.clone(),
            active: true,
            admitted: command,
            pending: command,
        }
    }

    pub fn web(&self) -> Option<&WebProfile> {
        match &self.source {
            Source::Web { settings, .. } => Some(settings),
            Source::Command { .. } => None,
        }
    }

    pub fn metrics(&self) -> ProfileMetrics {
        match &self.source {
            Source::Web { settings, .. } => settings.metrics,
            Source::Command { metrics, .. } => *metrics,
        }
    }

    pub fn directory(&self, paths: &PvPaths) -> Utf8PathBuf {
        paths.profiles().join(&self.id)
    }

    pub(super) fn create(&self, paths: &PvPaths, progress: &Progress) -> Result<()> {
        let directory = self.directory(paths);
        fs::ensure_user_dir(&root(paths)?)?;
        if fs::path_entry_exists(&directory)? {
            return Err(error("recording identifier already exists"));
        }
        fs::ensure_user_dir(&directory)?;
        self.save(paths, progress)?;
        fs::write_sensitive_file(&directory.join(MANIFEST), &serde_json::to_string(self)?)?;
        Ok(())
    }

    pub(super) fn save(&self, paths: &PvPaths, progress: &Progress) -> Result<()> {
        let path = self.directory(paths).join(PROGRESS);
        fs::write_sensitive_file(&path, &serde_json::to_string(progress)?)?;
        Ok(())
    }

    pub(super) fn valid_status(&self, status: &ProfileStatus) -> bool {
        status.id == self.id && status.pending <= status.admitted
    }

    pub fn progress(&self, paths: &PvPaths) -> Result<Progress> {
        let path = self.directory(paths).join(PROGRESS);
        if !fs::path_is_file(&path)? {
            return Err(error("missing recording status"));
        }
        let progress: Progress = serde_json::from_str(&fs::read_to_string(&path)?)?;
        if !self.valid_status(&progress.status) || (progress.complete() && !progress.drained()) {
            return Err(error("invalid recording status"));
        }
        Ok(progress)
    }

    // A crash or a failed status write releases the directory lock. A waiting
    // CLI can detect that without heartbeats or querying the daemon.
    pub(super) fn track(&self, paths: &PvPaths) -> Result<Option<OwnedFd>> {
        lock(
            &self.directory(paths),
            FlockOperation::NonBlockingLockExclusive,
        )
    }

    pub fn tracking(&self, paths: &PvPaths) -> Result<bool> {
        Ok(self.track(paths)?.is_none())
    }

    /// Keep an inspector's entire recording available, including sibling traces.
    pub fn inspect(&self, paths: &PvPaths) -> Result<OwnedFd> {
        lock(
            &self.directory(paths).join(MANIFEST),
            FlockOperation::NonBlockingLockShared,
        )?
        .ok_or_else(|| error("recording is no longer available"))
    }

    fn report_index(&self, name: &str) -> Option<u32> {
        let suffix = name.strip_prefix("spx-full-")?;
        if self.web().is_none() {
            return Some(1);
        }
        let index = suffix.parse::<u32>().ok()?;
        (index > 0 && index.to_string() == suffix).then_some(index)
    }

    pub fn reports(&self, paths: &PvPaths) -> Result<Vec<(u32, Utf8PathBuf)>> {
        // SPX publishes JSON by rename only after closing the gzip trailer.
        let mut reports = Vec::new();
        for path in fs::read_dir_paths(&self.directory(paths))? {
            let marker = path.extension() == Some("error");
            if (marker || path.extension() == Some("json"))
                && let Some(index) = path.file_stem().and_then(|name| self.report_index(name))
                && fs::path_is_file(&path)?
                && (marker || fs::path_is_file(&path.with_extension("txt.gz"))?)
            {
                reports.push((index, path));
            }
        }
        reports.sort_unstable();
        reports.dedup_by_key(|(index, _)| *index);
        Ok(reports)
    }

    // An HTTP response can finish before PHP shuts down. SPX holds this
    // advisory lock through gzip close and metadata publication.
    pub(super) fn traces(&self, paths: &PvPaths) -> Result<Traces> {
        let mut traces = Traces::default();
        for path in fs::read_dir_paths(&self.directory(paths))? {
            if let Some(name) = path
                .file_name()
                .and_then(|name| name.strip_suffix(".txt.gz"))
                && let Some(index) = self.report_index(name)
                && fs::path_is_file(&path)?
            {
                traces.highest = traces.highest.max(index);
                traces.writing |= lock(&path, FlockOperation::NonBlockingLockShared)?.is_none();
            }
        }
        Ok(traces)
    }
}

fn lock(path: &Utf8Path, mode: FlockOperation) -> Result<Option<OwnedFd>> {
    let Some(file) = fs::open_read_file(path)? else {
        return Ok(None);
    };
    match flock(&file, mode) {
        Ok(()) => Ok(Some(file.into())),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

fn read(directory: &Utf8Path) -> Result<Option<Recording>> {
    let Some(id) = directory.file_name().filter(|id| valid_id(id)) else {
        return Ok(None);
    };
    let path = directory.join(MANIFEST);
    if !fs::path_is_directory(directory)? || !fs::path_is_file(&path)? {
        return Ok(None);
    }
    let Some(data) = fs::read_optional_to_string(&path)? else {
        return Ok(None);
    };
    match serde_json::from_str::<Recording>(&data) {
        Ok(session) if session.id == id => Ok(Some(session)),
        _ => Err(error(format!("invalid manifest for recording {id}"))),
    }
}

pub fn find(paths: &PvPaths, project_id: &str, id: &str) -> Result<Recording> {
    if valid_id(id)
        && let Some(session) = read(&root(paths)?.join(id))?
        && session.project_id == project_id
    {
        return Ok(session);
    }
    Err(error(
        "recording not found in this Project. Run `pv profile:show` to list recordings",
    ))
}

pub fn history(paths: &PvPaths, project: &str) -> Result<Vec<Recording>> {
    Ok(recordings(paths)?
        .into_iter()
        .filter(|recording| recording.project_id == project)
        .collect())
}

pub(super) fn recordings(paths: &PvPaths) -> Result<Vec<Recording>> {
    let mut sessions = Vec::new();
    for directory in fs::read_dir_paths(&root(paths)?)? {
        match read(&directory) {
            Ok(Some(session)) => sessions.push(session),
            Ok(None) => {}
            Err(failure) => structured_log::profile_tracking_failed(
                paths,
                directory.file_name().unwrap_or_default(),
                &failure.to_string(),
            ),
        }
    }
    sessions.sort_unstable_by_key(|session| std::cmp::Reverse(session.started_at_ms));
    Ok(sessions)
}

pub(super) fn prune(paths: &PvPaths) -> Result<()> {
    prune_to(paths, STORAGE_BYTES)
}

fn prune_to(paths: &PvPaths, budget: u64) -> Result<()> {
    // This runs on the blocking pool. Wait for an earlier sweep because it
    // may have enumerated the directory before this recording finished.
    let Some(_sweep) = lock(&root(paths)?, FlockOperation::LockExclusive)? else {
        return Ok(());
    };
    let mut total = 0;
    let mut completed = Vec::new();
    for session in recordings(paths)? {
        let progress = match session.progress(paths) {
            Ok(progress) => progress,
            Err(error) => {
                structured_log::profile_tracking_failed(paths, &session.id, &error.to_string());
                continue;
            }
        };
        let Some(finished) = progress.completed_at_ms else {
            continue;
        };
        let directory = session.directory(paths);
        let mut size = 0;
        for path in fs::read_dir_paths(&directory)? {
            size += pv_fs::symlink_metadata(&path)?.len();
        }
        total += size;
        completed.push((finished, session, size));
    }
    completed.sort_by_key(|(finished, _, _)| std::cmp::Reverse(*finished));
    // Protect every result tied for the latest completion. A large run can
    // be reconsidered when the next recording completes.
    let newest = completed.first().map(|(finished, _, _)| *finished);
    for (finished, session, size) in completed.into_iter().rev() {
        if total <= budget || Some(finished) == newest {
            break;
        }
        let directory = session.directory(paths);
        if let Some(_guard) = lock(
            &directory.join(MANIFEST),
            FlockOperation::NonBlockingLockExclusive,
        )? && !session.traces(paths)?.writing
        {
            fs::remove_dir_all_if_exists(&directory)?;
            total -= size;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use camino_tempfile::tempdir;

    use super::*;

    #[test]
    fn eviction_retires_whole_recordings_without_disturbing_readers_or_writers()
    -> anyhow::Result<()> {
        let home = tempdir()?;
        let paths = PvPaths::for_home(home.path());
        let record = |number: u64, active: bool| -> Result<Recording> {
            let recording = Recording {
                id: format!("{number:032x}"),
                project_id: "shop".into(),
                host: "shop.test".into(),
                started_at_ms: if number == 5 { 0 } else { number },
                process: Process::identify(std::process::id())?,
                source: Source::Web {
                    worker: "8.5".into(),
                    settings: WebProfile::default(),
                },
            };
            let mut progress = Progress::new(ProfileStatus {
                id: recording.id.clone(),
                active,
                admitted: 1,
                pending: u32::from(active),
            });
            progress.completed_at_ms = (!active).then_some(number.min(5));
            recording.create(&paths, &progress)?;
            fs::write_sensitive_file(
                &recording.directory(&paths).join("spx-full-1.txt.gz"),
                "trace",
            )?;
            Ok(recording)
        };
        let active = record(1, true)?;
        let reading = record(2, false)?;
        let writing = record(3, false)?;
        let oldest_available = record(4, false)?;
        let newest = record(5, false)?;
        let tied = record(6, false)?;
        let reader = reading.inspect(&paths)?;
        let writer = lock(
            &writing.directory(&paths).join("spx-full-1.txt.gz"),
            FlockOperation::NonBlockingLockExclusive,
        )?
        .unwrap();
        let unrelated = paths.profiles().join("keep");
        fs::write_sensitive_file(&unrelated, "untouched")?;

        prune_to(&paths, 1)?;
        assert!(!fs::path_entry_exists(&oldest_available.directory(&paths))?);
        for recording in [&active, &reading, &writing, &newest] {
            assert!(fs::path_is_file(
                &recording.directory(&paths).join("spx-full-1.txt.gz")
            )?);
        }
        drop((reader, writer));
        prune_to(&paths, 1)?;
        let kept = history(&paths, "shop")?
            .into_iter()
            .map(|recording| recording.id)
            .collect::<Vec<_>>();
        assert_eq!(kept, [tied.id, active.id, newest.id]);
        assert_eq!(fs::read_to_string(&unrelated)?, "untouched");
        Ok(())
    }

    #[test]
    fn never_scan_or_prune_through_a_symlinked_profile_root() -> anyhow::Result<()> {
        let home = tempdir()?;
        let paths = PvPaths::for_home(home.path());
        let elsewhere = tempdir()?;
        fs::ensure_user_dir(paths.root())?;
        fs::symlink_file(elsewhere.path(), &paths.profiles())?;
        assert!(prune_to(&paths, 1).is_err());
        assert!(history(&paths, "shop").is_err());
        Ok(())
    }
}
