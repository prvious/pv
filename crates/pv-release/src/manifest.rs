use crate::files::{read_to_string, write};
use crate::validation::artifact_url;
use camino::{Utf8Path, Utf8PathBuf};
use resources::{ArtifactManifest, PvVersion, ReleaseChannel, ResourceName, TrackName};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::defaults::{ManifestDefaults, load_defaults};
use crate::record::{PhpExtensionRecord, Provenance, ReleaseRecord, load_release_records};

pub(crate) type Withdrawals = BTreeMap<String, String>;

pub(crate) fn load_withdrawals(path: &Utf8Path) -> crate::Result<Withdrawals> {
    toml::from_str(&read_to_string(path)?).map_err(|error| {
        crate::ReleaseError::InvalidWithdrawals {
            path: path.to_string(),
            reason: error.to_string(),
        }
    })
}

const FIRST_VERSION_WITH_PER_ARTIFACT_MINIMUMS: &str = "0.3.2";

type Tracks<'a> = BTreeMap<&'a TrackName, Vec<ManifestArtifactJson<'a>>>;

#[derive(Debug, clap::Args)]
pub struct ManifestRequest {
    #[arg(long)]
    pub records: Utf8PathBuf,
    #[arg(long)]
    pub withdrawals: Option<Utf8PathBuf>,
    #[arg(long)]
    pub defaults: Option<Utf8PathBuf>,
    #[arg(long)]
    pub output: Utf8PathBuf,
    #[arg(long)]
    pub base_url: String,
}

impl ManifestRequest {
    pub fn generate(&self) -> crate::Result<()> {
        let records = load_release_records(&self.records)?;
        let withdrawals = self
            .withdrawals
            .as_deref()
            .map(load_withdrawals)
            .transpose()?
            .unwrap_or_default();
        let defaults = match &self.defaults {
            Some(path) => load_defaults(path)?,
            None => ManifestDefaults::new(),
        };
        let manifest = generate_manifest(
            &records,
            &withdrawals,
            &defaults,
            &self.base_url,
            ReleaseChannel::Stable,
        )?;
        write(&self.output, &manifest)
    }
}

pub(crate) fn generate_manifest(
    records: &[ReleaseRecord],
    withdrawals: &Withdrawals,
    defaults: &ManifestDefaults,
    base_url: &str,
    channel: ReleaseChannel,
) -> crate::Result<String> {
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

    let mut release_keys = BTreeSet::new();
    let mut grouped = BTreeMap::<&ResourceName, Tracks>::new();
    for record in records {
        let key = release_key(record);
        let reason = withdrawals.get(&key).map(String::as_str);
        release_keys.insert(key);
        grouped
            .entry(&record.resource)
            .or_default()
            .entry(&record.track)
            .or_default()
            .push(ManifestArtifactJson::from_record(record, reason, base_url));
    }

    for target in withdrawals.keys() {
        if !release_keys.contains(target) {
            return Err(crate::ReleaseError::WithdrawalTargetMissing {
                identity: target.clone(),
            });
        }
    }

    validate_manifest_defaults(defaults, &grouped)?;

    let resources = grouped
        .into_iter()
        .map(|(name, tracks)| ManifestResourceJson::from_tracks(name, tracks, defaults))
        .collect::<crate::Result<Vec<_>>>()?;
    let manifest = ManifestJson {
        schema_version: 1,
        channel: channel.as_str(),
        minimum_pv_version: manifest_minimum.as_str(),
        resources,
    };
    let json = serde_json::to_string_pretty(&manifest).map_err(invalid_manifest)?;
    ArtifactManifest::parse_strict_for_channel(&json, channel).map_err(invalid_manifest)?;
    Ok(json)
}

#[derive(Serialize)]
struct ManifestJson<'a> {
    schema_version: u64,
    channel: &'a str,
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
}

impl<'a> ManifestResourceJson<'a> {
    fn from_tracks(
        name: &'a ResourceName,
        tracks: Tracks<'a>,
        defaults: &'a ManifestDefaults,
    ) -> crate::Result<Self> {
        let default_track = if let Some(track) = defaults.get(name) {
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
        revocation_reason: Option<&'a str>,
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
            revoked: revocation_reason.is_some(),
            revocation_reason,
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
    for (resource, default_track) in defaults {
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
