use crate::app::{AppBinary, AppReleaseRecord};
use crate::files::{
    copy_file, digest_and_size, ensure_immutable_target_absent, read_to_string, write,
};
use crate::publication::{PublicationPlanObject, write_publication_plan};
use crate::validation::artifact_url;
use camino::{Utf8Path, Utf8PathBuf};
use resources::app_update::{self, AppUpdateManifest};
use resources::{PvVersion, TargetPlatform};
use serde::Serialize;

const STABLE_APP_MANIFEST_KEY: &str = "pv-app-manifest.json";
const STABLE_INSTALLER_KEY: &str = "install.sh";

#[derive(Clone, Debug, clap::Args)]
pub struct AppPublicationRequest {
    #[arg(long)]
    pub source_binaries: Utf8PathBuf,
    #[arg(long)]
    pub candidate_records: Utf8PathBuf,
    #[arg(long)]
    pub stage: Utf8PathBuf,
    #[arg(long)]
    pub source_run_id: String,
    #[arg(long)]
    pub base_url: String,
    #[arg(long)]
    pub current_app_manifest: Option<Utf8PathBuf>,
    #[arg(long)]
    pub current_app_installer: Option<Utf8PathBuf>,
    /// Allow omitting a previously published platform. Repeat for each platform to drop.
    #[arg(long = "drop-platform", value_name = "PLATFORM", value_parser = app_update::parse_platform)]
    pub drop_platforms: Vec<TargetPlatform>,
}

#[derive(Serialize)]
struct AppPublicationPlan<'a> {
    immutable_uploads: Vec<PublicationPlanObject<'a>>,
    stable_app_manifest: PublicationPlanObject<'a>,
    stable_installer: PublicationPlanObject<'a>,
}

pub fn stage_app_publication(request: &AppPublicationRequest) -> crate::Result<()> {
    validate_source_run_id(&request.source_run_id)?;
    let records = crate::app::load_app_release_records(&request.candidate_records)?;
    validate_records_match_source_run(&records, &request.source_run_id)?;
    validate_candidate_against_current(&records, request)?;
    let (manifest, parsed) = crate::app::generate_app_manifest(&records, &request.base_url)?;
    let installer = crate::app::generate_app_installer_script(&parsed);

    // The record parser enforces canonical binary and helper keys under pv/<version>/,
    // and manifest generation rejects duplicate platforms. The generated record and
    // manifest keys use disjoint prefixes. Each local path is exactly its upload key.
    let mut files = Vec::new();
    for record in records {
        let record_key = format!(
            "pv/records/{}/{}/pv-{}.json",
            record.version,
            record.helper_version,
            record.platform.as_str()
        );
        let uploads = [
            verified_binary(&request.source_binaries, record.binary)?,
            verified_binary(&request.source_binaries, record.helper)?,
            (record.path, record_key),
        ];
        for (_, key) in &uploads {
            ensure_immutable_target_absent(key, &request.stage.join(key))?;
        }
        files.extend(uploads);
    }
    let versioned_manifest =
        versioned_generated_key(&request.source_run_id, STABLE_APP_MANIFEST_KEY);
    let versioned_installer = versioned_generated_key(&request.source_run_id, STABLE_INSTALLER_KEY);
    for key in [&versioned_manifest, &versioned_installer] {
        ensure_immutable_target_absent(key, &request.stage.join(key))?;
    }

    // No staging writes until all source files and immutable destinations pass.
    let mut immutable_uploads = Vec::new();
    for (source, key) in &files {
        copy_file(source, &request.stage.join(key))?;
        immutable_uploads.push(PublicationPlanObject::at(key));
    }
    for (key, content) in [
        (&versioned_manifest, &manifest),
        (&versioned_installer, &installer),
    ] {
        write(&request.stage.join(key), content)?;
        immutable_uploads.push(PublicationPlanObject::at(key));
    }
    write(&request.stage.join(STABLE_APP_MANIFEST_KEY), &manifest)?;
    write(&request.stage.join(STABLE_INSTALLER_KEY), &installer)?;

    write_publication_plan(
        &request.stage,
        &AppPublicationPlan {
            immutable_uploads,
            stable_app_manifest: PublicationPlanObject::at(STABLE_APP_MANIFEST_KEY),
            stable_installer: PublicationPlanObject::at(STABLE_INSTALLER_KEY),
        },
    )
}

fn validate_records_match_source_run(
    records: &[AppReleaseRecord],
    source_run_id: &str,
) -> crate::Result<()> {
    for record in records {
        if record.build_run_id != source_run_id {
            return Err(crate::ReleaseError::InvalidPublicationInput {
                path: record.path.to_string(),
                reason: format!(
                    "app release record build_run_id `{}` does not match source_run_id `{source_run_id}`",
                    record.build_run_id
                ),
            });
        }
    }

    Ok(())
}

fn validate_candidate_against_current(
    records: &[AppReleaseRecord],
    request: &AppPublicationRequest,
) -> crate::Result<()> {
    let current_app_manifest = request.current_app_manifest.as_deref();
    let current_app_installer = request.current_app_installer.as_deref();
    if current_app_manifest.is_none()
        && let Some(platform) = request.drop_platforms.first()
    {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: request.candidate_records.to_string(),
            reason: format!(
                "`--drop-platform {platform}` does not match a platform being dropped because there is no current app manifest"
            ),
        });
    }
    let Some(path) = current_app_manifest.or(current_app_installer) else {
        return Ok(());
    };
    let Some(first_record) = records.first() else {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: path.to_string(),
            reason: "current stable app metadata was provided but no candidate records were found"
                .to_string(),
        });
    };

    let manifest = current_app_manifest
        .map(current_stable_app_manifest)
        .transpose()?;
    let installer = current_app_installer
        .map(current_stable_app_installer_version)
        .transpose()?;
    let app = manifest.as_ref().map(AppUpdateManifest::version);
    let (current_version, source) = match (app, installer.as_ref()) {
        (Some(app), Some(installer)) if installer > app => (installer, "installer"),
        (Some(app), _) => (app, "app manifest"),
        (None, Some(installer)) => (installer, "installer"),
        (None, None) => return Ok(()),
    };

    let candidate_version = &first_record.version;
    if candidate_version < current_version {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: first_record.path.to_string(),
            reason: format!(
                "candidate app version `{candidate_version}` must not be older than current stable {source} `{current_version}`"
            ),
        });
    }
    if let Some(ref manifest) = manifest {
        validate_app_release_continuity(records, path, manifest, &request.drop_platforms)?;
        if candidate_version == current_version {
            validate_equal_version_helper_update(records, path, manifest, &request.base_url)?;
        }
    }

    Ok(())
}

fn validate_app_release_continuity(
    records: &[AppReleaseRecord],
    current_app_manifest: &Utf8Path,
    current_manifest: &AppUpdateManifest,
    drop_platforms: &[TargetPlatform],
) -> crate::Result<()> {
    let dropped_platforms = current_manifest
        .assets()
        .iter()
        .map(|asset| asset.platform())
        .filter(|platform| !records.iter().any(|record| record.platform == *platform))
        .collect::<Vec<_>>();
    if let Some(platform) = drop_platforms
        .iter()
        .find(|platform| !dropped_platforms.contains(platform))
    {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: current_app_manifest.to_string(),
            reason: format!("`--drop-platform {platform}` does not match a platform being dropped"),
        });
    }
    let missing_platforms = dropped_platforms
        .into_iter()
        .filter(|platform| !drop_platforms.contains(platform))
        .map(TargetPlatform::as_str)
        .collect::<Vec<_>>();
    if !missing_platforms.is_empty() {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: current_app_manifest.to_string(),
            reason: format!(
                "candidate app release omits {} from the current app manifest. Pass `--drop-platform <platform>` for each intentional removal",
                missing_platforms.join(", ")
            ),
        });
    }

    for record in records {
        let Some(current_asset) = current_manifest
            .assets()
            .iter()
            .find(|asset| asset.platform() == record.platform)
        else {
            continue;
        };
        let current_helper = current_asset.helper();
        if record.helper_version < *current_helper.version() {
            return Err(crate::ReleaseError::InvalidPublicationInput {
                path: record.path.to_string(),
                reason: format!(
                    "candidate helper version `{}` must not be older than current stable `{}`",
                    record.helper_version,
                    current_helper.version()
                ),
            });
        }
        if record.helper_version == *current_helper.version()
            && (record.helper_protocol_version != current_helper.protocol_version()
                || record.helper.sha256.as_str() != current_helper.download.sha256.as_str()
                || record.helper.size != current_helper.download.size)
        {
            return Err(crate::ReleaseError::InvalidPublicationInput {
                path: record.path.to_string(),
                reason: "an existing helper version must keep its published protocol, checksum, and size"
                    .to_string(),
            });
        }
    }

    Ok(())
}

fn validate_equal_version_helper_update(
    records: &[AppReleaseRecord],
    current_app_manifest: &Utf8Path,
    current_manifest: &AppUpdateManifest,
    base_url: &str,
) -> crate::Result<()> {
    if records.first().is_some_and(|record| {
        record.minimum_pv_version.as_str() != current_manifest.minimum_pv_version().as_str()
    }) {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: current_app_manifest.to_string(),
            reason: "equal-version app publication must preserve minimum_pv_version".to_string(),
        });
    }
    for record in records {
        let current_asset = current_manifest
            .select_platform(record.platform)
            .map_err(|error| crate::ReleaseError::InvalidPublicationInput {
                path: current_app_manifest.to_string(),
                reason: format!(
                    "current stable app manifest has no matching {} asset: {error}",
                    record.platform.as_str()
                ),
            })?;
        if record.binary.sha256.as_str() != current_asset.download.sha256.as_str()
            || record.binary.size != current_asset.download.size
            || current_asset.download.url != artifact_url(base_url, &record.binary.object_key)
        {
            return Err(crate::ReleaseError::InvalidPublicationInput {
                path: record.path.to_string(),
                reason: format!(
                    "equal-version app publication must preserve the current {} app asset",
                    record.platform.as_str()
                ),
            });
        }
        let current_helper = current_asset.helper();
        if record.helper_protocol_version != current_helper.protocol_version() {
            return Err(crate::ReleaseError::InvalidPublicationInput {
                path: record.path.to_string(),
                reason: "a helper protocol change requires a newer app version".to_string(),
            });
        }
        if record.helper_version == *current_helper.version()
            && current_helper.download.url != artifact_url(base_url, &record.helper.object_key)
        {
            return Err(crate::ReleaseError::InvalidPublicationInput {
                path: record.path.to_string(),
                reason: "an existing helper version must keep its published object key".to_string(),
            });
        }
    }

    Ok(())
}

fn current_stable_app_manifest(
    current_app_manifest: &Utf8Path,
) -> crate::Result<AppUpdateManifest> {
    let current_json = read_to_string(current_app_manifest)?;
    AppUpdateManifest::parse_strict(&current_json).map_err(|error| {
        crate::ReleaseError::InvalidPublicationInput {
            path: current_app_manifest.to_string(),
            reason: format!("failed to parse current stable app manifest: {error}"),
        }
    })
}

fn current_stable_app_installer_version(
    current_app_installer: &Utf8Path,
) -> crate::Result<PvVersion> {
    let installer = read_to_string(current_app_installer)?;
    let Some(version) = installer.lines().find_map(installer_version_line) else {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: current_app_installer.to_string(),
            reason: "current stable installer does not define PV_VERSION".to_string(),
        });
    };

    app_update::parse_version(version).map_err(|error| {
        crate::ReleaseError::InvalidPublicationInput {
            path: current_app_installer.to_string(),
            reason: format!("failed to parse current stable installer version: {error}"),
        }
    })
}

fn installer_version_line(line: &str) -> Option<&str> {
    let value = line.trim().strip_prefix("PV_VERSION=")?;
    value.strip_prefix('\'')?.strip_suffix('\'')
}

fn versioned_generated_key(source_run_id: &str, file_name: &str) -> String {
    format!("pv/manifests/runs/{source_run_id}/{file_name}")
}

fn validate_source_run_id(source_run_id: &str) -> crate::Result<()> {
    if source_run_id.is_empty()
        || !source_run_id.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        })
    {
        return Err(crate::ReleaseError::InvalidPublicationInput {
            path: "source-run-id".to_string(),
            reason: "source run id must be non-empty ASCII alphanumeric, dash, or underscore"
                .to_string(),
        });
    }

    Ok(())
}

fn verified_binary(root: &Utf8Path, binary: AppBinary) -> crate::Result<(Utf8PathBuf, String)> {
    let path = root.join(&binary.object_key);
    let (sha256, size) = digest_and_size(&path)?;
    if size != binary.size {
        return Err(crate::ReleaseError::SizeMismatch {
            path: path.to_string(),
            expected: binary.size,
            actual: size,
        });
    }
    if sha256 != binary.sha256.as_str() {
        return Err(crate::ReleaseError::ChecksumMismatch {
            path: path.to_string(),
            expected: binary.sha256.as_str().to_string(),
            actual: sha256,
        });
    }

    Ok((path, binary.object_key))
}
