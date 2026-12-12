use std::collections::BTreeSet;
use std::fmt;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use thiserror::Error;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use url::Url;

const SUPPORTED_SCHEMA_VERSION: u64 = 2;
const STABLE_CHANNEL: &str = "stable";

pub const APP_UPDATE_MANIFEST_URL_BUILD_ENV: &str = "PV_DEFAULT_APP_UPDATE_MANIFEST_URL";
pub const STABLE_APP_UPDATE_MANIFEST_URL: &str =
    "https://updates.prvious.test/pv-app-manifest.json";

pub fn default_app_update_manifest_url() -> &'static str {
    option_env!("PV_DEFAULT_APP_UPDATE_MANIFEST_URL").unwrap_or(STABLE_APP_UPDATE_MANIFEST_URL)
}

#[derive(Debug)]
pub struct AppUpdateManifest {
    schema_version: u64,
    channel: String,
    version: AppUpdateVersion,
    minimum_pv_version: AppUpdateVersion,
    published_at: AppUpdatePublishedAt,
    assets: Vec<AppUpdateAsset>,
    warnings: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct AppUpdateVersion {
    major: u64,
    minor: u64,
    patch: u64,
    raw: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sha256Digest(String);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppUpdatePublishedAt(String);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppUpdateAsset {
    platform: AppUpdatePlatform,
    url: String,
    sha256: Sha256Digest,
    size: u64,
    helper: PrivilegedHelperUpdateAsset,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrivilegedHelperUpdateAsset {
    version: AppUpdateVersion,
    protocol_version: u32,
    url: String,
    sha256: Sha256Digest,
    size: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum AppUpdatePlatform {
    DarwinArm64,
    DarwinAmd64,
    LinuxAmd64,
    LinuxArm64,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum AppUpdateManifestError {
    #[error("invalid PV app update manifest: {reason}")]
    InvalidManifest { reason: String },

    #[error(
        "unsupported PV app update manifest schema version {schema_version}, expected {supported_schema_version}"
    )]
    UnsupportedManifestSchema {
        schema_version: u64,
        supported_schema_version: u64,
    },

    #[error("unsupported PV app update channel `{channel}`")]
    UnsupportedChannel { channel: String },

    #[error("invalid PV app update {kind} `{value}`")]
    InvalidIdentity { kind: &'static str, value: String },

    #[error(
        "PV app update manifest requires PV {minimum_pv_version}, current PV is {current_pv_version}"
    )]
    RequiresNewerPv {
        minimum_pv_version: String,
        current_pv_version: String,
    },

    #[error("failed to parse PV app update published_at `{value}`")]
    InvalidPublishedAt { value: String },

    #[error("unsupported PV app update platform `{platform}`")]
    UnsupportedPlatform { platform: String },

    #[error("invalid PV app update asset URL `{url}`")]
    InvalidAssetUrl { url: String },

    #[error("invalid PV app update asset size {size} for {platform}")]
    InvalidAssetSize { platform: String, size: u64 },

    #[error("invalid PV privileged helper protocol version {protocol_version} for {platform}")]
    InvalidHelperProtocolVersion {
        platform: String,
        protocol_version: u32,
    },

    #[error("duplicate PV app update asset for {platform}")]
    DuplicatePlatform { platform: String },

    #[error("PV app update manifest has no assets")]
    NoAssets,

    #[error("PV app update manifest has no asset for {platform}")]
    MissingPlatform { platform: String },

    #[error("current PV app update platform is unsupported on this host")]
    UnsupportedCurrentPlatform,
}

pub type Result<T> = std::result::Result<T, AppUpdateManifestError>;

#[derive(Debug, Deserialize)]
struct RawManifest {
    schema_version: u64,
    channel: String,
    version: String,
    minimum_pv_version: String,
    published_at: String,
    assets: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
struct RawAssetPlatform {
    platform: String,
}

#[derive(Debug, Deserialize)]
struct RawAsset {
    #[serde(rename = "platform")]
    _platform: String,
    url: String,
    sha256: String,
    size: u64,
    helper: RawPrivilegedHelperAsset,
}

#[derive(Debug, Deserialize)]
struct RawPrivilegedHelperAsset {
    version: String,
    protocol_version: u32,
    url: String,
    sha256: String,
    size: u64,
}

fn read_json<T: DeserializeOwned>(json: &str, path: &str, warnings: &mut Vec<String>) -> Result<T> {
    let mut deserializer = serde_json::Deserializer::from_str(json);
    serde_ignored::deserialize(&mut deserializer, |field| {
        warnings.push(format!("ignoring unknown field `{path}.{field}`"));
    })
    .and_then(|value| deserializer.end().map(|()| value))
    .map_err(|error| AppUpdateManifestError::InvalidManifest {
        reason: error.to_string(),
    })
}

impl AppUpdateManifest {
    pub fn parse(json: &str) -> Result<Self> {
        let mut warnings = Vec::new();
        let raw = read_json(json, "manifest", &mut warnings)?;
        Self::from_raw(raw, warnings)
    }

    /// Validates a manifest for publication, including unfamiliar entries and fields.
    pub fn parse_strict(json: &str) -> Result<Self> {
        let manifest = Self::parse(json)?;
        if let Some(warning) = manifest.warnings.first() {
            return Err(AppUpdateManifestError::InvalidManifest {
                reason: warning.clone(),
            });
        }
        Ok(manifest)
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn select_platform(&self, platform: AppUpdatePlatform) -> Result<&AppUpdateAsset> {
        self.assets
            .iter()
            .find(|asset| asset.platform == platform)
            .ok_or_else(|| AppUpdateManifestError::MissingPlatform {
                platform: platform.as_str().to_string(),
            })
    }

    pub fn select_current_platform(&self) -> Result<&AppUpdateAsset> {
        self.select_platform(AppUpdatePlatform::current()?)
    }

    pub fn schema_version(&self) -> u64 {
        self.schema_version
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    pub fn version(&self) -> &AppUpdateVersion {
        &self.version
    }

    pub fn minimum_pv_version(&self) -> &AppUpdateVersion {
        &self.minimum_pv_version
    }

    pub fn published_at(&self) -> &AppUpdatePublishedAt {
        &self.published_at
    }

    pub fn assets(&self) -> &[AppUpdateAsset] {
        &self.assets
    }

    fn from_raw(raw: RawManifest, mut warnings: Vec<String>) -> Result<Self> {
        if raw.schema_version != SUPPORTED_SCHEMA_VERSION {
            return Err(AppUpdateManifestError::UnsupportedManifestSchema {
                schema_version: raw.schema_version,
                supported_schema_version: SUPPORTED_SCHEMA_VERSION,
            });
        }

        if raw.channel != STABLE_CHANNEL {
            return Err(AppUpdateManifestError::UnsupportedChannel {
                channel: raw.channel,
            });
        }

        let version = AppUpdateVersion::parse(raw.version)?;
        let minimum_pv_version = AppUpdateVersion::parse(raw.minimum_pv_version)?;
        let current_pv_version = AppUpdateVersion::current()?;
        if minimum_pv_version > current_pv_version {
            return Err(AppUpdateManifestError::RequiresNewerPv {
                minimum_pv_version: minimum_pv_version.as_str().to_string(),
                current_pv_version: current_pv_version.as_str().to_string(),
            });
        }

        let published_at = AppUpdatePublishedAt::parse(raw.published_at)?;
        let assets = parse_assets(raw.assets, &mut warnings)?;

        Ok(Self {
            schema_version: raw.schema_version,
            channel: raw.channel,
            version,
            minimum_pv_version,
            published_at,
            assets,
            warnings,
        })
    }
}

impl AppUpdateVersion {
    pub fn current() -> Result<Self> {
        Self::parse(env!("CARGO_PKG_VERSION"))
    }

    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.contains('/') || value.contains('\\') {
            return invalid_identity("version", value);
        }

        let mut parts = value.split('.');
        let Some(major) = parts.next() else {
            return invalid_identity("version", value);
        };
        let Some(minor) = parts.next() else {
            return invalid_identity("version", value);
        };
        let Some(patch) = parts.next() else {
            return invalid_identity("version", value);
        };
        if parts.next().is_some() {
            return invalid_identity("version", value);
        }

        let major = parse_version_component(major, &value)?;
        let minor = parse_version_component(minor, &value)?;
        let patch = parse_version_component(patch, &value)?;

        Ok(Self {
            major,
            minor,
            patch,
            raw: value,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for AppUpdateVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Sha256Digest {
    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            Ok(Self(value.to_ascii_lowercase()))
        } else {
            invalid_identity("sha256", value)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AppUpdatePublishedAt {
    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        OffsetDateTime::parse(&value, &Rfc3339).map_err(|_| {
            AppUpdateManifestError::InvalidPublishedAt {
                value: value.clone(),
            }
        })?;

        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AppUpdateAsset {
    pub fn platform(&self) -> AppUpdatePlatform {
        self.platform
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

    pub fn helper(&self) -> &PrivilegedHelperUpdateAsset {
        &self.helper
    }

    fn from_raw(raw: RawAsset, platform: AppUpdatePlatform) -> Result<Self> {
        if raw.size == 0 {
            return Err(AppUpdateManifestError::InvalidAssetSize {
                platform: platform.as_str().to_string(),
                size: raw.size,
            });
        }

        Ok(Self {
            platform,
            url: validate_asset_url(raw.url)?,
            sha256: Sha256Digest::parse(raw.sha256)?,
            size: raw.size,
            helper: PrivilegedHelperUpdateAsset::from_raw(raw.helper, platform)?,
        })
    }
}

impl PrivilegedHelperUpdateAsset {
    pub fn version(&self) -> &AppUpdateVersion {
        &self.version
    }

    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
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

    fn from_raw(raw: RawPrivilegedHelperAsset, platform: AppUpdatePlatform) -> Result<Self> {
        if raw.protocol_version == 0 {
            return Err(AppUpdateManifestError::InvalidHelperProtocolVersion {
                platform: platform.as_str().to_string(),
                protocol_version: raw.protocol_version,
            });
        }
        if raw.size == 0 {
            return Err(AppUpdateManifestError::InvalidAssetSize {
                platform: format!("{} privileged helper", platform.as_str()),
                size: raw.size,
            });
        }

        Ok(Self {
            version: AppUpdateVersion::parse(raw.version)?,
            protocol_version: raw.protocol_version,
            url: validate_asset_url(raw.url)?,
            sha256: Sha256Digest::parse(raw.sha256)?,
            size: raw.size,
        })
    }
}

impl AppUpdatePlatform {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "darwin-arm64" => Ok(Self::DarwinArm64),
            "darwin-amd64" => Ok(Self::DarwinAmd64),
            "linux-amd64" => Ok(Self::LinuxAmd64),
            "linux-arm64" => Ok(Self::LinuxArm64),
            _ => Err(AppUpdateManifestError::UnsupportedPlatform {
                platform: value.to_string(),
            }),
        }
    }

    pub fn current() -> Result<Self> {
        current_platform()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DarwinArm64 => "darwin-arm64",
            Self::DarwinAmd64 => "darwin-amd64",
            Self::LinuxAmd64 => "linux-amd64",
            Self::LinuxArm64 => "linux-arm64",
        }
    }
}

impl fmt::Display for AppUpdatePlatform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn parse_assets(
    raw_assets: Vec<Box<RawValue>>,
    warnings: &mut Vec<String>,
) -> Result<Vec<AppUpdateAsset>> {
    if raw_assets.is_empty() {
        return Err(AppUpdateManifestError::NoAssets);
    }

    let mut seen_platforms = BTreeSet::new();
    let mut assets = Vec::new();
    for (index, asset) in raw_assets.into_iter().enumerate() {
        let path = format!("manifest.assets.{index}");
        let RawAssetPlatform { platform } = serde_json::from_str(asset.get()).map_err(|error| {
            AppUpdateManifestError::InvalidManifest {
                reason: error.to_string(),
            }
        })?;
        let platform = match AppUpdatePlatform::parse(&platform) {
            Ok(platform) => platform,
            Err(AppUpdateManifestError::UnsupportedPlatform { platform }) => {
                warnings.push(format!(
                    "skipping unknown platform `{platform}` at `{path}`"
                ));
                continue;
            }
            Err(error) => return Err(error),
        };
        if !seen_platforms.insert(platform) {
            return Err(AppUpdateManifestError::DuplicatePlatform {
                platform: platform.as_str().to_string(),
            });
        }

        let asset = read_json(asset.get(), &path, warnings)?;
        assets.push(AppUpdateAsset::from_raw(asset, platform)?);
    }
    Ok(assets)
}

fn validate_asset_url(url: String) -> Result<String> {
    if url.contains('\\') {
        return Err(AppUpdateManifestError::InvalidAssetUrl { url });
    }

    let parsed = match Url::parse(&url) {
        Ok(parsed) => parsed,
        Err(_error) => return Err(AppUpdateManifestError::InvalidAssetUrl { url }),
    };
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(AppUpdateManifestError::InvalidAssetUrl { url });
    }

    let Some(file_name) = parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back())
    else {
        return Err(AppUpdateManifestError::InvalidAssetUrl { url });
    };
    if file_name.is_empty() || file_name == "." || file_name == ".." || file_name.contains('\\') {
        return Err(AppUpdateManifestError::InvalidAssetUrl { url });
    }

    Ok(url)
}

fn parse_version_component(component: &str, value: &str) -> Result<u64> {
    if component.is_empty() || component.len() > 1 && component.starts_with('0') {
        return invalid_identity("version", value.to_string());
    }

    component
        .parse::<u64>()
        .map_err(|_| AppUpdateManifestError::InvalidIdentity {
            kind: "version",
            value: value.to_string(),
        })
}

fn invalid_identity<T>(kind: &'static str, value: String) -> Result<T> {
    Err(AppUpdateManifestError::InvalidIdentity { kind, value })
}

fn current_platform() -> Result<AppUpdatePlatform> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok(AppUpdatePlatform::DarwinArm64),
        ("macos", "x86_64") => Ok(AppUpdatePlatform::DarwinAmd64),
        ("linux", "x86_64") => Ok(AppUpdatePlatform::LinuxAmd64),
        ("linux", "aarch64") => Ok(AppUpdatePlatform::LinuxArm64),
        _ => Err(AppUpdateManifestError::UnsupportedCurrentPlatform),
    }
}
