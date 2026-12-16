use crate::files::{copy_file, ensure_immutable_target_absent, json_files, matching_files, write};
use camino::{Utf8Path, Utf8PathBuf};
use data_encoding::HEXLOWER;
use resources::{
    ArtifactManifest, ArtifactPlatform, PvVersion, ReleaseChannel, TargetPlatform, TrackSelector,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

use crate::defaults::load_defaults;
use crate::manifest::load_withdrawals;
use crate::record::{ReleaseRecord, map_release_records};

#[derive(Debug, clap::Args)]
pub struct PublicationRequest {
    #[arg(long)]
    pub source_archives: Utf8PathBuf,
    #[arg(long)]
    pub candidate_records: Utf8PathBuf,
    #[arg(long)]
    pub published_records: Utf8PathBuf,
    #[arg(long)]
    pub withdrawals: Utf8PathBuf,
    #[arg(long)]
    pub defaults: Utf8PathBuf,
    #[arg(long)]
    pub stage: Utf8PathBuf,
    #[arg(long)]
    pub base_url: String,
}

#[derive(Serialize)]
struct PublicationPlan<'a> {
    immutable_uploads: Vec<&'a str>,
    versioned_manifest: &'a str,
}

pub fn prepare_publication(request: &PublicationRequest) -> crate::Result<()> {
    let candidate_records = load_release_record_files(&request.candidate_records)?;
    let published_records = load_release_record_files(&request.published_records)?;
    let defaults = load_defaults(&request.defaults)?;
    let mut uploads = Vec::new();
    let mut records = Vec::new();
    let mut archives = BTreeMap::new();
    for (path, (record, json)) in candidate_records {
        let archive_key = record.object_key();
        let prefix = archive_key
            .strip_suffix(".tar.gz")
            .expect("validated archive key");
        let record_relative_path = format!("{prefix}.json");
        let record_object_key = format!("records/{record_relative_path}");
        let published_path = request.published_records.join(&record_relative_path);
        let published = published_records.get(&published_path);
        if let Some((_, previous_json)) = published
            && *previous_json != json
        {
            return Err(crate::ReleaseError::ImmutablePublicationObjectExists {
                key: record_object_key,
            });
        }

        let name = Utf8Path::new(archive_key)
            .file_name()
            .expect("validated archive key");
        let source_archive = find_source_archive(&request.source_archives, name, &mut archives)?;
        record.verify_archive(&source_archive)?;

        uploads.push((source_archive, archive_key.to_owned()));
        uploads.push((path, record_object_key));
        if published.is_none() {
            records.push(record);
        }
    }

    records.extend(published_records.into_values().map(|(record, _)| record));
    // A retry may find some of the candidate records already uploaded.
    records.sort_by(|a, b| a.object_key().cmp(b.object_key()));
    let withdrawals = load_withdrawals(&request.withdrawals)?;
    let manifest_json = crate::manifest::generate_manifest(
        &records,
        &withdrawals,
        &defaults,
        &request.base_url,
        ReleaseChannel::Beta,
    )?;
    stage_publication(&request.stage, "resources", &uploads, &manifest_json)
}

// The beta check sees the public bytes, even when a retry picked up new defaults.
pub(crate) fn stage_publication(
    stage: &Utf8Path,
    kind: &str,
    files: &[(Utf8PathBuf, String)],
    manifest: &str,
) -> crate::Result<()> {
    let digest = HEXLOWER.encode(&Sha256::digest(manifest.as_bytes()));
    let key = format!("candidates/{kind}/{digest}.json");
    let path = stage.join(&key);
    ensure_immutable_target_absent(&key, &path)?;
    for (_, object) in files {
        ensure_immutable_target_absent(object, &stage.join(object))?;
    }

    let mut immutable_uploads = Vec::with_capacity(files.len());
    for (source, object) in files {
        copy_file(source, &stage.join(object))?;
        immutable_uploads.push(object.as_str());
    }
    write(&path, manifest)?;
    let plan = PublicationPlan {
        immutable_uploads,
        versioned_manifest: &key,
    };
    let json = serde_json::to_string_pretty(&plan)
        .map_err(|error| invalid_publication(stage, error.to_string()))?;
    write(&stage.join("publication-plan.json"), &format!("{json}\n"))
}

pub(crate) fn invalid_publication(
    path: impl ToString,
    reason: impl Into<String>,
) -> crate::ReleaseError {
    crate::ReleaseError::InvalidPublicationInput {
        path: path.to_string(),
        reason: reason.into(),
    }
}

/// Check the defaults saved in the candidate, even if main now picks different tracks.
pub fn validate_resource_candidate(
    json: &str,
    channel: ReleaseChannel,
    app_version: &PvVersion,
    defaults: &Utf8Path,
    withdrawals: &Utf8Path,
    targets: &[TargetPlatform],
) -> crate::Result<()> {
    let invalid =
        |error: resources::ResourcesError| crate::ReleaseError::GeneratedManifestInvalid {
            reason: error.to_string(),
        };
    let complete = ArtifactManifest::parse_strict_for_channel(json, channel).map_err(invalid)?;
    let withdrawn = load_withdrawals(withdrawals)?;
    for artifact in complete
        .artifacts()
        .filter(|artifact| !artifact.revocation_state().is_revoked())
    {
        let key = format!(
            "{}:{}:{}:{}",
            artifact.resource_name(),
            artifact.track(),
            artifact.artifact_version(),
            artifact.platform()
        );
        if withdrawn.contains_key(&key) {
            return Err(invalid_publication(
                withdrawals,
                format!(
                    "candidate still offers withdrawn build `{key}`. Refresh beta before promoting"
                ),
            ));
        }
    }
    // Strict validation includes builds for future PV versions. Check availability
    // using the same compatibility and PHP pairing rules as an actual installation.
    let manifest =
        ArtifactManifest::parse_for_version(json, channel, app_version).map_err(invalid)?;
    if targets.is_empty() {
        return Err(invalid_publication("targets", "no release targets"));
    }
    for name in load_defaults(defaults)?.keys() {
        let track = manifest
            .resolve_track(name, TrackSelector::Latest)
            .map_err(invalid)?;
        for &target in targets {
            if name.as_str() == "php" {
                manifest.select_php_pair(track, target).map_err(invalid)?;
            }
            let expected = if name.as_str() == "composer" {
                ArtifactPlatform::Any
            } else {
                ArtifactPlatform::Native(target)
            };
            if !manifest
                .select_latest(name, track, target)
                .is_ok_and(|selection| selection.artifact.platform() == expected)
            {
                return Err(crate::ReleaseError::GeneratedManifestInvalid {
                    reason: format!(
                        "default `{name} {track}` has no installable artifact for {expected}"
                    ),
                });
            }
        }
    }
    Ok(())
}

fn load_release_record_files(
    root: &Utf8Path,
) -> crate::Result<BTreeMap<Utf8PathBuf, (ReleaseRecord, String)>> {
    // Retries need the original bytes, including the exact provenance.
    let records = map_release_records(json_files(root)?, |path, record, json| {
        (path, (record, json))
    })?;
    Ok(records.into_iter().collect())
}

fn find_source_archive(
    root: &Utf8Path,
    name: &str,
    archives: &mut BTreeMap<String, Vec<Utf8PathBuf>>,
) -> crate::Result<Utf8PathBuf> {
    // Only look at the archive tree once a candidate needs it. Multiple tracks can
    // refer to the same basename, but two source files with that name are ambiguous.
    if archives.is_empty() {
        for path in matching_files(root, |path| path.as_str().ends_with(".tar.gz"))? {
            if let Some(file) = path.file_name() {
                archives.entry(file.to_owned()).or_default().push(path);
            }
        }
    }
    let reason = match archives.get(name).map(Vec::as_slice).unwrap_or_default() {
        [] => format!("missing source archive `{name}`"),
        [path] => return Ok(path.clone()),
        paths => format!("found {} source archives named `{name}`", paths.len()),
    };
    Err(invalid_publication(root, reason))
}
