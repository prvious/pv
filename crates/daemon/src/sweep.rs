//! Removes what PV's runtimes and its interrupted work leave behind.
//!
//! The sweep ends every System reconciliation, so it also runs at every daemon start. The job
//! still holds `jobs.lock`: no install, update or Gateway configuration change is under way, and
//! the job has already started or stopped every runtime it could.

use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use config::ProjectConfigFile;
use platform::clock;
use regex_lite::Regex;
use resources::{ArtifactDownloader, PHP_OVERLAY_INI, Sha256Digest};
use state::{Database, ManagedResourceTrackRecord, PvPaths, fs};

use crate::gateway::runtime_worker_tracks;
use crate::monitor::rotation::log_stem;
use crate::project_env::{resolve_project_php_runtime, resolve_project_php_runtime_for_track};
use crate::{Result, structured_log};

/// How long a leftover stays before PV deletes it.
const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Dates an overlay from the first sweep that found it unneeded. The overlay's own age says
/// nothing about its use: a program the shim started passes the path on to its children.
const UNNEEDED_MARKER: &str = "unneeded";
/// The names PV gives only to unfinished work, so that a crash alone leaves them behind.
static INTERRUPTED_WORK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)^(?:
            # An artifact being unpacked: version, process ID and counter.
            \.installing-.+-\d+-\d+
            # An application download. A failed rollback keeps `pv-helper-rollback-*` for repair.
            | pv-(?:app|helper)-\d.*-\d+-\d+\.tmp
            # Gateway or worker configuration being replaced.
            | .+\.(?:candidate|previous)\.\d+\.\d+\.tmp
            # An atomic write by `pv_fs`: of a file, then of a symlink.
            | .+\.[0-9A-Za-z]{6}\.tmp
            | \.tmp[0-9A-Za-z]{6}\.tmp
        )$",
    )
    .expect("the pattern is constant and tested")
});

/// A failure is only logged. The next sweep tries again.
pub(crate) async fn remove_leftovers(paths: &PvPaths) {
    let sweep_paths = paths.clone();
    // An unpacked artifact can hold thousands of files.
    let sweep = tokio::task::spawn_blocking(move || {
        let paths = &sweep_paths;
        for (subject, result) in [
            ("php_overlays", remove_unneeded_php_overlays(paths)),
            ("runtime_logs", remove_retired_runtime_logs(paths)),
            ("interrupted_work", remove_interrupted_work(paths)),
        ] {
            if let Err(error) = result {
                structured_log::leftover_cleanup_failed(paths, subject, &error.to_string());
            }
        }
    });
    if let Err(error) = sweep.await {
        structured_log::leftover_cleanup_failed(paths, "sweep", &error.to_string());
    }
}

fn remove_unneeded_php_overlays(paths: &PvPaths) -> Result<()> {
    let needed = php_runtimes_with_overlays(paths)?;
    for runtime in directories(&paths.php_runtime_overlays())? {
        let runtime_is_needed = runtime.file_name().is_some_and(|key| needed.contains(key));
        for overlay in directories(&runtime)? {
            if !overlay
                .file_name()
                .is_some_and(|name| Sha256Digest::new(name).is_ok())
            {
                continue;
            }
            let marker = overlay.join(UNNEEDED_MARKER);
            if runtime_is_needed && loads_installed_modules(&overlay)? {
                fs::remove_file_if_exists(&marker)?;
            } else if !fs::path_is_file(&marker)? {
                fs::write_sensitive_file(&marker, "")?;
            } else if is_expired(&marker)? {
                fs::remove_dir_all_if_exists(&overlay)?;
            }
        }
        if !runtime_is_needed {
            pv_fs::remove_dir_if_empty(&runtime)?;
        }
    }
    Ok(())
}

/// The PHP runtimes a worker runs or a shim can select. A shim follows `pv.yml` as it stands and
/// falls back to the applied selection, so a change that no job has applied yet counts too.
fn php_runtimes_with_overlays(paths: &PvPaths) -> Result<BTreeSet<String>> {
    let database = Database::open(paths)?;
    let mut needed = runtime_worker_tracks(paths)?;
    for project in database.projects()? {
        let applied = &project.php_runtime;
        if let Some(track) = &applied.track {
            needed.insert(state::php_runtime_key(track, &applied.loaded_extensions)?);
        }
        let Ok(ProjectConfigFile { config, .. }) = ProjectConfigFile::read_from_root(&project.path)
        else {
            continue;
        };
        if config.requested_php_extensions().is_empty() {
            continue;
        }
        let selected =
            resolve_project_php_runtime(paths, &database, &project, &config, &mut BTreeSet::new());
        // The shim keeps the applied track until a job applies a new one.
        let on_applied_track = applied
            .track
            .clone()
            .map(|track| resolve_project_php_runtime_for_track(&database, &config, track));
        // A selection that fails to resolve fails in the shim as well.
        needed.extend(
            [Some(selected), on_applied_track]
                .into_iter()
                .flatten()
                .flatten()
                .map(|runtime| runtime.runtime_key),
        );
    }
    Ok(needed)
}

/// An update gives a runtime a new overlay. The old one stays usable until its artifact is pruned.
fn loads_installed_modules(overlay: &Utf8Path) -> Result<bool> {
    let directives = fs::read_optional_to_string(&overlay.join(PHP_OVERLAY_INI))?;
    Ok(directives.is_some_and(|directives| {
        directives
            .lines()
            .filter_map(|directive| directive.split_once('='))
            .all(|(_, module)| Utf8Path::new(module).exists())
    }))
}

fn remove_retired_runtime_logs(paths: &PvPaths) -> Result<()> {
    let mut database = Database::open(paths)?;
    // PV keeps a runtime's configuration and record until it has proven that the runtime stopped.
    let recorded_workers = runtime_worker_tracks(paths)?;
    let mut workers_with_logs = BTreeSet::new();
    for log in entries(&paths.logs().join("workers"))? {
        let Some(runtime_key) = log_stem(&log).and_then(|stem| stem.strip_prefix("php-")) else {
            continue;
        };
        let retired = !recorded_workers.contains(runtime_key)
            // A name that is no runtime key is not PV's to delete.
            && matches!(database.php_runtime_is_demanded(runtime_key), Ok(false));
        if !(retired && remove_if_expired(&log)?) {
            workers_with_logs.insert(runtime_key.to_owned());
        }
    }
    // `pv logs --all` finds a worker's logs through its observation, so that goes last.
    for observation in database.runtime_observed_states()? {
        if let Some(runtime_key) = observation.subject.clone().into_worker_key()
            && !workers_with_logs.contains(&runtime_key)
            && !recorded_workers.contains(&runtime_key)
            && !database.php_runtime_is_demanded(&runtime_key)?
        {
            database.delete_runtime_observation(observation.subject)?;
        }
    }

    let tracks = database.managed_resource_tracks()?;
    for directory in directories(&paths.logs().join("resources"))? {
        let Some(resource_name) = directory.file_name() else {
            continue;
        };
        for log in fs::read_dir_paths(&directory)? {
            let Some(track) = log_stem(&log) else {
                continue;
            };
            if ManagedResourceTrackRecord::find(&tracks, resource_name, track)
                .is_none_or(|record| record.usage_count == 0)
                && !fs::path_entry_exists(&paths.resource_runtime_config(resource_name, track))?
                && !fs::path_entry_exists(&paths.resource_runtime_metadata(resource_name, track))?
            {
                remove_if_expired(&log)?;
            }
        }
    }
    Ok(())
}

/// Looks only where PV alone writes. Data directories, editable settings and Caddy's certificate
/// storage are left out.
fn remove_interrupted_work(paths: &PvPaths) -> Result<()> {
    for tree in [paths.bin(), paths.run(), paths.config()] {
        remove_interrupted_work_in(tree, true)?;
    }
    for directory in directories(paths.certificates())? {
        if directory.file_name() == Some("projects") {
            remove_interrupted_work_in(&directory, true)?;
        }
    }
    for directory in [paths.root(), paths.certificates(), paths.downloads()] {
        remove_interrupted_work_in(directory, false)?;
    }
    // An interrupted install leaves its archive cached until the next download.
    ArtifactDownloader::new(paths.downloads()).remove_stale_downloads();
    for resource in directories(paths.resources())? {
        for track in directories(&resource)? {
            remove_interrupted_work_in(&track, false)?;
        }
    }
    Ok(())
}

fn remove_interrupted_work_in(directory: &Utf8Path, descend: bool) -> Result<()> {
    // A symlink is not a directory here, so nothing outside PV's own is reached.
    if !fs::path_is_directory(directory)? {
        return Ok(());
    }
    for path in fs::read_dir_paths(directory)? {
        if let Some(name) = path.file_name()
            && INTERRUPTED_WORK.is_match(name)
        {
            // Until the configuration it backs up is replaced, a backup is the only copy of what
            // PV last applied. It also keeps the age of the original.
            if let Some((replaced, _)) = name.rsplit_once(".previous.")
                && !fs::path_entry_exists(&directory.join(replaced))?
            {
                continue;
            }
            remove_if_expired(&path)?;
        } else if descend {
            remove_interrupted_work_in(&path, descend)?;
        }
    }
    Ok(())
}

/// Lists nothing when `parent` is itself a symlink.
fn entries(parent: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    if pv_fs::optional(pv_fs::symlink_metadata(parent))?.is_some_and(|entry| entry.is_symlink()) {
        return Ok(Vec::new());
    }
    Ok(fs::read_dir_paths(parent)?)
}

fn directories(parent: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    let mut directories = Vec::new();
    for path in entries(parent)? {
        if fs::path_is_directory(&path)? {
            directories.push(path);
        }
    }
    Ok(directories)
}

/// Returns whether `path` was old enough to delete.
fn remove_if_expired(path: &Utf8Path) -> Result<bool> {
    if !is_expired(path)? {
        return Ok(false);
    }
    if fs::path_is_directory(path)? {
        fs::remove_dir_all_if_exists(path)?;
    } else {
        fs::remove_file_if_exists(path)?;
    }
    Ok(true)
}

/// Judges a symlink by its own age, not its target's. A file its writer has just renamed into
/// place is no leftover.
fn is_expired(path: &Utf8Path) -> Result<bool> {
    let Some(metadata) = pv_fs::optional(pv_fs::symlink_metadata(path))? else {
        return Ok(false);
    };
    let modified = metadata
        .modified()
        .map_err(|source| pv_fs::Error::new(path, source))?;
    Ok(clock::system_time()
        .duration_since(modified)
        .is_ok_and(|age| age > RETENTION))
}
