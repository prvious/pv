use std::collections::BTreeMap;

use camino::{Utf8Path, Utf8PathBuf};
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use state::ProjectMode;

use crate::env::value_uses_serving_placeholder;

const DEFAULT_ENV_FILE: &str = ".env";

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProjectConfig {
    #[serde(skip_serializing_if = "is_true")]
    pub serve: bool,
    #[serde(rename = "proxy", skip_serializing_if = "Option::is_none")]
    pub proxy_port: Option<u16>,
    #[serde(skip_serializing_if = "is_default_env_file")]
    pub env_file: Utf8PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub php: Option<PhpConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<Utf8PathBuf>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "ProjectHooks::is_empty")]
    pub hooks: ProjectHooks,
    #[serde(flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub resources: BTreeMap<String, ResourceConfig>,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            serve: true,
            proxy_port: None,
            env_file: DEFAULT_ENV_FILE.into(),
            php: None,
            root: None,
            env: BTreeMap::new(),
            hooks: ProjectHooks::default(),
            resources: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct ProjectHooks {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub prepare: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub setup: Vec<String>,
}

impl ProjectHooks {
    /// All commands in approval order, including both phases.
    pub fn commands(&self) -> impl Iterator<Item = &String> {
        self.prepare.iter().chain(&self.setup)
    }

    pub fn is_empty(&self) -> bool {
        self.prepare.is_empty() && self.setup.is_empty()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectConfigFile {
    pub path: Utf8PathBuf,
    pub exists: bool,
    pub config: ProjectConfig,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhpConfig {
    pub version: Option<String>,
    pub extensions: Vec<String>,
}

impl PhpConfig {
    pub fn version(version: impl Into<String>) -> Self {
        Self {
            version: Some(version.into()),
            extensions: Vec::new(),
        }
    }

    pub fn version_selector(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

impl Serialize for PhpConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.extensions.is_empty()
            && let Some(version) = &self.version
        {
            return version.serialize(serializer);
        }

        let field_count =
            usize::from(self.version.is_some()) + usize::from(!self.extensions.is_empty());
        let mut map = serializer.serialize_map(Some(field_count))?;
        if let Some(version) = &self.version {
            map.serialize_entry("version", version)?;
        }
        if !self.extensions.is_empty() {
            map.serialize_entry("extensions", &self.extensions)?;
        }
        map.end()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct ResourceConfig {
    #[serde(rename = "version", skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub allocations: BTreeMap<String, AllocationConfig>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct AllocationConfig {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl ProjectConfig {
    pub const fn project_mode(&self) -> ProjectMode {
        if self.serve {
            ProjectMode::Served
        } else {
            ProjectMode::ResourceOnly
        }
    }

    pub fn active_proxy_port(&self) -> Option<u16> {
        self.proxy_port.filter(|_| self.serve)
    }

    pub fn requested_php_extensions(&self) -> &[String] {
        self.php.as_ref().map_or(&[], |php| &php.extensions)
    }

    pub fn serves_php(&self) -> bool {
        self.serve && self.proxy_port.is_none()
    }

    fn env_values(&self) -> impl Iterator<Item = &String> {
        self.env
            .values()
            .chain(self.resources.values().flat_map(|resource| {
                resource.env.values().chain(
                    resource
                        .allocations
                        .values()
                        .flat_map(|allocation| allocation.env.values()),
                )
            }))
    }

    pub fn has_env_mappings(&self) -> bool {
        self.env_values().next().is_some()
    }

    pub fn uses_tls_placeholders(&self) -> bool {
        self.serve
            && self
                .env_values()
                .any(|value| value_uses_serving_placeholder(value, false))
    }

    /// Whether an env value sends exactly the Project's slug as the SMTP username, on its own or
    /// in a mail URL. Any text around it, such as a prefix, makes Mailpit tag mail differently.
    pub fn tags_mail(&self) -> bool {
        const USERNAME: &str = "${smtp_username}";
        self.env_values().any(|value| {
            value == USERNAME
                || value
                    .split_once("://")
                    .and_then(|(_, rest)| rest.strip_prefix(USERNAME))
                    .is_some_and(|rest| rest.starts_with([':', '@']))
        })
    }
}

const fn is_true(value: &bool) -> bool {
    *value
}

fn is_default_env_file(path: &Utf8Path) -> bool {
    path == Utf8Path::new(DEFAULT_ENV_FILE)
}
