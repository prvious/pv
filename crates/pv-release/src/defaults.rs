use camino::Utf8Path;
use resources::{ResourceName, TrackName};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

pub(crate) type ManifestDefaults = BTreeMap<ResourceName, TrackName>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifestDefaults {
    resource: Vec<RawResourceDefault>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResourceDefault {
    name: String,
    default_track: String,
}

pub(crate) fn load_defaults(path: &Utf8Path) -> crate::Result<ManifestDefaults> {
    let content =
        pv_fs::read_to_string(path).map_err(|error| invalid_default_tracks(path, error.source))?;
    let raw: RawManifestDefaults =
        toml::from_str(&content).map_err(|error| invalid_default_tracks(path, error))?;
    let mut default_tracks = BTreeMap::new();

    for resource in raw.resource {
        let name = ResourceName::new(resource.name)
            .map_err(|error| invalid_default_tracks(path, error))?;
        let default_track = TrackName::new(resource.default_track)
            .map_err(|error| invalid_default_tracks(path, error))?;

        match default_tracks.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(default_track);
            }
            Entry::Occupied(entry) => {
                return Err(invalid_default_tracks(
                    path,
                    format!("duplicate default metadata for resource `{}`", entry.key()),
                ));
            }
        }
    }

    Ok(default_tracks)
}

fn invalid_default_tracks(path: &Utf8Path, reason: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::InvalidDefaultTracks {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}
