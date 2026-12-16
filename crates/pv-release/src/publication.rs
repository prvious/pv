use crate::files::{copy_file, ensure_immutable_target_absent, json_files, matching_files, write};
use camino::{Utf8Path, Utf8PathBuf};
use resources::{
    ArtifactManifest, ArtifactPlatform, PvVersion, ReleaseChannel, TargetPlatform, TrackSelector,
};
use serde::Serialize;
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
    #[arg(long)]
    pub run_id: u64,
}

#[derive(Serialize)]
pub(crate) struct PublicationPlan<'a> {
    pub(crate) immutable_uploads: Vec<PublicationPlanObject<'a>>,
    pub(crate) versioned_manifest: PublicationPlanObject<'a>,
}

#[derive(Serialize)]
pub(crate) struct PublicationPlanObject<'a> {
    local_path: &'a str,
    object_key: &'a str,
}

impl<'a> PublicationPlanObject<'a> {
    pub(crate) fn at(key: &'a str) -> Self {
        Self {
            local_path: key,
            object_key: key,
        }
    }
}

pub fn prepare_publication(request: &PublicationRequest) -> crate::Result<()> {
    let versioned_manifest_key = format!("candidates/resources/{}.json", request.run_id);
    let candidate_records = load_release_record_files(&request.candidate_records)?;
    let published_records = load_release_record_files(&request.published_records)?;
    let defaults = load_defaults(&request.defaults)?;
    let mut uploads = Vec::new();
    let mut record_paths = Vec::new();
    let mut archives = BTreeMap::new();
    for (path, (record, json)) in &candidate_records {
        let archive_key = record.object_key();
        let prefix = archive_key
            .strip_suffix(".tar.gz")
            .expect("validated archive key");
        let record_relative_path = format!("{prefix}.json");
        let record_object_key = format!("records/{record_relative_path}");
        let published_path = request.published_records.join(&record_relative_path);
        let published = published_records.get(&published_path);
        if let Some((_, previous_json)) = published
            && previous_json != json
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

        if published.is_none() {
            record_paths.push(request.stage.join(&record_object_key));
        }
        uploads.push((
            source_archive,
            format!("archives/{archive_key}"),
            archive_key.to_owned(),
        ));
        uploads.push((path.clone(), record_object_key.clone(), record_object_key));
    }

    let mut immutable_uploads = Vec::with_capacity(uploads.len());
    for (source, local_path, object_key) in &uploads {
        let path = request.stage.join(local_path);
        ensure_immutable_target_absent(object_key, &path)?;
        copy_file(source, &path)?;
        immutable_uploads.push(PublicationPlanObject {
            local_path,
            object_key,
        });
    }
    let versioned_manifest_path = request.stage.join(&versioned_manifest_key);
    ensure_immutable_target_absent(&versioned_manifest_key, &versioned_manifest_path)?;

    record_paths.extend(published_records.into_keys());
    let mut records = map_release_records(record_paths, |_, record, _| record)?;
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
    write(&versioned_manifest_path, &manifest_json)?;
    write_publication_plan(
        &request.stage,
        &PublicationPlan {
            immutable_uploads,
            versioned_manifest: PublicationPlanObject::at(&versioned_manifest_key),
        },
    )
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

pub(crate) fn write_publication_plan(stage: &Utf8Path, plan: &impl Serialize) -> crate::Result<()> {
    let plan_json = serde_json::to_string_pretty(plan)
        .map_err(|error| invalid_publication(stage, error.to_string()))?;
    write(
        &stage.join("publication-plan.json"),
        &format!("{plan_json}\n"),
    )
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
