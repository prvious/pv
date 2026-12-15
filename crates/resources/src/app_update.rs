use std::collections::BTreeSet;

use crate::manifest::{RawPlatform, download_url, read_entry_header, read_json};
use crate::{PublishedAt, PvVersion, Sha256Digest, TargetPlatform};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use thiserror::Error;

const SUPPORTED_SCHEMA_VERSION: u64 = 2;
const STABLE_CHANNEL: &str = "stable";

const STABLE_APP_UPDATE_MANIFEST_URL: &str = "https://updates.prvious.test/pv-app-manifest.json";

pub fn default_app_update_manifest_url() -> &'static str {
    option_env!("PV_DEFAULT_APP_UPDATE_MANIFEST_URL").unwrap_or(STABLE_APP_UPDATE_MANIFEST_URL)
}

#[derive(Debug)]
pub struct AppUpdateManifest {
    version: PvVersion,
    minimum_pv_version: PvVersion,
    assets: Vec<AppUpdateAsset>,
    warnings: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppUpdateAsset {
    platform: TargetPlatform,
    pub download: AppDownload,
    helper: PrivilegedHelperUpdateAsset,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrivilegedHelperUpdateAsset {
    version: PvVersion,
    protocol_version: u32,
    pub download: AppDownload,
}

/// The verified metadata common to an application binary and its privileged helper.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AppDownload {
    pub url: String,
    pub sha256: Sha256Digest,
    pub size: u64,
}

impl AppDownload {
    fn new(url: String, sha256: &str, size: u64) -> Result<Self> {
        Ok(Self {
            url: download_url(url)
                .map_err(|url| AppUpdateManifestError::InvalidAssetUrl { url })?,
            sha256: parse_sha256(sha256)?,
            size,
        })
    }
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

/// Publication writes complete assets. Readers inspect each raw platform first,
/// so an unknown platform can be skipped without decoding its payload.
#[derive(Debug, Deserialize, Serialize)]
pub struct RawManifest<Asset = RawAsset> {
    pub schema_version: u64,
    pub channel: String,
    pub version: String,
    pub minimum_pv_version: String,
    pub published_at: String,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RawAsset {
    pub platform: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub helper: RawPrivilegedHelperAsset,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RawPrivilegedHelperAsset {
    pub version: String,
    pub protocol_version: u32,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

impl From<serde_json::Error> for AppUpdateManifestError {
    fn from(error: serde_json::Error) -> Self {
        Self::InvalidManifest {
            reason: error.to_string(),
        }
    }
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

    pub fn asset(&self, platform: TargetPlatform) -> Option<&AppUpdateAsset> {
        self.assets.iter().find(|asset| asset.platform == platform)
    }

    pub fn select_platform(&self, platform: TargetPlatform) -> Result<&AppUpdateAsset> {
        self.asset(platform)
            .ok_or_else(|| AppUpdateManifestError::MissingPlatform {
                platform: platform.to_string(),
            })
    }

    pub fn version(&self) -> &PvVersion {
        &self.version
    }

    pub fn minimum_pv_version(&self) -> &PvVersion {
        &self.minimum_pv_version
    }

    pub fn assets(&self) -> &[AppUpdateAsset] {
        &self.assets
    }

    fn from_raw(raw: RawManifest<Box<RawValue>>, mut warnings: Vec<String>) -> Result<Self> {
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

        let version = parse_version(&raw.version)?;
        let minimum_pv_version = parse_version(&raw.minimum_pv_version)?;
        let current_pv_version = current_version()?;
        if minimum_pv_version > current_pv_version {
            return Err(AppUpdateManifestError::RequiresNewerPv {
                minimum_pv_version: minimum_pv_version.as_str().to_string(),
                current_pv_version: current_pv_version.as_str().to_string(),
            });
        }

        validate_published_at(&raw.published_at)?;
        let assets = parse_assets(raw.assets, &mut warnings)?;

        Ok(Self {
            version,
            minimum_pv_version,
            assets,
            warnings,
        })
    }
}

pub fn current_version() -> Result<PvVersion> {
    parse_version(env!("CARGO_PKG_VERSION"))
}

pub fn parse_version(value: &str) -> Result<PvVersion> {
    PvVersion::parse(value).map_err(|_| AppUpdateManifestError::InvalidIdentity {
        kind: "version",
        value: value.to_owned(),
    })
}

pub fn parse_sha256(value: &str) -> Result<Sha256Digest> {
    Sha256Digest::new(value).map_err(|_| AppUpdateManifestError::InvalidIdentity {
        kind: "sha256",
        value: value.to_owned(),
    })
}

pub fn validate_published_at(value: &str) -> Result<()> {
    PublishedAt::parse(value)
        .map(drop)
        .map_err(|_| AppUpdateManifestError::InvalidPublishedAt {
            value: value.to_owned(),
        })
}

pub fn parse_platform(value: &str) -> Result<TargetPlatform> {
    TargetPlatform::new(value).map_err(|_| AppUpdateManifestError::UnsupportedPlatform {
        platform: value.to_owned(),
    })
}

impl AppUpdateAsset {
    pub fn platform(&self) -> TargetPlatform {
        self.platform
    }

    pub fn helper(&self) -> &PrivilegedHelperUpdateAsset {
        &self.helper
    }

    fn from_raw(raw: RawAsset, platform: TargetPlatform) -> Result<Self> {
        if raw.size == 0 {
            return Err(AppUpdateManifestError::InvalidAssetSize {
                platform: platform.as_str().to_string(),
                size: raw.size,
            });
        }

        Ok(Self {
            platform,
            download: AppDownload::new(raw.url, &raw.sha256, raw.size)?,
            helper: PrivilegedHelperUpdateAsset::from_raw(raw.helper, platform)?,
        })
    }
}

impl PrivilegedHelperUpdateAsset {
    pub fn version(&self) -> &PvVersion {
        &self.version
    }

    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    fn from_raw(raw: RawPrivilegedHelperAsset, platform: TargetPlatform) -> Result<Self> {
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
            version: parse_version(&raw.version)?,
            protocol_version: raw.protocol_version,
            download: AppDownload::new(raw.url, &raw.sha256, raw.size)?,
        })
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
        let RawPlatform { platform } = read_entry_header(&asset)?;
        let Ok(platform) = TargetPlatform::new(&platform) else {
            warnings.push(format!(
                "skipping unknown platform `{platform}` at `{path}`"
            ));
            continue;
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
