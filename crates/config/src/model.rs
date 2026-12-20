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
    #[serde(skip_serializing_if = "ProjectHooks::unconfigured")]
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
    pub(crate) prepare: Vec<HookStep>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) setup: Vec<HookStep>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum HookStep {
    Shared(String),
    Scoped { os: HookTargets, run: String },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum HookTargets {
    One(String),
    Many(Vec<String>),
}

impl HookStep {
    fn command(&self) -> Option<&String> {
        let host = std::env::consts::OS;
        match self {
            Self::Shared(command) => Some(command),
            Self::Scoped { os, run } => match os {
                HookTargets::One(name) => (name == host).then_some(run),
                HookTargets::Many(names) => names.iter().any(|name| name == host).then_some(run),
            },
        }
    }
}

impl ProjectHooks {
    // Writers must preserve steps that only run on a different operating system.
    fn unconfigured(&self) -> bool {
        self.prepare.is_empty() && self.setup.is_empty()
    }

    pub fn prepare(&self) -> impl Iterator<Item = &String> {
        self.prepare.iter().filter_map(HookStep::command)
    }

    pub fn setup(&self) -> impl Iterator<Item = &String> {
        self.setup.iter().filter_map(HookStep::command)
    }

    /// Host commands in approval order, including both phases.
    pub fn commands(&self) -> impl Iterator<Item = &String> {
        self.prepare().chain(self.setup())
    }

    pub fn is_empty(&self) -> bool {
        self.commands().next().is_none()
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
}

const fn is_true(value: &bool) -> bool {
    *value
}

fn is_default_env_file(path: &Utf8Path) -> bool {
    path == Utf8Path::new(DEFAULT_ENV_FILE)
}
