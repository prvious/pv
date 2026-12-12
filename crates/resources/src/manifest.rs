use crate::error::{ResourcesError, Result};
use crate::identity::{
    ArtifactVersion, PublishedAt, PvVersion, ResourceName, Sha256Digest, TrackName, TrackSelector,
};
use crate::php_extensions::{PhpExtensionLoadKind, PhpExtensionModule};
use crate::platform::{ArtifactPlatform, TargetPlatform};
use crate::registry;
use camino::Utf8PathBuf;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};
use url::Url;

#[derive(Debug)]
pub struct ArtifactManifest {
    schema_version: ManifestSchemaVersion,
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
    pv_build_revision: String,
    url: String,
    sha256: Sha256Digest,
    size: u64,
    php_extensions: Vec<PhpExtensionModule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevocationState {
    Active,
    Revoked { reason: String },
}

#[derive(Debug, Clone, Copy)]
pub enum ManifestSelection<'a> {
    Latest(&'a ManifestArtifact),
    RevokedFallback {
        artifact: &'a ManifestArtifact,
        revoked_latest: &'a ManifestArtifactMetadata,
    },
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    schema_version: u64,
    minimum_pv_version: String,
    resources: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
struct RawResourceName {
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawResource {
    name: String,
    default_track: String,
    tracks: Vec<RawTrack>,
}

#[derive(Debug, Deserialize)]
struct RawTrack {
    name: String,
    artifacts: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
struct RawArtifactPlatform {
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
    pv_build_revision: String,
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
    #[serde(default, rename = "revoked_at")]
    _revoked_at: Option<String>,
    #[serde(default, rename = "replacement_artifact_version")]
    _replacement_artifact_version: Option<String>,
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

fn read_entry_header<T: DeserializeOwned>(entry: &RawValue) -> Result<T> {
    serde_json::from_str(entry.get()).map_err(|error| ResourcesError::InvalidManifest {
        reason: error.to_string(),
    })
}

fn read_json<T: DeserializeOwned>(json: &str, path: &str, warnings: &mut Vec<String>) -> Result<T> {
    let mut deserializer = serde_json::Deserializer::from_str(json);
    serde_ignored::deserialize(&mut deserializer, |field| {
        warnings.push(format!("ignoring unknown field `{path}.{field}`"));
    })
    .and_then(|value| deserializer.end().map(|()| value))
    .map_err(|error| ResourcesError::InvalidManifest {
        reason: error.to_string(),
    })
}

impl ArtifactManifest {
    pub fn parse(json: &str) -> Result<Self> {
        Self::parse_metadata(json, Some(&PvVersion::current()?))
    }

    fn parse_metadata(json: &str, current_pv_version: Option<&PvVersion>) -> Result<Self> {
        let mut warnings = Vec::new();
        let raw = read_json(json, "manifest", &mut warnings)?;
        Self::from_raw(raw, current_pv_version, warnings)
    }

    /// Validates a manifest for publication independently of the publishing tool's version.
    pub fn parse_strict(json: &str) -> Result<Self> {
        let manifest = Self::parse_metadata(json, None)?;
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

    pub(crate) fn select_php_pair(
        &self,
        track: &TrackName,
        target: TargetPlatform,
    ) -> Result<(ManifestSelection<'_>, ManifestSelection<'_>)> {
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

        Ok((
            php.selection_for(php_artifact, target),
            frankenphp.selection_for(frankenphp_artifact, target),
        ))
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

        Ok(track
            .artifact_metadata()
            .filter(|artifact| {
                &artifact.artifact_version == artifact_version && artifact.platform.matches(target)
            })
            .max_by_key(|artifact| artifact.platform.is_exact()))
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

    pub fn schema_version(&self) -> u64 {
        self.schema_version.as_u64()
    }

    pub fn resource_tracks(&self) -> impl Iterator<Item = (&ResourceName, &TrackName)> + '_ {
        self.resources.iter().flat_map(|resource| {
            resource
                .tracks
                .iter()
                .map(|track| (&resource.name, &track.name))
        })
    }

    fn from_raw(
        raw: RawManifest,
        current_pv_version: Option<&PvVersion>,
        mut warnings: Vec<String>,
    ) -> Result<Self> {
        let schema_version = ManifestSchemaVersion::parse(raw.schema_version)?;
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
            let RawResourceName { name } = read_entry_header(&resource)?;
            let descriptor = match registry::resolve(&name) {
                Ok(descriptor) => descriptor,
                Err(ResourcesError::UnknownResource { .. }) => {
                    warnings.push(format!("skipping unknown resource `{name}` at `{path}`"));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if descriptor.is_alias(&name) {
                return Err(ResourcesError::ManifestUsesAlias {
                    alias: name,
                    canonical: descriptor.name(),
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
            schema_version,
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
        raw: RawResource,
        path: &str,
        artifact_pv_version: Option<&PvVersion>,
        warnings: &mut Vec<String>,
    ) -> Result<Self> {
        let name = ResourceName::new(raw.name.clone())?;
        reject_reserved_track_name(&raw.default_track)?;
        let default_track = TrackName::new(raw.default_track.clone())?;
        let mut seen_tracks = BTreeSet::new();
        let tracks = raw
            .tracks
            .into_iter()
            .enumerate()
            .map(|(index, track)| {
                if !seen_tracks.insert(track.name.clone()) {
                    return Err(ResourcesError::InvalidManifest {
                        reason: format!(
                            "duplicate track `{}` for resource `{}`",
                            track.name, raw.name
                        ),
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
        raw: RawTrack,
        resource: &ResourceName,
        path: &str,
        artifact_pv_version: Option<&PvVersion>,
        warnings: &mut Vec<String>,
    ) -> Result<Self> {
        reject_reserved_track_name(&raw.name)?;
        let name = TrackName::new(raw.name.clone())?;
        if raw.artifacts.is_empty() {
            return Err(ResourcesError::InvalidManifest {
                reason: format!(
                    "resource `{resource}` track `{}` has no artifacts",
                    raw.name
                ),
            });
        }

        let mut seen_artifacts = BTreeSet::new();
        let mut artifacts = Vec::new();
        let mut blocked_artifacts = Vec::new();
        for (index, artifact) in raw.artifacts.into_iter().enumerate() {
            let path = format!("{path}.artifacts.{index}");
            let RawArtifactPlatform { platform } = read_entry_header(&artifact)?;
            let platform = match ArtifactPlatform::new(&platform) {
                Ok(platform) => platform,
                Err(ResourcesError::UnsupportedPlatform { platform }) => {
                    warnings.push(format!(
                        "skipping unknown platform `{platform}` at `{path}`"
                    ));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let compatibility: RawArtifactCompatibility = read_entry_header(&artifact)?;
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
        let candidates = self.platform_selected_candidates(target);
        let installable = self.best_candidate(
            resource,
            target,
            candidates
                .iter()
                .copied()
                .filter(|artifact| !artifact.revocation_state().is_revoked()),
        )?;
        let Some(installable) = installable else {
            if let Some(minimum) = self
                .blocked_artifacts
                .iter()
                .filter(|artifact| {
                    artifact.metadata.platform.matches(target)
                        && !artifact.metadata.revocation_state.is_revoked()
                })
                .map(|artifact| &artifact.minimum_pv_version)
                .min()
            {
                return Err(ResourcesError::ArtifactRequiresNewerPv {
                    minimum_pv_version: minimum.to_string(),
                    current_pv_version: PvVersion::current()?.to_string(),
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
        let mut patches = BTreeMap::new();
        for artifact in self
            .platform_selected_candidates(target)
            .into_iter()
            .filter(|artifact| !artifact.revocation_state().is_revoked())
        {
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
        let latest = self
            .artifact_metadata()
            .filter(|artifact| artifact.platform.matches(target))
            .max_by_key(|artifact| &artifact.published_at);
        if let Some(revoked_latest) = latest
            && revoked_latest.revocation_state.is_revoked()
            && &revoked_latest.published_at > installable.published_at()
        {
            ManifestSelection::RevokedFallback {
                artifact: installable,
                revoked_latest,
            }
        } else {
            ManifestSelection::Latest(installable)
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

    fn best_candidate<'a>(
        &self,
        resource: &str,
        target: TargetPlatform,
        candidates: impl IntoIterator<Item = &'a ManifestArtifact>,
    ) -> Result<Option<&'a ManifestArtifact>> {
        let mut best: Option<&'a ManifestArtifact> = None;

        for artifact in candidates {
            match best {
                Some(current) if artifact.published_at() == current.published_at() => {
                    return Err(ResourcesError::AmbiguousArtifactSelection {
                        resource: resource.to_string(),
                        track: self.name.as_str().to_string(),
                        platform: target.as_str().to_string(),
                    });
                }
                Some(current) if artifact.published_at() <= current.published_at() => {}
                _ => best = Some(artifact),
            }
        }

        Ok(best)
    }

    fn platform_selected_candidates(&self, target: TargetPlatform) -> Vec<&ManifestArtifact> {
        let mut candidates = BTreeMap::new();

        for artifact in self
            .artifacts
            .iter()
            .filter(|artifact| artifact.matches(target))
        {
            candidates
                .entry(artifact.artifact_version().clone())
                .and_modify(|candidate: &mut &ManifestArtifact| {
                    if artifact.platform().is_exact() && !candidate.platform().is_exact() {
                        *candidate = artifact;
                    }
                })
                .or_insert(artifact);
        }

        candidates.into_values().collect()
    }

    fn validate_platform_specificity(&self, resource: &str) -> Result<()> {
        let mut seen = BTreeMap::new();
        for artifact in self.artifact_metadata() {
            let has_any_and_exact = seen
                .entry(artifact.artifact_version.clone())
                .and_modify(|(has_any, has_exact)| {
                    if artifact.platform == ArtifactPlatform::Any {
                        *has_any = true;
                    } else {
                        *has_exact = true;
                    }
                })
                .or_insert_with(|| {
                    (
                        artifact.platform == ArtifactPlatform::Any,
                        artifact.platform.is_exact(),
                    )
                });

            if has_any_and_exact.0 && has_any_and_exact.1 {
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
                if !seen.insert(artifact.published_at.clone()) {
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
        let php_extensions = raw
            .php_extensions
            .into_iter()
            .map(php_extension_from_raw)
            .collect::<Result<Vec<_>>>()?;
        validate_manifest_php_extension_duplicates(&php_extensions)?;
        if !php_extensions.is_empty() && !resource_supports_php_extensions(resource_name) {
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
            pv_build_revision: raw.pv_build_revision,
            url: validate_artifact_url(raw.url)?,
            sha256: Sha256Digest::new(raw.sha256)?,
            size: raw.size,
            php_extensions,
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

    pub(crate) fn php_patch(&self) -> Result<PvVersion> {
        let upstream = self.upstream_version();
        let php_version = upstream
            .split_once("-frankenphp")
            .map_or(upstream, |(patch, _)| patch);
        PvVersion::parse(php_version)
    }

    pub fn pv_build_revision(&self) -> &str {
        &self.pv_build_revision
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

    pub fn php_extensions(&self) -> &[PhpExtensionModule] {
        &self.php_extensions
    }

    pub fn revocation_state(&self) -> &RevocationState {
        self.metadata.revocation_state()
    }

    fn matches(&self, target: TargetPlatform) -> bool {
        self.platform().matches(target)
    }
}

fn resource_supports_php_extensions(resource: &ResourceName) -> bool {
    matches!(resource.as_str(), "php" | "frankenphp")
}

fn validate_artifact_url(url: String) -> Result<String> {
    if url.contains('\\') {
        return Err(ResourcesError::InvalidArtifactUrl { url });
    }

    let parsed = match Url::parse(&url) {
        Ok(parsed) => parsed,
        Err(_error) => return Err(ResourcesError::InvalidArtifactUrl { url }),
    };
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(ResourcesError::InvalidArtifactUrl { url });
    }

    let Some(file_name) = parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back())
    else {
        return Err(ResourcesError::InvalidArtifactUrl { url });
    };
    if file_name.is_empty() || file_name == "." || file_name == ".." || file_name.contains('\\') {
        return Err(ResourcesError::InvalidArtifactUrl { url });
    }

    Ok(url)
}

fn php_extension_from_raw(raw: RawManifestPhpExtension) -> Result<PhpExtensionModule> {
    let load_kind = match raw.load_kind.as_str() {
        "extension" => PhpExtensionLoadKind::Extension,
        "zend_extension" => PhpExtensionLoadKind::ZendExtension,
        _ => {
            return Err(ResourcesError::UnknownArtifactValue {
                field: "php_extensions[].load_kind",
                value: raw.load_kind,
            });
        }
    };

    validate_manifest_php_extension_name(&raw.name)?;
    let relative_path = validate_manifest_php_extension_path(raw.path)?;
    Ok(PhpExtensionModule {
        name: raw.name,
        load_kind,
        relative_path,
    })
}

fn validate_manifest_php_extension_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if valid {
        return Ok(());
    }

    Err(ResourcesError::InvalidManifest {
        reason: format!("invalid PHP extension name `{name}`"),
    })
}

fn validate_manifest_php_extension_duplicates(extensions: &[PhpExtensionModule]) -> Result<()> {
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

fn validate_manifest_php_extension_path(path: String) -> Result<Utf8PathBuf> {
    let path = Utf8PathBuf::from(path);
    if path.as_str().is_empty()
        || path.as_str().contains('\\')
        || path.as_str().split('/').any(str::is_empty)
        || path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component.as_str(), "." | ".."))
    {
        return Err(ResourcesError::InvalidManifest {
            reason: format!("invalid PHP extension path `{path}`"),
        });
    }

    Ok(path)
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

impl<'a> ManifestSelection<'a> {
    pub fn artifact(self) -> &'a ManifestArtifact {
        match self {
            Self::Latest(artifact) | Self::RevokedFallback { artifact, .. } => artifact,
        }
    }

    pub fn revoked_latest(self) -> Option<&'a ManifestArtifactMetadata> {
        match self {
            Self::Latest(_) => None,
            Self::RevokedFallback { revoked_latest, .. } => Some(revoked_latest),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManifestSchemaVersion {
    V1,
}

impl ManifestSchemaVersion {
    const SUPPORTED: Self = Self::V1;

    fn parse(value: u64) -> Result<Self> {
        match value {
            1 => Ok(Self::V1),
            _ => Err(ResourcesError::UnsupportedManifestSchema {
                schema_version: value,
                supported_schema_version: Self::SUPPORTED.as_u64(),
            }),
        }
    }

    fn as_u64(self) -> u64 {
        match self {
            Self::V1 => 1,
        }
    }
}

fn reject_reserved_track_name(name: &str) -> Result<()> {
    if TrackSelector::is_reserved_alias(name) {
        Err(ResourcesError::ReservedTrackName {
            name: name.to_string(),
        })
    } else {
        Ok(())
    }
}
