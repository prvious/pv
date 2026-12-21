use crate::app::{AppBinary, read_app_manifest};
use crate::files::digest_and_size;
use crate::publication::{invalid_publication, stage_publication};
use camino::{Utf8Path, Utf8PathBuf};
use resources::app_update::{self, AppUpdateManifest};
use resources::{ReleaseChannel, TargetPlatform};

#[derive(Clone, Debug, clap::Args)]
pub struct AppPublicationRequest {
    #[arg(long)]
    pub source_binaries: Utf8PathBuf,
    #[arg(long)]
    pub candidate_records: Utf8PathBuf,
    #[arg(long)]
    pub stage: Utf8PathBuf,
    #[arg(long)]
    pub run_id: u64,
    #[arg(long)]
    pub base_url: String,
    #[arg(long)]
    pub current_app_manifest: Option<Utf8PathBuf>,
    #[arg(long, value_parser = app_update::parse_platform, value_delimiter = ',', required = true)]
    pub targets: Vec<TargetPlatform>,
    #[arg(long = "drop-platform", value_parser = app_update::parse_platform, value_delimiter = ',')]
    pub drop_platforms: Vec<TargetPlatform>,
}

pub fn stage_app_publication(request: &AppPublicationRequest) -> crate::Result<()> {
    let records = crate::app::load_app_release_records(&request.candidate_records)?;
    let run_id = request.run_id.to_string();
    if let Some(record) = records.iter().find(|record| record.build_run_id != run_id) {
        return Err(invalid_publication(
            &record.path,
            format!(
                "app release record came from run `{}`, expected `{run_id}`",
                record.build_run_id
            ),
        ));
    }
    let (manifest, candidate) =
        crate::app::generate_app_manifest(&records, &request.base_url, ReleaseChannel::Beta)?;
    validate_app_targets(&candidate, &request.targets)?;
    if let Some(path) = &request.current_app_manifest {
        let current = read_app_manifest(path, ReleaseChannel::Beta)?;
        validate_next_beta(&current, &candidate, path, &request.drop_platforms)?;
    }

    let mut files = Vec::new();
    for record in records {
        let record_key = format!("pv/records/{}/pv-{}.json", record.version, record.platform);
        files.extend([
            verified_binary(&request.source_binaries, record.binary)?,
            verified_binary(&request.source_binaries, record.helper)?,
            (record.path, record_key),
        ]);
    }
    stage_publication(&request.stage, "app", &files, &manifest)
}

pub(crate) fn validate_app_targets(
    manifest: &AppUpdateManifest,
    targets: &[TargetPlatform],
) -> crate::Result<()> {
    for &platform in targets {
        if manifest.asset(platform).is_none() {
            return Err(invalid_publication(
                "targets",
                format!("missing app and helper for {platform}"),
            ));
        }
    }
    if manifest.assets().len() != targets.len() {
        return Err(invalid_publication(
            "targets",
            "the app must contain exactly the configured targets",
        ));
    }
    Ok(())
}

fn validate_next_beta(
    current: &AppUpdateManifest,
    candidate: &AppUpdateManifest,
    path: &Utf8Path,
    drop_platforms: &[TargetPlatform],
) -> crate::Result<()> {
    if candidate.version() < current.version() {
        return Err(invalid_publication(
            path,
            format!(
                "candidate app {} is older than beta {}",
                candidate.version(),
                current.version()
            ),
        ));
    }
    if candidate.version() == current.version()
        && (candidate.minimum_pv_version() != current.minimum_pv_version()
            || candidate.assets() != current.assets())
    {
        return Err(invalid_publication(
            path,
            "app or helper changes require a new app version",
        ));
    }
    for previous in current.assets() {
        let platform = previous.platform();
        let Some(asset) = candidate.asset(platform) else {
            if drop_platforms.contains(&platform) {
                continue;
            }
            return Err(invalid_publication(
                path,
                format!(
                    "previously published target {platform} is missing from the release. Declare intentional removals in release/app.json"
                ),
            ));
        };
        let old = previous.helper();
        let new = asset.helper();
        if new.version() < old.version() || new.protocol_version() < old.protocol_version() {
            return Err(invalid_publication(
                path,
                format!("helper downgrade on {}", asset.platform()),
            ));
        }
        // An unchanged helper is bundled under the new app's directory. Its URL changes.
        if new.version() == old.version()
            && (new.protocol_version() != old.protocol_version()
                || new.download.sha256 != old.download.sha256
                || new.download.size != old.download.size)
        {
            return Err(invalid_publication(
                path,
                "an existing helper version must keep its published protocol, checksum, and size",
            ));
        }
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
