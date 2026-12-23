//! Deletes the tracks that an uninstall command marked removed.

use pv_fs::{finish_dir_removal, remove_dir_atomically};
use state::{
    Database, ManagedResourceDesiredState, ManagedResourceTrackRecord, PvPaths, ResourceTrack, fs,
};

use super::{mysql, stop_resource_runtime};
use crate::gateway::{php_track_worker_keys, stop_php_track_workers, worker_php_track};
use crate::monitor::rotation;
use crate::{DaemonError, Result};

/// Stops and deletes every track marked removed that is unused or was forced. Every step can be
/// repeated, so the next system reconciliation finishes what a failure or crash interrupted. One
/// track's failure doesn't stop the others.
pub(crate) async fn remove_uninstalled_tracks(paths: &PvPaths) -> Result<()> {
    let mut database = Database::open(paths)?;
    let mut failures = Vec::new();
    for record in database.managed_resource_tracks()? {
        if let Err(error) = remove_track(paths, &mut database, &record).await {
            let (name, track) = record.key();
            failures.push((format!("{name} {track}"), error));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(DaemonError::ManagedResourceRemovalFailures { failures })
    }
}

async fn remove_track(
    paths: &PvPaths,
    database: &mut Database,
    record: &ManagedResourceTrackRecord,
) -> Result<()> {
    let (name, track) = record.key();
    let remove = record.desired_state == ManagedResourceDesiredState::Removed
        && (record.removal_force || !is_in_use(paths, database, record)?);
    if remove {
        // The files may only go once this proves that nothing runs from them.
        match name {
            "php" | "frankenphp" => stop_php_track_workers(paths, track).await?,
            "composer" => {}
            _ => {
                let reason = "Managed Resource runtime stopped; the track was uninstalled";
                stop_resource_runtime(paths, database, record, reason).await?;
            }
        }
        database.forget_managed_resource_track_release(name, track)?;
    }

    let prune = remove && record.removal_prune;
    let delete_files = {
        let paths = paths.clone();
        let resource = ResourceTrack::new(name, track);
        move || -> Result<()> {
            finish_interrupted_removal(&paths, &resource)?;
            if remove {
                resources::remove_track_releases(&paths, &resource.resource_name, &resource.track)?;
            }
            if prune {
                prune_track(&paths, &resource)?;
            }
            Ok(())
        }
    };
    // A large data directory must not hold up the daemon's other tasks.
    tokio::task::spawn_blocking(delete_files).await??;

    // New data gets new credentials, but only after the data that used the old ones is gone.
    if prune && !record.env.is_empty() {
        database.record_managed_resource_track_env_context(name, track, &Default::default())?;
    }
    Ok(())
}

/// Whether anything still needs a track. PHP tracks have no usage count.
fn is_in_use(
    paths: &PvPaths,
    database: &Database,
    record: &ManagedResourceTrackRecord,
) -> Result<bool> {
    let (name, track) = record.key();
    if !matches!(name, "php" | "frankenphp") {
        return Ok(record.usage_count > 0);
    }
    Ok(
        database.global_php_default_track()?.as_deref() == Some(track)
            || database
                .projects()?
                .iter()
                .any(|project| project.php_runtime.track.as_deref() == Some(track))
            // A Project whose switch to another track failed is still served by this one.
            || !php_track_worker_keys(paths, track)?.is_empty(),
    )
}

/// Deletes what a crash left half deleted, even if the track has been reinstalled since.
fn finish_interrupted_removal(paths: &PvPaths, resource: &ResourceTrack) -> Result<()> {
    let track_dir = paths.resource_track_dir(&resource.resource_name, &resource.track);
    finish_dir_removal(&track_dir)?;
    finish_dir_removal(&track_dir.join("releases"))?;
    if resource.resource_name == "composer" {
        finish_dir_removal(paths.composer())?;
    }
    Ok(())
}

/// Deletes a track's data and settings, its logs, and the other files PV keeps for it.
fn prune_track(paths: &PvPaths, resource: &ResourceTrack) -> Result<()> {
    let (name, track) = resource.key();
    remove_dir_atomically(&paths.resource_track_dir(name, track))?;
    match name {
        "composer" => remove_dir_atomically(paths.composer())?,
        // One worker runs per extension set, and the pair always goes together.
        "php" => {
            let on_track = |runtime_key: &str| worker_php_track(runtime_key) == track;
            for path in fs::read_dir_paths(&paths.logs().join("workers"))? {
                if path
                    .file_name()
                    .and_then(|name| name.strip_prefix("php-")?.strip_suffix(".log"))
                    .is_some_and(on_track)
                {
                    rotation::remove_log(&path)?;
                }
            }
            for path in fs::read_dir_paths(&paths.config().join("php-runtimes"))? {
                if path.file_name().is_some_and(on_track) {
                    fs::remove_dir_all_if_exists(&path)?;
                }
            }
        }
        "frankenphp" => {}
        _ => {
            rotation::remove_log(&paths.resource_log(name, track))?;
            if name == "mysql" {
                for path in mysql::run_files(paths, track) {
                    fs::remove_file_if_exists(&path)?;
                }
            }
        }
    }
    Ok(())
}
