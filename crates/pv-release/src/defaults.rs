use camino::Utf8Path;
use resources::{ResourceName, TrackName};
use std::collections::BTreeMap;

pub(crate) type ManifestDefaults = BTreeMap<ResourceName, TrackName>;

pub(crate) fn load_defaults(path: &Utf8Path) -> crate::Result<ManifestDefaults> {
    let content =
        pv_fs::read_to_string(path).map_err(|error| invalid_default_tracks(path, error.source))?;
    let raw: BTreeMap<String, String> =
        toml::from_str(&content).map_err(|error| invalid_default_tracks(path, error))?;
    if raw.is_empty() {
        return Err(invalid_default_tracks(
            path,
            "expected at least one default track",
        ));
    }
    raw.into_iter()
        .map(|(name, track)| Ok((ResourceName::new(name)?, TrackName::new(track)?)))
        .collect::<resources::Result<_>>()
        .map_err(|error| invalid_default_tracks(path, error))
}

fn invalid_default_tracks(path: &Utf8Path, reason: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::InvalidDefaultTracks {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}
