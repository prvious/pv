use camino::{Utf8Path, Utf8PathBuf};
use state::{PvPaths, ReleaseChannel};

use crate::fs::write_atomically_with;
use crate::http::{ResourceHttpClient, parse_https_url};
use crate::{ArtifactManifest, ResourcesError, Result};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactManifestCache {
    cache_path: Utf8PathBuf,
    channel: ReleaseChannel,
}

#[derive(Debug)]
pub struct ArtifactManifestRefresh {
    pub manifest: ArtifactManifest,
    pub source: ArtifactManifestSource,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ArtifactManifestSource {
    Latest,
    Cached { reason: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManifestPolicy {
    LatestOnly,
    AllowCached,
}

impl ArtifactManifestCache {
    pub fn new(downloads_dir: impl Into<Utf8PathBuf>) -> Self {
        Self::for_channel(downloads_dir, ReleaseChannel::Stable)
    }

    pub fn for_machine(paths: &PvPaths) -> state::Result<Self> {
        Ok(Self::for_channel(
            paths.downloads(),
            ReleaseChannel::load(paths)?,
        ))
    }

    pub fn for_channel(downloads_dir: impl Into<Utf8PathBuf>, channel: ReleaseChannel) -> Self {
        let file = match channel {
            ReleaseChannel::Stable => "manifest.json",
            ReleaseChannel::Beta => "manifest-beta.json",
        };
        Self {
            cache_path: downloads_dir.into().join(file),
            channel,
        }
    }

    pub fn refresh(
        &self,
        policy: ManifestPolicy,
        manifest_url: &str,
        client: &(impl ResourceHttpClient + ?Sized),
    ) -> Result<ArtifactManifestRefresh> {
        if parse_https_url(manifest_url).is_none() {
            return Err(ResourcesError::InvalidManifestUrl {
                url: manifest_url.to_owned(),
            });
        }

        let json = match client.get_text(manifest_url) {
            Ok(json) => json,
            Err(error @ ResourcesError::HttpRequestFailed { .. })
            | Err(
                error @ ResourcesError::HttpStatusFailed {
                    status_code: 500..=599,
                    ..
                },
            ) if policy == ManifestPolicy::AllowCached => {
                return self.fallback(manifest_url, error);
            }
            Err(error) => return Err(error),
        };
        let manifest = match ArtifactManifest::parse_for_channel(&json, self.channel) {
            Ok(manifest) => manifest,
            Err(error @ ResourcesError::RequiresNewerPv { .. }) => return Err(error),
            Err(error) if policy == ManifestPolicy::AllowCached => {
                return self.fallback(manifest_url, error);
            }
            Err(error) => return Err(error),
        };
        if !state::fs::sensitive_file_matches(&self.cache_path, &json) {
            write_atomically_with(&self.cache_path, |writer| {
                writer
                    .write_all(json.as_bytes())
                    .map_err(|source| pv_fs::Error::new(&self.cache_path, source).into())
            })?;
        }

        Ok(ArtifactManifestRefresh {
            manifest,
            source: ArtifactManifestSource::Latest,
        })
    }

    fn fallback(
        &self,
        manifest_url: &str,
        refresh_error: ResourcesError,
    ) -> Result<ArtifactManifestRefresh> {
        let manifest =
            self.load_cached()
                .map_err(|cache_error| ResourcesError::ManifestUnavailable {
                    url: manifest_url.to_string(),
                    cache_path: self.cache_path.to_string(),
                    reason: format!("{refresh_error}; cache fallback failed: {cache_error}"),
                })?;
        Ok(ArtifactManifestRefresh {
            manifest,
            source: ArtifactManifestSource::Cached {
                reason: refresh_error.to_string(),
            },
        })
    }

    pub fn load_cached(&self) -> Result<ArtifactManifest> {
        let json = pv_fs::read_to_string(&self.cache_path)?;

        ArtifactManifest::parse_for_channel(&json, self.channel)
    }

    pub fn path(&self) -> &Utf8Path {
        &self.cache_path
    }
}
