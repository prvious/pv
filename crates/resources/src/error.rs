use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceHostCapability {
    OwnerOnlyFilesystem,
    SymbolicLinks,
}

impl std::fmt::Display for ResourceHostCapability {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OwnerOnlyFilesystem => formatter.write_str("owner-only filesystem"),
            Self::SymbolicLinks => formatter.write_str("symbolic links"),
        }
    }
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ResourcesError {
    #[error("unknown Managed Resource `{name}`")]
    UnknownResource { name: String },

    #[error("artifact manifest does not include Managed Resource `{resource}`")]
    ResourceNotInManifest { resource: String },

    #[error("artifact manifest resource `{resource}` has no track `{track}`")]
    TrackNotFound { resource: String, track: String },

    #[error(
        "unsupported artifact manifest schema version {schema_version}, expected {supported_schema_version}"
    )]
    UnsupportedManifestSchema {
        schema_version: u64,
        supported_schema_version: u64,
    },

    #[error(
        "artifact manifest requires PV {minimum_pv_version}, current PV is {current_pv_version}"
    )]
    RequiresNewerPv {
        minimum_pv_version: String,
        current_pv_version: String,
    },

    #[error("needs PV {minimum_pv_version}; run `pv update`")]
    ArtifactRequiresNewerPv {
        minimum_pv_version: String,
        current_pv_version: String,
    },

    #[error(
        "artifact manifests must use canonical resource name `{canonical}`, not alias `{alias}`"
    )]
    ManifestUsesAlias {
        alias: String,
        canonical: &'static str,
    },

    #[error("invalid {kind} `{value}`")]
    InvalidIdentity { kind: &'static str, value: String },

    #[error("invalid artifact manifest: {reason}")]
    InvalidManifest { reason: String },

    #[error("artifact manifest track name `{name}` is reserved")]
    ReservedTrackName { name: String },

    #[error("Managed Resource `{resource}` does not support Resource allocations")]
    UnsupportedResourceAllocation { resource: String },

    #[error(
        "generated Resource allocation name `{generated}` for `{resource}` allocation `{allocation}` exceeds {max} characters"
    )]
    GeneratedAllocationNameTooLong {
        resource: String,
        allocation: String,
        generated: String,
        max: usize,
    },

    #[error("Managed Resource `{resource}` is missing a concrete track")]
    MissingConcreteTrack { resource: String },

    #[error("invalid artifact revocation state: {reason}")]
    InvalidRevocationState { reason: &'static str },

    #[error("unsupported artifact platform `{platform}`")]
    UnsupportedPlatform { platform: String },

    #[error("unknown value `{value}` for artifact field `{field}`")]
    UnknownArtifactValue { field: &'static str, value: String },

    #[error("artifact selection is ambiguous for {resource} track {track} on {platform}")]
    AmbiguousArtifactSelection {
        resource: String,
        track: String,
        platform: String,
    },

    #[error("no installable artifact exists for {resource} track {track} on {platform}")]
    NoInstallableArtifact {
        resource: String,
        track: String,
        platform: String,
    },

    #[error("no matching PHP and FrankenPHP patch is installable for track {track} on {platform}")]
    NoInstallablePhpPair { track: String, platform: String },

    #[error("failed to parse published_at `{value}`")]
    InvalidPublishedAt { value: String },

    #[error("artifact manifest is unavailable from `{url}` and cache `{cache_path}`: {reason}")]
    ManifestUnavailable {
        url: String,
        cache_path: String,
        reason: String,
    },

    #[error("HTTP request failed for `{url}`: {reason}")]
    HttpRequestFailed { url: String, reason: String },

    #[error("HTTP status {status_code} for `{url}`")]
    HttpStatusFailed { url: String, status_code: u16 },

    #[error("failed to write download from `{url}`: {reason}")]
    DownloadWriteFailed { url: String, reason: String },

    #[error("invalid artifact manifest URL `{url}`")]
    InvalidManifestUrl { url: String },

    #[error("invalid artifact URL `{url}`")]
    InvalidArtifactUrl { url: String },

    #[error("artifact checksum mismatch for `{url}`: expected {expected}, got {actual}")]
    ArtifactChecksumMismatch {
        url: String,
        expected: String,
        actual: String,
    },

    #[error("invalid artifact archive {path:?}: {reason}")]
    InvalidArtifactArchive { path: String, reason: String },

    #[error("no prefetched download is available for {resource} artifact {artifact_version}")]
    MissingArtifactDownload {
        resource: String,
        artifact_version: String,
    },

    #[error("invalid artifact layout for `{resource}`: {reason}")]
    InvalidArtifactLayout { resource: String, reason: String },

    #[error("filesystem error at {path:?}: {reason}")]
    Filesystem { path: String, reason: String },

    #[error("unsupported host capability `{capability}` on `{target}`")]
    UnsupportedHostCapability {
        capability: ResourceHostCapability,
        target: String,
    },
}

pub type Result<T> = std::result::Result<T, ResourcesError>;
