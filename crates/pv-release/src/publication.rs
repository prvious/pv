use crate::files::{copy_file, ensure_immutable_target_absent, json_files, matching_files, write};
use camino::{Utf8Path, Utf8PathBuf};
use resources::identity::valid_artifact_path;
use resources::{ArtifactPlatform, ResourceName, ResourcesError, TargetPlatform, TrackName};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::defaults::ManifestDefaults;
use crate::record::{ReleaseRecord, load_revocation_records, map_release_records};

#[derive(Debug, clap::Args)]
pub struct PublicationRequest {
    #[arg(long)]
    pub source_archives: Utf8PathBuf,
    #[arg(long)]
    pub candidate_records: Utf8PathBuf,
    #[arg(long)]
    pub published_records: Utf8PathBuf,
    #[arg(long)]
    pub published_revocations: Utf8PathBuf,
    #[arg(long)]
    pub defaults: Utf8PathBuf,
    #[arg(long)]
    pub stage: Utf8PathBuf,
    #[arg(long)]
    pub base_url: String,
    #[arg(long)]
    pub versioned_manifest_key: String,
    #[arg(long)]
    pub stable_manifest_key: String,
}

#[derive(Serialize)]
struct PublicationPlan<'a> {
    immutable_uploads: Vec<PublicationPlanObject<'a>>,
    versioned_manifest: PublicationPlanObject<'a>,
    stable_manifest: PublicationPlanObject<'a>,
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

struct CandidateUpload {
    source: Utf8PathBuf,
    local_path: Utf8PathBuf,
    object_key: String,
    purpose: &'static str,
}

pub fn prepare_publication(
    request: &PublicationRequest,
    required_native_platforms: &[ArtifactPlatform],
) -> crate::Result<()> {
    for key in [
        &request.versioned_manifest_key,
        &request.stable_manifest_key,
    ] {
        if !valid_artifact_path(key) {
            return Err(invalid_publication(
                key,
                "object key must be a safe relative path",
            ));
        }
    }
    if request.stable_manifest_key != "manifest.json" {
        return Err(invalid_publication(
            &request.stable_manifest_key,
            "stable manifest key must be `manifest.json`",
        ));
    }
    let required_native_platforms = validate_required_native_platforms(required_native_platforms)?;

    let candidate_records = load_release_record_files(&request.candidate_records)?;
    let published_records = load_release_record_files(&request.published_records)?;
    let defaults = ManifestDefaults::load(&request.defaults)?;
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
        uploads.push(CandidateUpload {
            source: source_archive,
            local_path: Utf8PathBuf::from("archives").join(archive_key),
            object_key: archive_key.to_owned(),
            purpose: "candidate archive",
        });
        uploads.push(CandidateUpload {
            source: path.clone(),
            local_path: Utf8PathBuf::from(&record_object_key),
            object_key: record_object_key,
            purpose: "candidate release record",
        });
    }
    validate_publication_paths(request, &uploads)?;
    let mut platforms = BTreeMap::new();
    for (record, _) in published_records.values().chain(candidate_records.values()) {
        platforms
            .entry((&record.resource, &record.track))
            .or_insert_with(BTreeSet::new)
            .insert(record.platform);
    }
    validate_platforms(
        defaults.entries(),
        &required_native_platforms,
        "default resource",
        |name, track, expected| {
            Ok(platforms
                .get(&(name, track))
                .is_some_and(|found| found.contains(&expected)))
        },
    )?;
    let mut immutable_uploads = Vec::with_capacity(uploads.len());
    for upload in &uploads {
        let path = request.stage.join(&upload.local_path);
        ensure_immutable_target_absent(&upload.object_key, &path)?;
        copy_file(&upload.source, &path)?;
        immutable_uploads.push(PublicationPlanObject {
            local_path: upload.local_path.as_str(),
            object_key: &upload.object_key,
        });
    }
    let versioned_manifest_path = request.stage.join(&request.versioned_manifest_key);
    ensure_immutable_target_absent(&request.versioned_manifest_key, &versioned_manifest_path)?;
    // The manifest lists new records in staged path order, then published records.
    // Read the staged copies, excluding retries, and check identities across both sets.
    record_paths.sort();
    record_paths.extend(published_records.into_keys());
    let records = map_release_records(record_paths, |_, record, _| record)?;
    let revocations = load_revocation_records(&request.published_revocations)?;
    let (manifest_json, manifest) =
        crate::manifest::generate_manifest(&records, &revocations, &defaults, &request.base_url)?;
    write(&versioned_manifest_path, &manifest_json)?;
    validate_platforms(
        manifest.resource_tracks(),
        &required_native_platforms,
        "resource",
        |name, track, expected| {
            let target = match expected {
                ArtifactPlatform::Native(target) => target,
                ArtifactPlatform::Any => TargetPlatform::DarwinArm64,
            };
            match manifest.select_latest(name, track, target) {
                Ok(selection) => Ok(selection.artifact.platform() == expected),
                Err(ResourcesError::NoInstallableArtifact { .. }) => Ok(false),
                Err(error) => Err(crate::ReleaseError::GeneratedManifestInvalid {
                    reason: error.to_string(),
                }),
            }
        },
    )?;

    let stable_manifest_path = request.stage.join(&request.stable_manifest_key);
    write(&stable_manifest_path, &manifest_json)?;

    write_publication_plan(
        &request.stage,
        &PublicationPlan {
            immutable_uploads,
            versioned_manifest: PublicationPlanObject::at(&request.versioned_manifest_key),
            stable_manifest: PublicationPlanObject::at(&request.stable_manifest_key),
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

// Before staging, check declared defaults against release records. After building
// the manifest, require an installable selection for every published track.
fn validate_platforms<'a>(
    tracks: impl Iterator<Item = (&'a ResourceName, &'a TrackName)>,
    required_native: &[ArtifactPlatform],
    subject: &str,
    mut available: impl FnMut(&ResourceName, &TrackName, ArtifactPlatform) -> crate::Result<bool>,
) -> crate::Result<()> {
    for (resource, track) in tracks {
        let (required, label) = if resource.as_str() == "composer" {
            (&[ArtifactPlatform::Any][..], "portable platform")
        } else {
            (required_native, "platform(s)")
        };
        let mut missing = Vec::new();
        for &platform in required {
            if !available(resource, track, platform)? {
                missing.push(platform.as_str());
            }
        }
        if !missing.is_empty() {
            return Err(crate::ReleaseError::GeneratedManifestInvalid {
                reason: format!(
                    "public stable manifest {subject} `{resource}` track `{track}` is missing required {label}: {}",
                    missing.join(", ")
                ),
            });
        }
    }
    Ok(())
}

fn validate_required_native_platforms(
    required_native_platforms: &[ArtifactPlatform],
) -> crate::Result<Vec<ArtifactPlatform>> {
    let platforms = required_native_platforms
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    if platforms.is_empty() {
        return Err(invalid_publication(
            "required-native-platform",
            "at least one required native platform must be configured",
        ));
    }
    if platforms.contains(&ArtifactPlatform::Any) {
        return Err(invalid_publication(
            "required-native-platform",
            "`any` is portable metadata, not a native publication platform",
        ));
    }

    Ok(platforms.into_iter().collect())
}

fn validate_publication_paths(
    request: &PublicationRequest,
    uploads: &[CandidateUpload],
) -> crate::Result<()> {
    let manifests = [
        (
            request.versioned_manifest_key.as_str(),
            "versioned manifest",
        ),
        (request.stable_manifest_key.as_str(), "stable manifest"),
    ];
    validate_unique(
        "object key",
        manifests.into_iter().chain(
            uploads
                .iter()
                .map(|upload| (upload.object_key.as_str(), upload.purpose)),
        ),
    )?;
    validate_unique(
        "local path",
        manifests
            .into_iter()
            .chain([("publication-plan.json", "publication plan")])
            .chain(
                uploads
                    .iter()
                    .map(|upload| (upload.local_path.as_str(), upload.purpose)),
            ),
    )
}

fn validate_unique<'a>(
    kind: &str,
    entries: impl Iterator<Item = (&'a str, &'static str)>,
) -> crate::Result<()> {
    let mut seen = BTreeMap::new();
    for (path, purpose) in entries {
        if let Some(existing) = seen.insert(path, purpose) {
            return Err(invalid_publication(
                path,
                format!("publication {kind} collides between `{existing}` and `{purpose}`"),
            ));
        }
    }
    Ok(())
}

fn load_release_record_files(
    root: &Utf8Path,
) -> crate::Result<BTreeMap<Utf8PathBuf, (ReleaseRecord, String)>> {
    // Path order determines manifest order. Retries also need the original bytes.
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
