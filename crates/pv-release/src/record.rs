use crate::archive::{ArchiveValidation, invalid_archive, validate_archive};
use crate::files::{json_files, read_to_string, write};
use crate::validation::{
    non_empty, validate_https_url, validate_legal_files, validate_object_key, validate_provenance,
    validate_relative_path,
};
use camino::{Utf8Path, Utf8PathBuf};
use resources::php_extensions::{PhpExtensionLoadKind, valid_extension_name};
use resources::{
    ArtifactPlatform, ArtifactVersion, PHP_EXTENSION_METADATA_PATH, PublishedAt, PvVersion,
    ResourceName, ResourcesError, Sha256Digest, TrackName,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct ReleaseRecord {
    pub(crate) resource: ResourceName,
    pub(crate) track: TrackName,
    pub(crate) upstream_version: String,
    pub(crate) pv_build_revision: String,
    pub(crate) platform: ArtifactPlatform,
    pub(crate) artifact_version: ArtifactVersion,
    object_key: String,
    pub(crate) sha256: Sha256Digest,
    pub(crate) size: u64,
    pub(crate) published_at_raw: String,
    pub(crate) minimum_pv_version: PvVersion,
    license_files: Vec<String>,
    notice_files: Vec<String>,
    php_extensions: Vec<PhpExtensionRecord>,
    provenance: Provenance,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct PhpExtensionRecord {
    pub(crate) name: String,
    pub(crate) load_kind: String,
    pub(crate) path: String,
}

#[derive(Debug)]
pub struct RevocationRecord {
    resource: ResourceName,
    track: TrackName,
    artifact_version: ArtifactVersion,
    platform: ArtifactPlatform,
    pub(crate) reason: String,
    pub(crate) revoked_at_raw: String,
    revoked_at: PublishedAt,
    pub(crate) replacement_artifact_version: Option<ArtifactVersion>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseRecordJson {
    pub(crate) resource: String,
    pub(crate) track: String,
    pub(crate) upstream_version: String,
    pub(crate) pv_build_revision: String,
    pub(crate) artifact_version: String,
    pub(crate) platform: String,
    pub(crate) object_key: String,
    pub(crate) sha256: String,
    pub(crate) size: u64,
    pub(crate) published_at: String,
    pub(crate) minimum_pv_version: String,
    pub(crate) license_files: Vec<String>,
    #[serde(default)]
    pub(crate) notice_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) php_extensions: Vec<PhpExtensionRecord>,
    pub(crate) provenance: Provenance,
}

/// Common release inputs. Resource records can also name additional source archives.
#[derive(Clone, Debug, clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename = "AppReleaseProvenance")]
pub struct BuildProvenance {
    #[arg(long)]
    pub source_url: String,
    #[arg(long)]
    pub source_sha256: String,
    #[arg(long)]
    pub recipe: String,
    #[arg(long)]
    pub pv_commit: String,
    #[arg(long)]
    pub build_run_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provenance {
    pub(crate) source_url: String,
    pub(crate) source_sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) source_inputs: Vec<SourceInput>,
    pub(crate) recipe: String,
    pub(crate) pv_commit: String,
    pub(crate) build_run_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceInput {
    pub(crate) name: String,
    pub(crate) source_url: String,
    pub(crate) source_sha256: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRevocationRecord {
    resource: String,
    track: String,
    artifact_version: String,
    platform: String,
    reason: String,
    revoked_at: String,
    replacement_artifact_version: Option<String>,
}

impl ReleaseRecordJson {
    pub(crate) fn write(self, path: &Utf8Path) -> crate::Result<()> {
        let json = self.to_json(path)?;
        ReleaseRecord::validate(path, self)?;
        write(path, &json)
    }

    pub(crate) fn to_json(&self, path: &Utf8Path) -> crate::Result<String> {
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|error| invalid_release(path, error.to_string()))?;
        json.push('\n');
        Ok(json)
    }
}

impl ReleaseRecord {
    pub fn from_json(path: &Utf8Path, json: &str) -> crate::Result<Self> {
        let raw: ReleaseRecordJson =
            serde_json::from_str(json).map_err(|error| invalid_release(path, error.to_string()))?;

        Self::validate(path, raw)
    }

    fn validate(path: &Utf8Path, raw: ReleaseRecordJson) -> crate::Result<Self> {
        let expected_artifact_version =
            format!("{}-{}", raw.upstream_version, raw.pv_build_revision);
        if raw.artifact_version != expected_artifact_version {
            return Err(invalid_release(
                path,
                format!(
                    "artifact_version `{}` must equal `{expected_artifact_version}`",
                    raw.artifact_version
                ),
            ));
        }

        if raw.license_files.is_empty() {
            return Err(invalid_release(path, "license_files must not be empty"));
        }
        validate_legal_files(&raw.license_files, &raw.notice_files)
            .map_err(|reason| invalid_release(path, reason))?;
        validate_object_key_layout(path, &raw)?;
        let resource = ResourceName::new(raw.resource)
            .map_err(|error| invalid_release_identity(path, "resource", error))?;
        validate_php_extensions(path, &resource, &raw.php_extensions)?;
        raw.provenance.validate(path)?;

        Ok(Self {
            resource,
            track: TrackName::new(raw.track)
                .map_err(|error| invalid_release_identity(path, "track", error))?,
            upstream_version: non_empty("upstream_version", raw.upstream_version)
                .map_err(|reason| invalid_release(path, reason))?,
            pv_build_revision: non_empty("pv_build_revision", raw.pv_build_revision)
                .map_err(|reason| invalid_release(path, reason))?,
            platform: ArtifactPlatform::new(&raw.platform)
                .map_err(|error| invalid_release_identity(path, "platform", error))?,
            artifact_version: ArtifactVersion::new(raw.artifact_version)
                .map_err(|error| invalid_release_identity(path, "artifact_version", error))?,
            object_key: raw.object_key,
            sha256: Sha256Digest::new(raw.sha256)
                .map_err(|error| invalid_release_identity(path, "sha256", error))?,
            size: raw.size,
            published_at_raw: {
                PublishedAt::parse(&raw.published_at)
                    .map_err(|error| invalid_release_identity(path, "published_at", error))?;
                raw.published_at
            },
            minimum_pv_version: PvVersion::parse(raw.minimum_pv_version)
                .map_err(|error| invalid_release_identity(path, "minimum_pv_version", error))?,
            license_files: raw.license_files,
            notice_files: raw.notice_files,
            php_extensions: raw.php_extensions,
            provenance: raw.provenance,
        })
    }

    fn manifest_key(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.resource, self.track, self.upstream_version, self.pv_build_revision, self.platform
        )
    }

    pub fn object_key(&self) -> &str {
        &self.object_key
    }

    pub fn provenance(&self) -> &Provenance {
        &self.provenance
    }

    pub fn php_extensions(&self) -> &[PhpExtensionRecord] {
        &self.php_extensions
    }

    pub fn verify_archive(&self, path: &Utf8Path) -> crate::Result<ArchiveValidation> {
        let validation = validate_archive(path, &self.license_files, &self.notice_files)?;
        if self.sha256.as_str() != validation.sha256 {
            return Err(crate::ReleaseError::ChecksumMismatch {
                path: path.to_string(),
                expected: self.sha256.as_str().to_string(),
                actual: validation.sha256,
            });
        }

        if self.size != validation.size {
            return Err(crate::ReleaseError::SizeMismatch {
                path: path.to_string(),
                expected: self.size,
                actual: validation.size,
            });
        }

        if self.php_extensions.is_empty() {
            return Ok(validation);
        }
        let invalid = |reason| invalid_archive(path, reason);
        for extension in &self.php_extensions {
            let expected = format!("{}/{}", validation.root(), extension.path);
            if !validation.regular_files().contains(&expected) {
                return Err(invalid(format!(
                    "missing advertised PHP extension module `{}`",
                    extension.path
                )));
            }
        }
        let metadata_path = format!("{}/{}", validation.root(), PHP_EXTENSION_METADATA_PATH);
        if !validation.regular_files().contains(&metadata_path) {
            return Err(invalid(format!(
                "missing PHP extension metadata `{PHP_EXTENSION_METADATA_PATH}` for advertised PHP extensions"
            )));
        }

        let metadata = validation.read_regular_file_to_string(&metadata_path)?;
        let archive_extensions = serde_json::from_str::<Vec<PhpExtensionRecord>>(&metadata)
            .map_err(|error| {
                invalid(format!(
                    "invalid PHP extension metadata `{PHP_EXTENSION_METADATA_PATH}`: {error}"
                ))
            })?;
        if php_extension_catalog(&archive_extensions) != php_extension_catalog(&self.php_extensions)
        {
            return Err(invalid(format!(
                "PHP extension metadata `{PHP_EXTENSION_METADATA_PATH}` does not match release record php_extensions"
            )));
        }

        Ok(validation)
    }
}

impl RevocationRecord {
    pub fn from_json(path: &Utf8Path, json: &str) -> crate::Result<Self> {
        let raw: RawRevocationRecord = serde_json::from_str(json)
            .map_err(|error| invalid_revocation(path, error.to_string()))?;
        if raw.reason.trim().is_empty() {
            return Err(invalid_revocation(path, "reason must not be empty"));
        }

        Ok(Self {
            resource: ResourceName::new(raw.resource)
                .map_err(|error| invalid_revocation_identity(path, "resource", error))?,
            track: TrackName::new(raw.track)
                .map_err(|error| invalid_revocation_identity(path, "track", error))?,
            artifact_version: ArtifactVersion::new(raw.artifact_version)
                .map_err(|error| invalid_revocation_identity(path, "artifact_version", error))?,
            platform: ArtifactPlatform::new(&raw.platform)
                .map_err(|error| invalid_revocation_identity(path, "platform", error))?,
            reason: raw.reason,
            revoked_at: PublishedAt::parse(&raw.revoked_at)
                .map_err(|error| invalid_revocation_identity(path, "revoked_at", error))?,
            revoked_at_raw: raw.revoked_at,
            replacement_artifact_version: raw
                .replacement_artifact_version
                .map(ArtifactVersion::new)
                .transpose()
                .map_err(|error| {
                    invalid_revocation_identity(path, "replacement_artifact_version", error)
                })?,
        })
    }

    pub fn target_key(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.resource, self.track, self.artifact_version, self.platform
        )
    }

    pub fn replacement_key(&self) -> Option<String> {
        self.replacement_artifact_version
            .as_ref()
            .map(|replacement| {
                format!(
                    "{}:{}:{}:{}",
                    self.resource, self.track, replacement, self.platform
                )
            })
    }
}

impl Provenance {
    fn validate(&self, path: &Utf8Path) -> crate::Result<()> {
        validate_https_url("source_url", &self.source_url)
            .map_err(|reason| invalid_release(path, reason))?;
        Sha256Digest::new(self.source_sha256.clone())
            .map_err(|error| invalid_release_identity(path, "source_sha256", error))?;
        let mut source_input_names = BTreeSet::new();
        for source_input in &self.source_inputs {
            source_input.validate(path)?;
            if !source_input_names.insert(&source_input.name) {
                return Err(invalid_release(
                    path,
                    format!("duplicate source input `{}`", source_input.name),
                ));
            }
        }
        validate_provenance(&self.recipe, &self.pv_commit, &self.build_run_id)
            .map_err(|reason| invalid_release(path, reason))
    }
}

impl SourceInput {
    fn validate(&self, path: &Utf8Path) -> crate::Result<()> {
        validate_source_input_name(path, &self.name)?;
        validate_https_url("source_inputs.source_url", &self.source_url)
            .map_err(|reason| invalid_release(path, reason))?;
        Sha256Digest::new(self.source_sha256.clone()).map_err(|error| {
            invalid_release_identity(path, "source_inputs.source_sha256", error)
        })?;

        Ok(())
    }
}

pub fn load_release_records(root: &Utf8Path) -> crate::Result<Vec<ReleaseRecord>> {
    map_release_records(json_files(root)?, |_, record, _| record)
}

pub(crate) fn map_release_records<T>(
    paths: impl IntoIterator<Item = Utf8PathBuf>,
    map: impl Fn(Utf8PathBuf, ReleaseRecord, String) -> T,
) -> crate::Result<Vec<T>> {
    let mut records = Vec::new();
    let mut seen = BTreeSet::new();

    for path in paths {
        let json = read_to_string(&path)?;
        let record = ReleaseRecord::from_json(&path, &json)?;
        let identity = record.manifest_key();
        if !seen.insert(identity.clone()) {
            return Err(crate::ReleaseError::DuplicateArtifactIdentity { identity });
        }
        records.push(map(path, record, json));
    }

    Ok(records)
}

pub fn load_revocation_records(root: &Utf8Path) -> crate::Result<Vec<RevocationRecord>> {
    let mut records = Vec::<RevocationRecord>::new();
    let mut seen = BTreeMap::<_, usize>::new();

    for path in json_files(root)? {
        let record = RevocationRecord::from_json(&path, &read_to_string(&path)?)?;
        let identity = record.target_key();
        if let Some(&index) = seen.get(&identity) {
            let previous = &records[index];
            // Compare instants, but preserve the original offset in the manifest.
            return Err(
                if previous.reason == record.reason
                    && previous.revoked_at == record.revoked_at
                    && previous.replacement_artifact_version == record.replacement_artifact_version
                {
                    crate::ReleaseError::DuplicateRevocation { identity }
                } else {
                    crate::ReleaseError::ConflictingRevocation { identity }
                },
            );
        }
        seen.insert(identity, records.len());
        records.push(record);
    }

    Ok(records)
}

fn validate_php_extensions(
    path: &Utf8Path,
    resource: &ResourceName,
    extensions: &[PhpExtensionRecord],
) -> crate::Result<()> {
    if !extensions.is_empty() && !resource.is_php_pair_member() {
        return Err(invalid_release(
            path,
            "php_extensions are only supported on php or frankenphp artifacts",
        ));
    }

    let mut names = BTreeSet::new();
    for PhpExtensionRecord {
        name,
        load_kind,
        path: module_path,
    } in extensions
    {
        if !valid_extension_name(name) {
            return Err(invalid_release(
                path,
                format!("php_extensions contains invalid extension `{name}`"),
            ));
        }
        if PhpExtensionLoadKind::parse(load_kind).is_none() {
            return Err(invalid_release(
                path,
                format!("php_extensions contains invalid load kind `{load_kind}`"),
            ));
        }
        validate_relative_path("php_extensions.path", module_path)
            .map_err(|reason| invalid_release(path, reason))?;
        if !names.insert(name) {
            return Err(invalid_release(
                path,
                format!("php_extensions contains duplicate extension `{name}`"),
            ));
        }
    }
    Ok(())
}

fn php_extension_catalog(extensions: &[PhpExtensionRecord]) -> Vec<&PhpExtensionRecord> {
    let mut catalog: Vec<_> = extensions.iter().collect();
    catalog.sort_unstable();
    catalog
}

fn validate_object_key_layout(path: &Utf8Path, raw: &ReleaseRecordJson) -> crate::Result<()> {
    let ReleaseRecordJson {
        resource,
        track,
        artifact_version,
        platform,
        ..
    } = raw;
    let expected = format!(
        "resources/{resource}/{track}/{artifact_version}/{platform}/{resource}-{artifact_version}-{platform}.tar.gz"
    );
    validate_object_key("object_key", &raw.object_key, expected)
        .map_err(|reason| invalid_release(path, reason))
}

fn validate_source_input_name(path: &Utf8Path, value: &str) -> crate::Result<()> {
    non_empty("source_inputs.name", value).map_err(|reason| invalid_release(path, reason))?;
    if value
        .bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    {
        Ok(())
    } else {
        Err(invalid_release(
            path,
            format!("source_inputs.name contains invalid value `{value}`"),
        ))
    }
}

fn invalid_release(path: &Utf8Path, reason: impl Into<String>) -> crate::ReleaseError {
    crate::ReleaseError::InvalidReleaseRecord {
        path: path.to_string(),
        reason: reason.into(),
    }
}

fn invalid_revocation(path: &Utf8Path, reason: impl Into<String>) -> crate::ReleaseError {
    crate::ReleaseError::InvalidRevocationRecord {
        path: path.to_string(),
        reason: reason.into(),
    }
}

fn invalid_release_identity(
    path: &Utf8Path,
    field: &str,
    error: ResourcesError,
) -> crate::ReleaseError {
    invalid_release(path, format!("invalid {field}: {error}"))
}

fn invalid_revocation_identity(
    path: &Utf8Path,
    field: &str,
    error: ResourcesError,
) -> crate::ReleaseError {
    invalid_revocation(path, format!("invalid {field}: {error}"))
}
