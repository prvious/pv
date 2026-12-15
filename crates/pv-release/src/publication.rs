use crate::files::{copy_file, ensure_immutable_target_absent, json_files, matching_files, write};
use camino::{Utf8Path, Utf8PathBuf};
use resources::{ArtifactPlatform, ResourceName, ResourcesError, TargetPlatform, TrackName};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::defaults::ManifestDefaults;
use crate::record::{ReleaseRecord, load_revocation_records, map_release_records};

#[derive(Clone, Debug)]
pub struct PublicationRequest {
    pub source_archives: Utf8PathBuf,
    pub candidate_records: Utf8PathBuf,
    pub published_records: Utf8PathBuf,
    pub published_revocations: Utf8PathBuf,
    pub defaults: Utf8PathBuf,
    pub stage: Utf8PathBuf,
    pub base_url: String,
    pub versioned_manifest_key: String,
    pub stable_manifest_key: String,
    pub required_native_platforms: Vec<ArtifactPlatform>,
}

#[derive(Debug)]
struct ReleaseRecordFile {
    path: Utf8PathBuf,
    record: ReleaseRecord,
    json: String,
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

struct CandidatePublication {
    source_archive: Utf8PathBuf,
    source_record: Utf8PathBuf,
    archive_local_path: Utf8PathBuf,
    archive_object_key: String,
    record_object_key: String,
    record_already_published: bool,
}

pub fn prepare_publication(request: &PublicationRequest) -> crate::Result<()> {
    validate_publication_key(&request.versioned_manifest_key)?;
    validate_publication_key(&request.stable_manifest_key)?;
    validate_stable_manifest_key(&request.stable_manifest_key)?;
    let required_native_platforms =
        validate_required_native_platforms(&request.required_native_platforms)?;

    let candidate_records = load_release_record_files(&request.candidate_records)?;
    let published_records = load_release_record_files(&request.published_records)?;
    let published_by_path = published_records
        .iter()
        .map(|record_file| (record_file.path.as_path(), record_file.json.as_str()))
        .collect::<BTreeMap<_, _>>();

    let defaults = ManifestDefaults::load(&request.defaults)?;
    let mut candidates = Vec::new();
    for candidate in &candidate_records {
        let record_relative_path = record_relative_path(candidate.record.object_key())?;
        let record_object_key = format!("records/{record_relative_path}");
        let published_path = request.published_records.join(&record_relative_path);
        let published_json = published_by_path.get(published_path.as_path()).copied();
        if let Some(published_json) = published_json
            && published_json != candidate.json
        {
            return Err(crate::ReleaseError::ImmutablePublicationObjectExists {
                key: record_object_key,
            });
        }

        let archive_name = archive_name(candidate.record.object_key())?;
        let source_archive = find_source_archive(&request.source_archives, archive_name)?;
        candidate.record.verify_archive(&source_archive)?;

        let archive_local_path = Utf8PathBuf::from("archives").join(candidate.record.object_key());
        let archive_object_key = candidate.record.object_key().to_string();

        candidates.push(CandidatePublication {
            source_archive,
            source_record: candidate.path.clone(),
            archive_local_path,
            archive_object_key,
            record_object_key,
            record_already_published: published_json.is_some(),
        });
    }

    validate_publication_paths(request, &candidates)?;
    let mut platforms = BTreeMap::new();
    for file in published_records.iter().chain(&candidate_records) {
        let record = &file.record;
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
    stage_immutable_uploads(request, &candidates)?;
    let versioned_manifest_path = request.stage.join(&request.versioned_manifest_key);
    ensure_immutable_target_absent(&request.versioned_manifest_key, &versioned_manifest_path)?;
    // The manifest lists new records in staged path order, then published records.
    // Read the staged copies, excluding retries, and check identities across both sets.
    let mut paths = candidates
        .iter()
        .filter(|candidate| !candidate.record_already_published)
        .map(|candidate| request.stage.join(&candidate.record_object_key))
        .collect::<Vec<_>>();
    paths.sort();
    paths.extend(published_records.into_iter().map(|file| file.path));
    let records = map_release_records(paths, |_, record, _| record)?;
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
                Ok(selection) => Ok(selection.artifact().platform() == expected),
                Err(ResourcesError::NoInstallableArtifact { .. }) => Ok(false),
                Err(error) => Err(crate::ReleaseError::GeneratedManifestInvalid {
                    reason: error.to_string(),
                }),
            }
        },
    )?;

    let stable_manifest_path = request.stage.join(&request.stable_manifest_key);
    write(&stable_manifest_path, &manifest_json)?;

    write_publication_plan(&request.stage, &publication_plan(request, &candidates))
}

pub(crate) fn write_publication_plan(stage: &Utf8Path, plan: &impl Serialize) -> crate::Result<()> {
    let plan_json = serde_json::to_string_pretty(plan).map_err(|error| {
        crate::ReleaseError::InvalidPublicationInput {
            path: stage.to_string(),
            reason: error.to_string(),
        }
    })?;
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
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: "required-native-platform".to_string(),
            reason: "at least one required native platform must be configured".to_string(),
        });
    }
    if platforms.contains(&ArtifactPlatform::Any) {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: "required-native-platform".to_string(),
            reason: "`any` is portable metadata, not a native publication platform".to_string(),
        });
    }

    Ok(platforms.into_iter().collect())
}

fn validate_publication_paths(
    request: &PublicationRequest,
    candidates: &[CandidatePublication],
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
        manifests
            .into_iter()
            .chain(candidates.iter().flat_map(|candidate| {
                [
                    (candidate.archive_object_key.as_str(), "candidate archive"),
                    (
                        candidate.record_object_key.as_str(),
                        "candidate release record",
                    ),
                ]
            })),
    )?;
    validate_unique(
        "local path",
        manifests
            .into_iter()
            .chain([("publication-plan.json", "publication plan")])
            .chain(candidates.iter().flat_map(|candidate| {
                [
                    (candidate.archive_local_path.as_str(), "candidate archive"),
                    (
                        candidate.record_object_key.as_str(),
                        "candidate release record",
                    ),
                ]
            })),
    )
}

fn validate_unique<'a>(
    kind: &str,
    entries: impl Iterator<Item = (&'a str, &'static str)>,
) -> crate::Result<()> {
    let mut seen = BTreeMap::new();
    for (path, purpose) in entries {
        if let Some(existing) = seen.insert(path, purpose) {
            return Err(crate::ReleaseError::InvalidPublicationInput {
                path: path.to_string(),
                reason: format!("publication {kind} collides between `{existing}` and `{purpose}`"),
            });
        }
    }
    Ok(())
}

fn stage_immutable_uploads(
    request: &PublicationRequest,
    candidates: &[CandidatePublication],
) -> crate::Result<()> {
    for candidate in candidates {
        let archive_stage_path = request.stage.join(&candidate.archive_local_path);
        ensure_immutable_target_absent(&candidate.archive_object_key, &archive_stage_path)?;
        copy_file(&candidate.source_archive, &archive_stage_path)?;

        let record_stage_path = request.stage.join(&candidate.record_object_key);
        ensure_immutable_target_absent(&candidate.record_object_key, &record_stage_path)?;
        copy_file(&candidate.source_record, &record_stage_path)?;
    }

    Ok(())
}

fn publication_plan<'a>(
    request: &'a PublicationRequest,
    candidates: &'a [CandidatePublication],
) -> PublicationPlan<'a> {
    let immutable_uploads = candidates
        .iter()
        .flat_map(|candidate| {
            [
                PublicationPlanObject {
                    local_path: candidate.archive_local_path.as_str(),
                    object_key: &candidate.archive_object_key,
                },
                PublicationPlanObject::at(&candidate.record_object_key),
            ]
        })
        .collect::<Vec<_>>();

    PublicationPlan {
        immutable_uploads,
        versioned_manifest: PublicationPlanObject::at(&request.versioned_manifest_key),
        stable_manifest: PublicationPlanObject::at(&request.stable_manifest_key),
    }
}

fn load_release_record_files(root: &Utf8Path) -> crate::Result<Vec<ReleaseRecordFile>> {
    map_release_records(json_files(root)?, |path, record, json| ReleaseRecordFile {
        path,
        record,
        json,
    })
}

fn find_source_archive(source_root: &Utf8Path, archive_name: &str) -> crate::Result<Utf8PathBuf> {
    let matches = matching_files(source_root, |path| path.file_name() == Some(archive_name))?;
    let reason = match matches.as_slice() {
        [] => format!("missing source archive `{archive_name}`"),
        [path] => return Ok(path.clone()),
        paths => format!(
            "found {} source archives named `{archive_name}`",
            paths.len()
        ),
    };
    Err(crate::ReleaseError::InvalidPublicationInput {
        path: source_root.to_string(),
        reason,
    })
}

fn archive_name(object_key: &str) -> crate::Result<&str> {
    Utf8Path::new(object_key).file_name().ok_or_else(|| {
        crate::ReleaseError::InvalidPublicationInput {
            path: object_key.to_string(),
            reason: "object key must end with an archive file name".to_string(),
        }
    })
}

fn record_relative_path(archive_object_key: &str) -> crate::Result<String> {
    let Some(prefix) = archive_object_key.strip_suffix(".tar.gz") else {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: archive_object_key.to_string(),
            reason: "archive object key must end with `.tar.gz`".to_string(),
        });
    };

    Ok(format!("{prefix}.json"))
}

fn validate_publication_key(value: &str) -> crate::Result<()> {
    let candidate = Utf8Path::new(value);
    if !candidate.is_absolute()
        && !value.is_empty()
        && !value.contains('\\')
        && !value.split('/').any(str::is_empty)
        && !candidate
            .components()
            .any(|component| matches!(component.as_str(), "." | ".."))
    {
        Ok(())
    } else {
        Err(crate::ReleaseError::InvalidPublicationInput {
            path: value.to_string(),
            reason: "object key must be a safe relative path".to_string(),
        })
    }
}

fn validate_stable_manifest_key(value: &str) -> crate::Result<()> {
    if value == "manifest.json" {
        Ok(())
    } else {
        Err(crate::ReleaseError::InvalidPublicationInput {
            path: value.to_string(),
            reason: "stable manifest key must be `manifest.json`".to_string(),
        })
    }
}
