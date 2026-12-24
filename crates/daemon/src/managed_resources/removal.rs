//! Deletes the tracks that an uninstall command marked removed.

use pv_fs::{finish_dir_removal, start_dir_removal};
use state::{
    Database, ManagedResourceDesiredState, ManagedResourceTrackRecord, PvPaths, ResourceTrack, fs,
};

use super::{mysql, stop_resource_runtime};
use crate::gateway::{php_track_worker_keys, stop_php_track_workers, worker_php_track};
use crate::monitor::rotation;
use crate::{DaemonError, Result};

/// Stops and deletes every track marked removed that is unused or was forced. Every step can be
/// repeated, so the next system reconciliation finishes what a failure or crash interrupted. One
/// track's failure doesn't stop the others. PHP tracks also wait until `gateway_applied`: a Gateway
/// that kept its old configuration may still route to their workers.
pub(crate) async fn remove_uninstalled_tracks(
    paths: &PvPaths,
    gateway_applied: bool,
) -> Result<()> {
    let mut database = Database::open(paths)?;
    let mut failures = Vec::new();
    for record in database.managed_resource_tracks()? {
        if !gateway_applied && is_php(&record.resource_name) {
            continue;
        }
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
            if remove {
                resources::remove_track_releases(
                    &paths.resource_track_dir(&resource.resource_name, &resource.track),
                )?;
            }
            if prune {
                prune_track(&paths, &resource)?;
                // Recorded here because a shutdown can drop the job that awaits this. Repeating a
                // finished prune would delete what others put at its paths since.
                Database::open(&paths)?.finish_managed_resource_track_prune(
                    &resource.resource_name,
                    &resource.track,
                )?;
            }
            finish_dir_removals(&paths, &resource)
        }
    };
    // A large data directory must not hold up the daemon's other tasks.
    tokio::task::spawn_blocking(delete_files).await?
}

fn is_php(resource_name: &str) -> bool {
    matches!(resource_name, "php" | "frankenphp")
}

/// Whether anything still needs a track. PHP tracks have no usage count.
fn is_in_use(
    paths: &PvPaths,
    database: &Database,
    record: &ManagedResourceTrackRecord,
) -> Result<bool> {
    let (name, track) = record.key();
    if !is_php(name) {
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

/// Deletes the directories that this pass or an interrupted one moved away, even if the track has
/// been reinstalled since.
fn finish_dir_removals(paths: &PvPaths, resource: &ResourceTrack) -> Result<()> {
    let track_dir = paths.resource_track_dir(&resource.resource_name, &resource.track);
    finish_dir_removal(&track_dir)?;
    finish_dir_removal(&track_dir.join("releases"))?;
    if resource.resource_name == "composer" {
        finish_dir_removal(paths.composer())?;
    }
    Ok(())
}

/// Deletes a track's logs and the other files PV keeps for it, and moves its data and settings away
/// for [`finish_dir_removals`].
fn prune_track(paths: &PvPaths, resource: &ResourceTrack) -> Result<()> {
    let (name, track) = resource.key();
    match name {
        "composer" => start_dir_removal(paths.composer())?,
        // One worker runs per extension set, and the pair always goes together.
        "php" => {
            let on_track = |runtime_key: &str| worker_php_track(runtime_key) == track;
            rotation::remove_logs(&paths.logs().join("workers"), |log| {
                log.strip_prefix("php-").is_some_and(on_track)
            })?;
            for path in fs::read_dir_paths(&paths.config().join("php-runtimes"))? {
                if path.file_name().is_some_and(on_track) {
                    fs::remove_dir_all_if_exists(&path)?;
                }
            }
        }
        "frankenphp" => {}
        _ => {
            rotation::remove_logs(&paths.logs().join("resources").join(name), |log| {
                log == track
            })?;
            if name == "mysql" {
                for path in mysql::run_files(paths, track) {
                    fs::remove_file_if_exists(&path)?;
                }
            }
        }
    }
    // The data goes last. If anything above fails, it stays with the credentials that open it.
    start_dir_removal(&paths.resource_track_dir(name, track))?;
    Ok(())
}
