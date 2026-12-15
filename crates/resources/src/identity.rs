use crate::error::{ResourcesError, Result};
use std::fmt;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

macro_rules! identity {
    ($name:ident, $kind:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self> {
                validate_identity($kind, value.into()).map(Self)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }
    };
}

identity!(ResourceName, "resource name");
identity!(TrackName, "track");
identity!(ArtifactVersion, "artifact version");

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConcreteTrackName(TrackName);

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub struct Sha256Digest(String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PublishedAt(OffsetDateTime);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PvVersion {
    major: u64,
    minor: u64,
    patch: u64,
    raw: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackSelector {
    Latest,
    Track(TrackName),
}

impl ConcreteTrackName {
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if TrackSelector::is_reserved_alias(&value) {
            return Err(ResourcesError::ReservedTrackName { name: value });
        }

        TrackName::new(value).map(Self)
    }

    pub fn required(resource_name: &ResourceName, value: Option<&str>) -> Result<Self> {
        let Some(value) = value else {
            return Err(ResourcesError::MissingConcreteTrack {
                resource: resource_name.as_str().to_string(),
            });
        };

        Self::new(value)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn track_name(&self) -> &TrackName {
        &self.0
    }
}

impl TrackSelector {
    const LATEST_ALIAS: &'static str = "latest";

    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if Self::is_reserved_alias(&value) {
            Ok(Self::Latest)
        } else {
            TrackName::new(value).map(Self::Track)
        }
    }

    pub fn is_reserved_alias(value: &str) -> bool {
        value == Self::LATEST_ALIAS
    }
}

impl Sha256Digest {
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        let is_valid = value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit());

        if is_valid {
            Ok(Self(value.to_ascii_lowercase()))
        } else {
            Err(ResourcesError::InvalidIdentity {
                kind: "sha256",
                value,
            })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl PublishedAt {
    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        let parsed = OffsetDateTime::parse(&value, &Rfc3339)
            .map_err(|_| ResourcesError::InvalidPublishedAt { value })?;

        Ok(Self(parsed))
    }
}

impl PvVersion {
    pub fn current() -> Result<Self> {
        Self::parse(env!("CARGO_PKG_VERSION"))
    }

    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        let Some([major, minor, patch]) = state::version_components(&value) else {
            return Err(ResourcesError::InvalidIdentity {
                kind: "PV version",
                value,
            });
        };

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

impl fmt::Display for ConcreteTrackName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl fmt::Display for PvVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn validate_identity(kind: &'static str, value: String) -> Result<String> {
    let is_valid = !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));

    if is_valid {
        Ok(value)
    } else {
        Err(ResourcesError::InvalidIdentity { kind, value })
    }
}
