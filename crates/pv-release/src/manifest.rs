use crate::files::write;
use crate::validation::artifact_url;
use camino::Utf8Path;
use resources::{ArtifactManifest, ArtifactVersion, PvVersion, ResourceName, TrackName};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::defaults::ManifestDefaults;
use crate::record::{
    PhpExtensionRecord, Provenance, ReleaseRecord, RevocationRecord, load_release_records,
    load_revocation_records,
};

const FIRST_VERSION_WITH_PER_ARTIFACT_MINIMUMS: &str = "0.3.2";

type Tracks<'a> = BTreeMap<&'a TrackName, Vec<ManifestArtifactJson<'a>>>;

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
    let (manifest, _) = generate_manifest(&records, &revocations, &defaults, base_url)?;

    write(output, &manifest)
}

pub(crate) fn generate_manifest(
    records: &[ReleaseRecord],
    revocations: &[RevocationRecord],
    defaults: &ManifestDefaults,
    base_url: &str,
) -> crate::Result<(String, ArtifactManifest)> {
    let Some(highest_minimum) = records
        .iter()
        .map(|record| &record.minimum_pv_version)
        .max()
    else {
        return Err(invalid_manifest("release records must not be empty"));
    };
    let first_per_artifact_version =
        PvVersion::parse(FIRST_VERSION_WITH_PER_ARTIFACT_MINIMUMS).map_err(invalid_manifest)?;
    let manifest_minimum = highest_minimum.min(&first_per_artifact_version);

    let revocations_by_target = revocations
        .iter()
        .map(|revocation| (revocation.target_key(), revocation))
        .collect::<BTreeMap<_, _>>();
    let mut release_keys = BTreeSet::new();
    let mut grouped = BTreeMap::<&ResourceName, Tracks>::new();
    for record in records {
        let key = release_key(record);
        let revocation = revocations_by_target.get(&key).copied();
        release_keys.insert(key);
        grouped
            .entry(&record.resource)
            .or_default()
            .entry(&record.track)
            .or_default()
            .push(ManifestArtifactJson::from_record(
                record, revocation, base_url,
            ));
    }

    for revocation in revocations {
        let target = revocation.target_key();
        if !release_keys.contains(&target) {
            return Err(crate::ReleaseError::RevocationTargetMissing {
                revocation: target.clone(),
                identity: target,
            });
        }
        let Some(replacement) = revocation.replacement_key() else {
            continue;
        };
        let reason = if replacement == target {
            "replacement must not point at the revoked artifact itself"
        } else if !release_keys.contains(&replacement) {
            "replacement release must exist for the same resource, track, and platform"
        } else if revocations_by_target.contains_key(&replacement) {
            "replacement release must not also be revoked"
        } else {
            continue;
        };
        return Err(crate::ReleaseError::RevocationReplacementInvalid {
            revocation: target,
            replacement,
            reason: reason.to_string(),
        });
    }

    validate_manifest_defaults(defaults, &grouped)?;

    let resources = grouped
        .into_iter()
        .map(|(name, tracks)| ManifestResourceJson::from_tracks(name, tracks, defaults))
        .collect::<crate::Result<Vec<_>>>()?;
    let manifest = ManifestJson {
        schema_version: 1,
        minimum_pv_version: manifest_minimum.as_str(),
        resources,
    };
    let json = serde_json::to_string_pretty(&manifest).map_err(invalid_manifest)?;
    let parsed = ArtifactManifest::parse_strict(&json).map_err(invalid_manifest)?;
    Ok((json, parsed))
}

#[derive(Serialize)]
struct ManifestJson<'a> {
    schema_version: u64,
    minimum_pv_version: &'a str,
    resources: Vec<ManifestResourceJson<'a>>,
}

#[derive(Serialize)]
struct ManifestResourceJson<'a> {
    name: &'a str,
    default_track: &'a str,
    tracks: Vec<ManifestTrackJson<'a>>,
}

#[derive(Serialize)]
struct ManifestTrackJson<'a> {
    name: &'a str,
    artifacts: Vec<ManifestArtifactJson<'a>>,
}

#[derive(Serialize)]
struct ManifestArtifactJson<'a> {
    artifact_version: &'a str,
    minimum_pv_version: &'a str,
    upstream_version: &'a str,
    pv_build_revision: &'a str,
    platform: &'a str,
    url: String,
    sha256: &'a str,
    size: u64,
    published_at: &'a str,
    #[serde(skip_serializing_if = "<[PhpExtensionRecord]>::is_empty")]
    php_extensions: &'a [PhpExtensionRecord],
    provenance: &'a Provenance,
    #[serde(skip_serializing_if = "is_false")]
    revoked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    revocation_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revoked_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replacement_artifact_version: Option<&'a str>,
}

impl<'a> ManifestResourceJson<'a> {
    fn from_tracks(
        name: &'a ResourceName,
        tracks: Tracks<'a>,
        defaults: &'a ManifestDefaults,
    ) -> crate::Result<Self> {
        let default_track = if let Some(track) = defaults.default_track_for(name) {
            track
        } else if tracks.len() == 1
            && let Some((track, _)) = tracks.first_key_value()
        {
            *track
        } else {
            return Err(invalid_manifest(format!(
                "resource `{name}` has multiple tracks (`{}`) but no explicit default_track metadata",
                track_names(&tracks)
            )));
        };
        Ok(Self {
            name: name.as_str(),
            default_track: default_track.as_str(),
            tracks: tracks
                .into_iter()
                .map(|(name, artifacts)| ManifestTrackJson {
                    name: name.as_str(),
                    artifacts,
                })
                .collect(),
        })
    }
}

impl<'a> ManifestArtifactJson<'a> {
    fn from_record(
        record: &'a ReleaseRecord,
        revocation: Option<&'a RevocationRecord>,
        base_url: &str,
    ) -> Self {
        Self {
            artifact_version: record.artifact_version.as_str(),
            minimum_pv_version: record.minimum_pv_version.as_str(),
            upstream_version: &record.upstream_version,
            pv_build_revision: &record.pv_build_revision,
            platform: record.platform.as_str(),
            url: artifact_url(base_url, record.object_key()),
            sha256: record.sha256.as_str(),
            size: record.size,
            published_at: &record.published_at_raw,
            php_extensions: record.php_extensions(),
            provenance: record.provenance(),
            revoked: revocation.is_some(),
            revocation_reason: revocation.map(|revocation| revocation.reason.as_str()),
            revoked_at: revocation.map(|revocation| revocation.revoked_at_raw.as_str()),
            replacement_artifact_version: revocation
                .and_then(|revocation| revocation.replacement_artifact_version.as_ref())
                .map(ArtifactVersion::as_str),
        }
    }
}

fn release_key(record: &ReleaseRecord) -> String {
    format!(
        "{}:{}:{}:{}",
        record.resource, record.track, record.artifact_version, record.platform
    )
}

fn validate_manifest_defaults(
    defaults: &ManifestDefaults,
    grouped: &BTreeMap<&ResourceName, Tracks<'_>>,
) -> crate::Result<()> {
    for (resource, default_track) in defaults.entries() {
        let Some(tracks) = grouped.get(resource) else {
            return Err(invalid_manifest(format!(
                "manifest default metadata includes resource `{resource}` but no release records generated that resource"
            )));
        };
        if !tracks.contains_key(default_track) {
            return Err(invalid_manifest(format!(
                "resource `{resource}` has explicit default_track `{default_track}` but generated tracks are (`{}`)",
                track_names(tracks)
            )));
        }
    }
    Ok(())
}

fn invalid_manifest(reason: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::GeneratedManifestInvalid {
        reason: reason.to_string(),
    }
}

fn track_names(tracks: &Tracks<'_>) -> String {
    tracks
        .keys()
        .map(|track| track.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_false(value: &bool) -> bool {
    !*value
}
