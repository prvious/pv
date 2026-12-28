//! Marks the folders that each PHP worker may serve.
//!
//! The Gateway names a Project's document root in each request, but any program on this computer can
//! send a request to a worker's port. A worker therefore only serves a folder while PV's marker for it
//! exists, so no secret has to travel over that port.

use std::collections::BTreeSet;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use state::{PvPaths, fs};

use crate::Result;

/// The file that marks a folder, at the folder's full path inside the worker's own directory.
pub(crate) const MARKER: &str = ".pv-served";

/// A folder that the worker on `port` may serve. Its marker holds this, because on a disk that ignores
/// case the marker's path doesn't tell `Public` from `public`.
#[derive(Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct ServedFolder {
    pub(crate) port: u16,
    pub(crate) root: Utf8PathBuf,
    /// The folder of the Project with this document root, so that a withdrawn marker tells who left.
    pub(crate) project: Utf8PathBuf,
}

impl ServedFolder {
    fn marker(&self, paths: &PvPaths) -> Utf8PathBuf {
        let mut marker = paths.worker_served_dir(self.port);
        marker.extend(
            self.root
                .components()
                .filter(|part| matches!(part, Utf8Component::Normal(_))),
        );
        marker.join(MARKER)
    }

    fn read(marker: &Utf8Path) -> Option<Self> {
        serde_json::from_str(&fs::read_to_string(marker).ok()?).ok()
    }

    /// Runs before the Gateway names this folder. Every reconciliation writes a missing marker again, so
    /// one lost in a crash needs no sync to disk.
    pub(crate) fn approve(&self, paths: &PvPaths) -> Result<()> {
        let marker = self.marker(paths);
        if Self::read(&marker).as_ref() != Some(self) {
            pv_fs::write_creating_parents(&marker, &serde_json::to_string(self)?)?;
        }
        Ok(())
    }

    pub(crate) fn withdraw(&self, paths: &PvPaths) -> Result<()> {
        Ok(fs::remove_file(&self.marker(paths))?)
    }
}

/// Runs once the Gateway names no other folders than these. Returns the folders it withdrew.
pub(crate) fn withdraw_others(
    paths: &PvPaths,
    served: &BTreeSet<ServedFolder>,
) -> Result<BTreeSet<ServedFolder>> {
    let mut withdrawn = BTreeSet::new();
    withdraw_others_in(&paths.served(), served, &mut withdrawn)?;
    Ok(withdrawn)
}

fn withdraw_others_in(
    directory: &Utf8Path,
    served: &BTreeSet<ServedFolder>,
    withdrawn: &mut BTreeSet<ServedFolder>,
) -> Result<()> {
    for path in fs::read_dir_paths(directory)? {
        if fs::path_is_directory(&path)? {
            withdraw_others_in(&path, served, withdrawn)?;
            pv_fs::remove_dir_if_empty(&path)?;
            continue;
        }
        let folder = ServedFolder::read(&path);
        if folder
            .as_ref()
            .is_none_or(|folder| !served.contains(folder))
        {
            fs::remove_file(&path)?;
            withdrawn.extend(folder);
        }
    }
    Ok(())
}
