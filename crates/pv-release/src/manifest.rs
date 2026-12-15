use crate::files::write;
use camino::Utf8Path;
use resources::{ArtifactManifest, PvVersion, ResourceName, TrackName};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::defaults::ManifestDefaults;
use crate::record::{
    PhpExtensionRecord, Provenance, ReleaseRecord, RevocationRecord, load_release_records,
    load_revocation_records,
};

const FIRST_VERSION_WITH_PER_ARTIFACT_MINIMUMS: &str = "0.3.2";

pub fn generate_manifest_file_with_defaults(
    records: &Utf8Path,
    revocations: &Utf8Path,
    defaults: Option<&Utf8Path>,
    output: &Utf8Path,
    base_url: &str,
) -> crate::Result<()> {
    let records = load_release_records(records)?;
    let revocations = load_revocation_records(revocations)?;
    let defaults = match defaults {
        Some(path) => ManifestDefaults::load(path)?,
        None => ManifestDefaults::empty(),
    };
    let manifest =
        generate_manifest_json_with_defaults(&records, &revocations, &defaults, base_url)?;

    write(output, &manifest)
}

pub fn generate_manifest_json_with_defaults(
    records: &[ReleaseRecord],
    revocations: &[RevocationRecord],
    defaults: &ManifestDefaults,
    base_url: &str,
) -> crate::Result<String> {
    let Some(highest_minimum) = records.iter().map(ReleaseRecord::minimum_pv_version).max() else {
        return Err(crate::ReleaseError::GeneratedManifestInvalid {
            reason: "release records must not be empty".to_string(),
        });
    };
    let first_per_artifact_version = PvVersion::parse(FIRST_VERSION_WITH_PER_ARTIFACT_MINIMUMS)
        .map_err(|error| crate::ReleaseError::GeneratedManifestInvalid {
            reason: error.to_string(),
        })?;
    let manifest_minimum = highest_minimum.min(&first_per_artifact_version);

    let release_keys = records.iter().map(release_key).collect::<BTreeSet<_>>();
    let revoked_keys = revocations
        .iter()
        .map(RevocationRecord::target_key)
        .collect::<BTreeSet<_>>();
    for revocation in revocations {
        let target = revocation.target_key();
        if !release_keys.contains(&target) {
            return Err(crate::ReleaseError::RevocationTargetMissing {
                revocation: target.clone(),
                identity: target,
            });
        }
        validate_replacement(&release_keys, &revoked_keys, revocation)?;
    }

    let revocations_by_target = revocations
        .iter()
        .map(|revocation| (revocation.target_key(), revocation))
        .collect::<BTreeMap<_, _>>();
    let mut grouped =
        BTreeMap::<ResourceName, BTreeMap<TrackName, Vec<ManifestArtifactJson>>>::new();

    for record in records {
        let artifact = ManifestArtifactJson::from_record(
            record,
            revocations_by_target.get(&release_key(record)).copied(),
            base_url,
        );
        grouped
            .entry(record.resource().clone())
            .or_default()
            .entry(record.track().clone())
            .or_default()
            .push(artifact);
    }
    validate_manifest_defaults(defaults, &grouped)?;

    let resources = grouped
        .into_iter()
        .map(|(name, tracks)| ManifestResourceJson::from_tracks(name, tracks, defaults))
        .collect::<crate::Result<Vec<_>>>()?;
    let manifest = ManifestJson {
        schema_version: 1,
        minimum_pv_version: manifest_minimum.to_string(),
        resources,
    };
    let json = serde_json::to_string_pretty(&manifest).map_err(|error| {
        crate::ReleaseError::GeneratedManifestInvalid {
            reason: error.to_string(),
        }
    })?;

    ArtifactManifest::parse_strict(&json).map_err(|error| {
        crate::ReleaseError::GeneratedManifestInvalid {
            reason: error.to_string(),
        }
    })?;

    Ok(json)
}

#[derive(Serialize)]
struct ManifestJson {
    schema_version: u64,
    minimum_pv_version: String,
    resources: Vec<ManifestResourceJson>,
}

#[derive(Serialize)]
struct ManifestResourceJson {
    name: String,
    default_track: String,
    tracks: Vec<ManifestTrackJson>,
}

#[derive(Serialize)]
struct ManifestTrackJson {
    name: String,
    artifacts: Vec<ManifestArtifactJson>,
}

#[derive(Serialize)]
struct ManifestArtifactJson {
    artifact_version: String,
    minimum_pv_version: String,
    upstream_version: String,
    pv_build_revision: String,
    platform: String,
    url: String,
    sha256: String,
    size: u64,
    published_at: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    php_extensions: Vec<PhpExtensionRecord>,
    provenance: Provenance,
    #[serde(skip_serializing_if = "is_false")]
    revoked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    revocation_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revoked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replacement_artifact_version: Option<String>,
}

impl ManifestResourceJson {
    fn from_tracks(
        name: ResourceName,
        tracks: BTreeMap<TrackName, Vec<ManifestArtifactJson>>,
        defaults: &ManifestDefaults,
    ) -> crate::Result<Self> {
        let default_track = default_track_for_resource(&name, &tracks, defaults)?;

        let tracks = tracks
            .into_iter()
            .map(|(name, artifacts)| ManifestTrackJson {
                name: name.as_str().to_string(),
                artifacts,
            })
            .collect::<Vec<_>>();

        Ok(Self {
            name: name.as_str().to_string(),
            default_track: default_track.as_str().to_string(),
            tracks,
        })
    }
}

impl ManifestArtifactJson {
    fn from_record(
        record: &ReleaseRecord,
        revocation: Option<&RevocationRecord>,
        base_url: &str,
    ) -> Self {
        Self {
            artifact_version: record.artifact_version().as_str().to_string(),
            minimum_pv_version: record.minimum_pv_version().as_str().to_string(),
            upstream_version: record.upstream_version().to_string(),
            pv_build_revision: record.pv_build_revision().to_string(),
            platform: record.platform().as_str().to_string(),
            url: artifact_url(base_url, record.object_key()),
            sha256: record.sha256().as_str().to_string(),
            size: record.size(),
            published_at: record.published_at_raw().to_string(),
            php_extensions: record.php_extensions().to_vec(),
            provenance: record.provenance().clone(),
            revoked: revocation.is_some(),
            revocation_reason: revocation.map(|revocation| revocation.reason().to_string()),
            revoked_at: revocation.map(|revocation| revocation.revoked_at().to_string()),
            replacement_artifact_version: revocation
                .and_then(RevocationRecord::replacement_artifact_version)
                .map(|artifact_version| artifact_version.as_str().to_string()),
        }
    }
}

fn release_key(record: &ReleaseRecord) -> String {
    format!(
        "{}:{}:{}:{}",
        record.resource(),
        record.track(),
        record.artifact_version(),
        record.platform()
    )
}

fn validate_replacement(
    release_keys: &BTreeSet<String>,
    revoked_keys: &BTreeSet<String>,
    revocation: &RevocationRecord,
) -> crate::Result<()> {
    let Some(replacement_key) = revocation.replacement_key() else {
        return Ok(());
    };
    let revocation_key = revocation.target_key();

    let reason = if replacement_key == revocation_key {
        Some("replacement must not point at the revoked artifact itself")
    } else if !release_keys.contains(&replacement_key) {
        Some("replacement release must exist for the same resource, track, and platform")
    } else if revoked_keys.contains(&replacement_key) {
        Some("replacement release must not also be revoked")
    } else {
        None
    };

    if let Some(reason) = reason {
        Err(crate::ReleaseError::RevocationReplacementInvalid {
            revocation: revocation_key,
            replacement: replacement_key,
            reason: reason.to_string(),
        })
    } else {
        Ok(())
    }
}

fn artifact_url(base_url: &str, object_key: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        object_key.trim_start_matches('/')
    )
}

fn default_track_for_resource(
    resource: &ResourceName,
    tracks: &BTreeMap<TrackName, Vec<ManifestArtifactJson>>,
    defaults: &ManifestDefaults,
) -> crate::Result<TrackName> {
    if let Some(default_track) = defaults.default_track_for(resource) {
        if tracks.contains_key(default_track) {
            return Ok(default_track.clone());
        }

        return Err(crate::ReleaseError::GeneratedManifestInvalid {
            reason: format!(
                "resource `{resource}` has explicit default_track `{default_track}` but generated tracks are (`{}`)",
                track_names(tracks)
            ),
        });
    }

    if tracks.len() > 1 {
        return Err(crate::ReleaseError::GeneratedManifestInvalid {
            reason: format!(
                "resource `{resource}` has multiple tracks (`{}`) but no explicit default_track metadata",
                track_names(tracks)
            ),
        });
    }

    let Some(track) = tracks.keys().next() else {
        return Err(crate::ReleaseError::GeneratedManifestInvalid {
            reason: format!("resource `{resource}` has no tracks"),
        });
    };

    Ok(track.clone())
}

fn validate_manifest_defaults(
    defaults: &ManifestDefaults,
    grouped: &BTreeMap<ResourceName, BTreeMap<TrackName, Vec<ManifestArtifactJson>>>,
) -> crate::Result<()> {
    for (resource, default_track) in defaults.entries() {
        let Some(tracks) = grouped.get(resource) else {
            return Err(crate::ReleaseError::GeneratedManifestInvalid {
                reason: format!(
                    "manifest default metadata includes resource `{resource}` but no release records generated that resource"
                ),
            });
        };

        if !tracks.contains_key(default_track) {
            return Err(crate::ReleaseError::GeneratedManifestInvalid {
                reason: format!(
                    "resource `{resource}` has explicit default_track `{default_track}` but generated tracks are (`{}`)",
                    track_names(tracks)
                ),
            });
        }
    }

    Ok(())
}

fn track_names(tracks: &BTreeMap<TrackName, Vec<ManifestArtifactJson>>) -> String {
    tracks
        .keys()
        .map(|track| track.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_false(value: &bool) -> bool {
    !*value
}
