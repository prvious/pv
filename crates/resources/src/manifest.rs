use crate::error::{ResourcesError, Result};
use crate::http::parse_https_url;
use crate::identity::{
    ArtifactVersion, PublishedAt, PvVersion, ResourceName, Sha256Digest, TrackName, TrackSelector,
};
use crate::php_extensions::{PhpExtensionLoadKind, validate_extension_path};
use crate::platform::{ArtifactPlatform, TargetPlatform};
use crate::registry;
use serde::Deserialize;
use serde_json::value::RawValue;
use state::ReleaseChannel;
use std::collections::{BTreeMap, BTreeSet};

const SUPPORTED_SCHEMA_VERSION: u64 = 1;

#[derive(Debug)]
pub struct ArtifactManifest {
    resources: Vec<ManifestResource>,
    warnings: Vec<String>,
}

#[derive(Debug)]
struct ManifestResource {
    name: ResourceName,
    default_track: TrackName,
    tracks: Vec<ManifestTrack>,
}

#[derive(Debug)]
struct ManifestTrack {
    name: TrackName,
    artifacts: Vec<ManifestArtifact>,
    blocked_artifacts: Vec<BlockedArtifact>,
}

#[derive(Debug)]
struct BlockedArtifact {
    metadata: ManifestArtifactMetadata,
    minimum_pv_version: PvVersion,
    current_pv_version: PvVersion,
}

#[derive(Debug, Clone)]
pub struct ManifestArtifactMetadata {
    artifact_version: ArtifactVersion,
    platform: ArtifactPlatform,
    published_at: PublishedAt,
    revocation_state: RevocationState,
}

impl ManifestArtifactMetadata {
    pub fn artifact_version(&self) -> &ArtifactVersion {
        &self.artifact_version
    }

    pub fn revocation_state(&self) -> &RevocationState {
        &self.revocation_state
    }
}

#[derive(Debug, Clone)]
pub struct ManifestArtifact {
    resource_name: ResourceName,
    track: TrackName,
    metadata: ManifestArtifactMetadata,
    upstream_version: String,
    url: String,
    sha256: Sha256Digest,
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevocationState {
    Active,
    Revoked { reason: String },
}

#[derive(Debug, Clone, Copy)]
pub struct ManifestSelection<'a> {
    pub artifact: &'a ManifestArtifact,
    pub revoked_latest: Option<&'a ManifestArtifactMetadata>,
}

#[derive(Debug, Deserialize)]
struct RawManifest<'a> {
    schema_version: u64,
    channel: String,
    minimum_pv_version: String,
    #[serde(borrow)]
    resources: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawResourceName {
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawResource<'a> {
    name: String,
    default_track: String,
    #[serde(borrow)]
    tracks: Vec<RawTrack<'a>>,
}

#[derive(Debug, Deserialize)]
struct RawTrack<'a> {
    name: String,
    #[serde(borrow)]
    artifacts: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawPlatform {
    platform: String,
}

#[derive(Deserialize)]
struct RawArtifactCompatibility {
    artifact_version: String,
    minimum_pv_version: Option<String>,
    published_at: String,
    #[serde(default)]
    revoked: bool,
    revocation_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawArtifact {
    #[serde(rename = "platform")]
    _platform: String,
    #[serde(rename = "artifact_version")]
    _artifact_version: String,
    upstream_version: String,
    #[serde(rename = "pv_build_revision")]
    _pv_build_revision: String,
    url: String,
    sha256: String,
    size: u64,
    #[serde(rename = "published_at")]
    _published_at: String,
    #[serde(rename = "minimum_pv_version")]
    _minimum_pv_version: Option<String>,
    #[serde(default)]
    php_extensions: Vec<RawManifestPhpExtension>,
    #[serde(default, rename = "revoked")]
    _revoked: bool,
    #[serde(rename = "revocation_reason")]
    _revocation_reason: Option<String>,
    #[serde(default, rename = "provenance")]
    _provenance: Option<RawProvenance>,
}

#[derive(Debug, Deserialize)]
struct RawManifestPhpExtension {
    name: String,
    load_kind: String,
    path: String,
}

#[derive(Debug, Deserialize)]
struct RawProvenance {
    #[serde(default, rename = "source_url")]
    _source_url: Option<String>,
    #[serde(default, rename = "source_sha256")]
    _source_sha256: Option<String>,
    #[serde(default, rename = "source_inputs")]
    _source_inputs: Vec<RawSourceInput>,
    #[serde(default, rename = "recipe")]
    _recipe: Option<String>,
    #[serde(default, rename = "pv_commit")]
    _pv_commit: Option<String>,
    #[serde(default, rename = "build_run_id")]
    _build_run_id: Option<String>,
    #[serde(default, rename = "build_timestamp")]
    _build_timestamp: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawSourceInput {
    #[serde(default, rename = "name")]
    _name: Option<String>,
    #[serde(default, rename = "source_url")]
    _source_url: Option<String>,
    #[serde(default, rename = "source_sha256")]
    _source_sha256: Option<String>,
}

// An unknown platform can have an unfamiliar body. Read only its name until we know it.
pub(super) fn read_platform<T>(
    entry: &RawValue,
    path: &str,
    warnings: &mut Vec<String>,
    parse: fn(&str) -> Result<T>,
) -> serde_json::Result<Option<T>> {
    let RawPlatform { platform } = serde_json::from_str(entry.get())?;
    let Ok(known) = parse(&platform) else {
        warnings.push(format!(
            "skipping unknown platform `{platform}` at `{path}`"
        ));
        return Ok(None);
    };
    Ok(Some(known))
}

pub(super) fn read_json<'de, T: Deserialize<'de>>(
    json: &'de str,
    path: &str,
    warnings: &mut Vec<String>,
) -> serde_json::Result<T> {
    let mut deserializer = serde_json::Deserializer::from_str(json);
    let value = serde_ignored::deserialize(&mut deserializer, |field| {
        warnings.push(format!("ignoring unknown field `{path}.{field}`"));
    })?;
    deserializer.end()?;
    Ok(value)
}

impl From<serde_json::Error> for ResourcesError {
    fn from(error: serde_json::Error) -> Self {
        Self::InvalidManifest {
            reason: error.to_string(),
        }
    }
}

impl ArtifactManifest {
    pub fn parse(json: &str) -> Result<Self> {
        Self::parse_for_channel(json, ReleaseChannel::Stable)
    }

    pub fn parse_for_channel(json: &str, channel: ReleaseChannel) -> Result<Self> {
        Self::parse_for_version(json, channel, &PvVersion::current()?)
    }

    /// Select resources as the app that will use the catalog after promotion.
    pub fn parse_for_version(
        json: &str,
        channel: ReleaseChannel,
        version: &PvVersion,
    ) -> Result<Self> {
        Self::parse_metadata(json, Some(version), channel)
    }

    /// Validates a manifest for publication independently of the publishing tool's version.
    pub fn parse_strict(json: &str) -> Result<Self> {
        Self::parse_strict_for_channel(json, ReleaseChannel::Stable)
    }

    pub fn parse_strict_for_channel(json: &str, channel: ReleaseChannel) -> Result<Self> {
        let manifest = Self::parse_metadata(json, None, channel)?;
        if let Some(warning) = manifest.warnings.first() {
            return Err(ResourcesError::InvalidManifest {
                reason: warning.clone(),
            });
        }
        Ok(manifest)
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn select_latest(
        &self,
        resource: &ResourceName,
        track: &TrackName,
        target: TargetPlatform,
    ) -> Result<ManifestSelection<'_>> {
        let resource = self.resource(resource)?;
        let track = resource.track(track.as_str())?;

        track.select_latest(resource.name.as_str(), target)
    }

    pub fn artifacts(&self) -> impl Iterator<Item = &ManifestArtifact> {
        self.resources
            .iter()
            .flat_map(|resource| &resource.tracks)
            .flat_map(|track| &track.artifacts)
    }

    pub fn select_php_pair(
        &self,
        track: &TrackName,
        target: TargetPlatform,
    ) -> Result<[ManifestSelection<'_>; 2]> {
        let php = self
            .resource(&ResourceName::new("php")?)?
            .track(track.as_str())?;
        let frankenphp = self
            .resource(&ResourceName::new("frankenphp")?)?
            .track(track.as_str())?;
        let php_patches = php.php_patches("php", target)?;
        let frankenphp_patches = frankenphp.php_patches("frankenphp", target)?;
        let Some((php_artifact, frankenphp_artifact)) = php_patches
            .into_iter()
            .rev()
            .find_map(|(patch, artifact)| Some((artifact, *frankenphp_patches.get(&patch)?)))
        else {
            return Err(ResourcesError::NoInstallablePhpPair {
                track: track.to_string(),
                platform: target.to_string(),
            });
        };

        Ok([
            php.selection_for(php_artifact, target),
            frankenphp.selection_for(frankenphp_artifact, target),
        ])
    }

    pub fn select_artifact(
        &self,
        resource: &ResourceName,
        track: &TrackName,
        artifact_version: &ArtifactVersion,
        target: TargetPlatform,
    ) -> Result<Option<&ManifestArtifactMetadata>> {
        let resource = self.resource(resource)?;
        let track = resource.track(track.as_str())?;

        Ok(track.artifact_metadata().find(|artifact| {
            &artifact.artifact_version == artifact_version && artifact.platform.matches(target)
        }))
    }

    pub fn resolve_track(
        &self,
        resource: &ResourceName,
        selector: TrackSelector,
    ) -> Result<&TrackName> {
        let resource = self.resource(resource)?;

        match selector {
            TrackSelector::Latest => Ok(&resource.default_track),
            TrackSelector::Track(track) => resource.track(track.as_str()).map(|track| &track.name),
        }
    }

    fn parse_metadata(
        json: &str,
        current_pv_version: Option<&PvVersion>,
        channel: ReleaseChannel,
    ) -> Result<Self> {
        let mut warnings = Vec::new();
        let raw: RawManifest = read_json(json, "manifest", &mut warnings)?;
        if raw.schema_version != SUPPORTED_SCHEMA_VERSION {
            return Err(ResourcesError::UnsupportedManifestSchema {
                schema_version: raw.schema_version,
                supported_schema_version: SUPPORTED_SCHEMA_VERSION,
            });
        }
        if raw.channel != channel.as_str() {
            return Err(ResourcesError::InvalidManifest {
                reason: format!(
                    "expected {} resources, received `{}`",
                    channel.as_str(),
                    raw.channel
                ),
            });
        }
        let minimum_pv_version = PvVersion::parse(raw.minimum_pv_version)?;
        if let Some(current_pv_version) = current_pv_version
            && &minimum_pv_version > current_pv_version
        {
            return Err(ResourcesError::RequiresNewerPv {
                minimum_pv_version: minimum_pv_version.as_str().to_string(),
                current_pv_version: current_pv_version.as_str().to_string(),
            });
        }

        let mut seen_resources = BTreeSet::new();
        let mut resources = Vec::new();
        for (index, resource) in raw.resources.into_iter().enumerate() {
            let path = format!("manifest.resources.{index}");
            let RawResourceName { name } = serde_json::from_str(resource.get())?;
            let descriptor = match registry::resolve(&name) {
                Ok(descriptor) => descriptor,
                Err(ResourcesError::UnknownResource { .. }) => {
                    warnings.push(format!("skipping unknown resource `{name}` at `{path}`"));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if descriptor.name != name {
                return Err(ResourcesError::ManifestUsesAlias {
                    alias: name,
                    canonical: descriptor.name,
                });
            }

            if !seen_resources.insert(name.clone()) {
                return Err(ResourcesError::InvalidManifest {
                    reason: format!("duplicate resource `{name}`"),
                });
            }

            let resource = read_json(resource.get(), &path, &mut warnings)?;
            resources.push(ManifestResource::from_raw(
                resource,
                &path,
                current_pv_version,
                &mut warnings,
            )?);
        }

        Ok(Self {
            resources,
            warnings,
        })
    }

    fn resource(&self, resource: &ResourceName) -> Result<&ManifestResource> {
        if let Some(resource) = self
            .resources
            .iter()
            .find(|candidate| candidate.name == *resource)
        {
            return Ok(resource);
        }

        registry::resolve_canonical(resource.as_str())?;
        Err(ResourcesError::ResourceNotInManifest {
            resource: resource.as_str().to_string(),
        })
    }
}

impl ManifestResource {
    fn from_raw(
        raw: RawResource<'_>,
        path: &str,
        artifact_pv_version: Option<&PvVersion>,
        warnings: &mut Vec<String>,
    ) -> Result<Self> {
        let name = ResourceName::new(raw.name)?;
        let default_track = TrackName::concrete(raw.default_track)?;
        let mut seen_tracks = BTreeSet::new();
        let tracks = raw
            .tracks
            .into_iter()
            .enumerate()
            .map(|(index, track)| {
                if !seen_tracks.insert(track.name.clone()) {
                    return Err(ResourcesError::InvalidManifest {
                        reason: format!("duplicate track `{}` for resource `{name}`", track.name),
                    });
                }

                ManifestTrack::from_raw(
                    track,
                    &name,
                    &format!("{path}.tracks.{index}"),
                    artifact_pv_version,
                    warnings,
                )
            })
            .collect::<Result<Vec<_>>>()?;

        if !tracks.iter().any(|track| track.name == default_track) {
            return Err(ResourcesError::InvalidManifest {
                reason: format!(
                    "default track `{default_track}` does not exist for resource `{name}`"
                ),
            });
        }

        Ok(Self {
            name,
            default_track,
            tracks,
        })
    }

    fn track(&self, track: &str) -> Result<&ManifestTrack> {
        self.tracks
            .iter()
            .find(|candidate| candidate.name.as_str() == track)
            .ok_or_else(|| ResourcesError::TrackNotFound {
                resource: self.name.as_str().to_string(),
                track: track.to_string(),
            })
    }
}

impl ManifestTrack {
    fn from_raw(
        raw: RawTrack<'_>,
        resource: &ResourceName,
        path: &str,
        artifact_pv_version: Option<&PvVersion>,
        warnings: &mut Vec<String>,
    ) -> Result<Self> {
        let name = TrackName::concrete(raw.name)?;
        if raw.artifacts.is_empty() {
            return Err(ResourcesError::InvalidManifest {
                reason: format!("resource `{resource}` track `{name}` has no artifacts"),
            });
        }

        let mut seen_artifacts = BTreeSet::new();
        let mut artifacts = Vec::new();
        let mut blocked_artifacts = Vec::new();
        for (index, artifact) in raw.artifacts.into_iter().enumerate() {
            let path = format!("{path}.artifacts.{index}");
            let Some(platform) = read_platform(artifact, &path, warnings, ArtifactPlatform::new)?
            else {
                continue;
            };
            let compatibility: RawArtifactCompatibility = serde_json::from_str(artifact.get())?;
            let artifact_version = ArtifactVersion::new(compatibility.artifact_version)?;
            let minimum_pv_version = compatibility
                .minimum_pv_version
                .map(PvVersion::parse)
                .transpose()?;
            let identity = (artifact_version.clone(), platform);
            if !seen_artifacts.insert(identity) {
                return Err(ResourcesError::InvalidManifest {
                    reason: format!(
                        "duplicate artifact identity in resource `{resource}` track `{name}`"
                    ),
                });
            }
            let metadata = ManifestArtifactMetadata {
                artifact_version,
                platform,
                published_at: PublishedAt::parse(compatibility.published_at)?,
                revocation_state: RevocationState::from_raw(
                    compatibility.revoked,
                    compatibility.revocation_reason,
                )?,
            };
            // A newer PV may understand an artifact body this reader cannot decode.
            if let Some(current) = artifact_pv_version
                && let Some(minimum_pv_version) = minimum_pv_version
                && &minimum_pv_version > current
            {
                if !metadata.revocation_state.is_revoked() {
                    warnings.push(format!(
                        "skipping {resource} {name} {} ({platform}): needs PV {minimum_pv_version}; run `pv update`",
                        metadata.artifact_version
                    ));
                }
                blocked_artifacts.push(BlockedArtifact {
                    metadata,
                    minimum_pv_version,
                    current_pv_version: current.clone(),
                });
                continue;
            }

            let artifact = read_json(artifact.get(), &path, warnings)?;
            match ManifestArtifact::from_raw(artifact, resource, &name, metadata) {
                Ok(artifact) => artifacts.push(artifact),
                Err(error @ ResourcesError::UnknownArtifactValue { .. }) => {
                    warnings.push(format!("skipping artifact at `{path}`: {error}"));
                }
                Err(error) => return Err(error),
            }
        }

        let track = Self {
            name,
            artifacts,
            blocked_artifacts,
        };
        track.validate_platform_specificity(resource.as_str())?;
        track.validate_unique_published_at_slots(resource.as_str())?;

        Ok(track)
    }

    fn select_latest(
        &self,
        resource: &str,
        target: TargetPlatform,
    ) -> Result<ManifestSelection<'_>> {
        let installable = self
            .installable(target)
            .max_by_key(|artifact| artifact.published_at());
        let Some(installable) = installable else {
            if let Some(blocked) = self
                .blocked_artifacts
                .iter()
                .filter(|artifact| {
                    artifact.metadata.platform.matches(target)
                        && !artifact.metadata.revocation_state.is_revoked()
                })
                .min_by_key(|artifact| &artifact.minimum_pv_version)
            {
                return Err(ResourcesError::ArtifactRequiresNewerPv {
                    minimum_pv_version: blocked.minimum_pv_version.to_string(),
                    current_pv_version: blocked.current_pv_version.to_string(),
                });
            }
            return Err(ResourcesError::NoInstallableArtifact {
                resource: resource.to_string(),
                track: self.name.as_str().to_string(),
                platform: target.as_str().to_string(),
            });
        };
        Ok(self.selection_for(installable, target))
    }

    fn php_patches(
        &self,
        resource: &str,
        target: TargetPlatform,
    ) -> Result<BTreeMap<PvVersion, &ManifestArtifact>> {
        // Report malformed patches in artifact-version order, regardless of manifest order.
        let mut candidates: Vec<_> = self.installable(target).collect();
        candidates.sort_unstable_by_key(|artifact| artifact.artifact_version());
        let mut patches = BTreeMap::new();
        for artifact in candidates {
            patches
                .entry(artifact.php_patch()?)
                .and_modify(|current: &mut &ManifestArtifact| {
                    if artifact.published_at() > current.published_at() {
                        *current = artifact;
                    }
                })
                .or_insert(artifact);
        }
        if patches.is_empty() {
            self.select_latest(resource, target)?;
        }
        Ok(patches)
    }

    fn selection_for<'a>(
        &'a self,
        installable: &'a ManifestArtifact,
        target: TargetPlatform,
    ) -> ManifestSelection<'a> {
        let revoked_latest = self
            .artifact_metadata()
            .filter(|artifact| artifact.platform.matches(target))
            .max_by_key(|artifact| &artifact.published_at)
            .filter(|latest| {
                latest.revocation_state.is_revoked()
                    && &latest.published_at > installable.published_at()
            });
        ManifestSelection {
            artifact: installable,
            revoked_latest,
        }
    }

    fn artifact_metadata(&self) -> impl Iterator<Item = &ManifestArtifactMetadata> {
        self.artifacts
            .iter()
            .map(|artifact| &artifact.metadata)
            .chain(
                self.blocked_artifacts
                    .iter()
                    .map(|artifact| &artifact.metadata),
            )
    }

    // Parsing rejects duplicate versions or timestamps for a target, including
    // collisions between portable and native packages.
    fn installable(&self, target: TargetPlatform) -> impl Iterator<Item = &ManifestArtifact> {
        self.artifacts.iter().filter(move |artifact| {
            artifact.platform().matches(target) && !artifact.revocation_state().is_revoked()
        })
    }

    fn validate_platform_specificity(&self, resource: &str) -> Result<()> {
        let mut seen = BTreeMap::new();
        for artifact in self.artifact_metadata() {
            let portable = artifact.platform == ArtifactPlatform::Any;
            if let Some(previous) = seen.insert(&artifact.artifact_version, portable)
                && previous != portable
            {
                return Err(ResourcesError::InvalidManifest {
                    reason: format!(
                        "artifact version `{}` in resource `{resource}` track `{}` mixes `any` with exact platforms",
                        artifact.artifact_version, self.name
                    ),
                });
            }
        }

        Ok(())
    }

    fn validate_unique_published_at_slots(&self, resource: &str) -> Result<()> {
        for target in [
            TargetPlatform::DarwinArm64,
            TargetPlatform::DarwinAmd64,
            TargetPlatform::LinuxAmd64,
            TargetPlatform::LinuxArm64,
        ] {
            let mut seen = BTreeSet::new();
            for artifact in self
                .artifact_metadata()
                .filter(|artifact| artifact.platform.matches(target))
            {
                if !seen.insert(&artifact.published_at) {
                    return Err(ResourcesError::InvalidManifest {
                        reason: format!(
                            "duplicate published_at candidate in resource `{resource}` track `{}`",
                            self.name
                        ),
                    });
                }
            }
        }

        Ok(())
    }
}

impl ManifestArtifact {
    fn from_raw(
        raw: RawArtifact,
        resource_name: &ResourceName,
        track: &TrackName,
        metadata: ManifestArtifactMetadata,
    ) -> Result<Self> {
        validate_manifest_php_extensions(&raw.php_extensions)?;
        if !raw.php_extensions.is_empty() && !resource_name.is_php_pair_member() {
            return Err(ResourcesError::InvalidManifest {
                reason: "php_extensions are only supported on php or frankenphp artifacts"
                    .to_string(),
            });
        }

        Ok(Self {
            resource_name: resource_name.clone(),
            track: track.clone(),
            metadata,
            upstream_version: raw.upstream_version,
            url: download_url(raw.url).map_err(|url| ResourcesError::InvalidArtifactUrl { url })?,
            sha256: Sha256Digest::new(raw.sha256)?,
            size: raw.size,
        })
    }

    pub fn resource_name(&self) -> &ResourceName {
        &self.resource_name
    }

    pub fn track(&self) -> &TrackName {
        &self.track
    }

    pub fn artifact_version(&self) -> &ArtifactVersion {
        self.metadata.artifact_version()
    }

    pub fn upstream_version(&self) -> &str {
        &self.upstream_version
    }

    fn php_patch(&self) -> Result<PvVersion> {
        let upstream = self.upstream_version();
        let php_version = upstream
            .split_once("-frankenphp")
            .map_or(upstream, |(patch, _)| patch);
        PvVersion::parse(php_version)
    }

    pub fn platform(&self) -> ArtifactPlatform {
        self.metadata.platform
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn sha256(&self) -> &Sha256Digest {
        &self.sha256
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn published_at(&self) -> &PublishedAt {
        &self.metadata.published_at
    }

    pub fn revocation_state(&self) -> &RevocationState {
        self.metadata.revocation_state()
    }
}

/// Preserve the original URL spelling, including its query, after validating the download path.
pub(super) fn download_url(url: String) -> std::result::Result<String, String> {
    if let Some(parsed) = parse_https_url(&url)
        && let Some(name) = parsed
            .path_segments()
            .and_then(|mut segments| segments.next_back())
        && !matches!(name, "" | "." | "..")
        && !name.contains('\\')
    {
        Ok(url)
    } else {
        Err(url)
    }
}

// Runtime module paths come from the installed artifact. Check the catalog here
// before looking for duplicates, so an unknown load kind can still skip a future artifact.
fn validate_manifest_php_extensions(extensions: &[RawManifestPhpExtension]) -> Result<()> {
    for extension in extensions {
        if PhpExtensionLoadKind::parse(&extension.load_kind).is_none() {
            return Err(ResourcesError::UnknownArtifactValue {
                field: "php_extensions[].load_kind",
                value: extension.load_kind.clone(),
            });
        }
        validate_extension_path(&extension.name, &extension.path)
            .map_err(|reason| ResourcesError::InvalidManifest { reason })?;
    }

    let mut names = BTreeSet::new();
    for extension in extensions {
        if !names.insert(extension.name.as_str()) {
            return Err(ResourcesError::InvalidManifest {
                reason: format!("duplicate PHP extension `{}`", extension.name),
            });
        }
    }

    Ok(())
}

impl RevocationState {
    fn from_raw(revoked: bool, reason: Option<String>) -> Result<Self> {
        match (revoked, reason) {
            (false, None) => Ok(Self::Active),
            (false, Some(_reason)) => Err(ResourcesError::InvalidRevocationState {
                reason: "revocation_reason requires revoked=true",
            }),
            (true, Some(reason)) if !reason.trim().is_empty() => Ok(Self::Revoked { reason }),
            (true, _) => Err(ResourcesError::InvalidRevocationState {
                reason: "revoked artifacts require a non-empty revocation_reason",
            }),
        }
    }

    pub fn is_revoked(&self) -> bool {
        matches!(self, Self::Revoked { .. })
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Active => None,
            Self::Revoked { reason } => Some(reason),
        }
    }
}
