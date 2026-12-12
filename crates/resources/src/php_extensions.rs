use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;

use camino::{Utf8Path, Utf8PathBuf};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use state::{PvPaths, StateError, fs};

use crate::{ResourcesError, Result, php_track_environment};

pub const PHP_EXTENSION_METADATA_PATH: &str = "share/pv/php-extensions.json";

/// The extensions every PV PHP build loads: the PHP recipe's `expected_extensions`, which each
/// release checks. A Project that lists one already has it, so PV neither loads nor ignores it.
pub const BUILT_IN_PHP_EXTENSIONS: &[&str] = &[
    "bcmath",
    "ctype",
    "curl",
    "dom",
    "exif",
    "fileinfo",
    "filter",
    "ftp",
    "gd",
    "hash",
    "iconv",
    "intl",
    "json",
    "libxml",
    "mbstring",
    "mysqli",
    "opcache",
    "openssl",
    "pcntl",
    "pcre",
    "pdo",
    "pdo_mysql",
    "pdo_pgsql",
    "pdo_sqlite",
    "phar",
    "posix",
    "session",
    "simplexml",
    "sockets",
    "sodium",
    "sqlite3",
    "tokenizer",
    "xml",
    "xmlreader",
    "xmlwriter",
    "zip",
    "zlib",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum PhpExtensionLoadKind {
    Extension,
    ZendExtension,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct PhpExtensionModule {
    pub name: String,
    pub load_kind: PhpExtensionLoadKind,
    pub relative_path: Utf8PathBuf,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhpExtensionResolution {
    pub requested: Vec<String>,
    pub loaded: Vec<PhpExtensionModule>,
    pub ignored: Vec<String>,
    pub missing_from_serving_build: BTreeSet<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhpExtensionModule {
    name: String,
    load_kind: String,
    path: String,
}

pub fn read_php_extension_metadata(
    artifact_root: &Utf8Path,
    resource: &str,
) -> Result<Vec<PhpExtensionModule>> {
    let path = artifact_root.join(PHP_EXTENSION_METADATA_PATH);
    if !fs::path_entry_exists(&path).map_err(|error| resources_error_from_state(error, resource))? {
        return Ok(Vec::new());
    }

    let source =
        fs::read_to_string(&path).map_err(|error| resources_error_from_state(error, resource))?;
    let raw_modules =
        serde_json::from_str::<Vec<RawPhpExtensionModule>>(&source).map_err(|error| {
            ResourcesError::InvalidArtifactLayout {
                resource: resource.to_string(),
                reason: format!("invalid PHP extension metadata: {error}"),
            }
        })?;

    let mut modules = Vec::new();
    let mut names = BTreeSet::new();
    for raw in raw_modules {
        let module = PhpExtensionModule::from_raw(raw, resource)?;
        if !names.insert(module.name.clone()) {
            return Err(ResourcesError::InvalidArtifactLayout {
                resource: resource.to_string(),
                reason: format!("duplicate PHP extension `{}`", module.name),
            });
        }
        let module_path = artifact_root.join(&module.relative_path);
        if !fs::path_is_file(&module_path)
            .map_err(|error| resources_error_from_state(error, resource))?
        {
            return Err(ResourcesError::InvalidArtifactLayout {
                resource: resource.to_string(),
                reason: format!("PHP extension module `{module_path}` is missing"),
            });
        }
        modules.push(module);
    }

    Ok(modules)
}

/// When a serving catalogue is required, use its module paths for extensions in both catalogues.
pub fn resolve_php_extension_catalogs(
    requested: &[String],
    standalone: Vec<PhpExtensionModule>,
    serving: Option<Vec<PhpExtensionModule>>,
) -> PhpExtensionResolution {
    let mut seen = BTreeSet::new();
    let mut available = BTreeSet::new();
    let mut ignored = Vec::new();
    let mut missing_from_serving_build = BTreeSet::new();

    for name in requested {
        if BUILT_IN_PHP_EXTENSIONS.contains(&name.as_str()) || !seen.insert(name.as_str()) {
            continue;
        }
        if !standalone.iter().any(|module| module.name == *name) {
            ignored.push(name.clone());
        } else if serving
            .as_ref()
            .is_some_and(|catalog| !catalog.iter().any(|module| module.name == *name))
        {
            ignored.push(name.clone());
            missing_from_serving_build.insert(name.clone());
        } else {
            available.insert(name.as_str());
        }
    }
    let loaded = serving
        .unwrap_or(standalone)
        .into_iter()
        .filter(|module| available.contains(module.name.as_str()))
        .collect();

    PhpExtensionResolution {
        requested: requested.to_vec(),
        loaded,
        ignored,
        missing_from_serving_build,
    }
}

pub fn resolve_persisted_php_extension_modules(
    artifact_root: &Utf8Path,
    loaded_extensions: &[String],
) -> Result<Vec<PhpExtensionModule>> {
    if loaded_extensions.is_empty() {
        return Ok(Vec::new());
    }

    let catalog = read_php_extension_metadata(artifact_root, "php")?;
    let mut loaded_unique = BTreeSet::new();

    for name in loaded_extensions {
        if !loaded_unique.insert(name.clone()) {
            continue;
        }
        if !catalog.iter().any(|module| module.name == *name) {
            return Err(ResourcesError::InvalidArtifactLayout {
                resource: "php".to_string(),
                reason: format!(
                    "persisted PHP extension `{name}` is missing from installed artifact metadata"
                ),
            });
        }
    }
    let loaded = catalog
        .into_iter()
        .filter(|module| loaded_unique.contains(&module.name))
        .collect();

    Ok(loaded)
}

pub fn ensure_php_runtime_overlay(
    paths: &PvPaths,
    runtime_key: &str,
    artifact_root: &Utf8Path,
    modules: &[PhpExtensionModule],
) -> Result<Utf8PathBuf> {
    let ini = modules
        .iter()
        .map(|module| {
            let directive = match module.load_kind {
                PhpExtensionLoadKind::Extension => "extension",
                PhpExtensionLoadKind::ZendExtension => "zend_extension",
            };
            let module_path = artifact_root.join(&module.relative_path);
            format!("{directive}={module_path}\n")
        })
        .collect::<String>();
    let digest = format!("{:x}", Sha256::digest(ini.as_bytes()));
    let conf_dir = paths
        .config()
        .join("php-runtimes")
        .join(runtime_key)
        .join(digest)
        .join("conf.d");
    let ini_path = conf_dir.join("50-pv-extensions.ini");

    // A shim can reuse a prepared overlay even when its sandbox denies writes to PV's home.
    if fs::read_to_string(&ini_path).ok().as_deref() != Some(ini.as_str()) {
        fs::write_sensitive_file(&ini_path, &ini)
            .map_err(|error| resources_error_from_state(error, "php"))?;
    }

    Ok(conf_dir)
}

pub fn php_runtime_environment(
    paths: &PvPaths,
    track: &str,
    runtime_key: &str,
    artifact_root: &Utf8Path,
    modules: &[PhpExtensionModule],
) -> Result<BTreeMap<String, String>> {
    let mut environment = php_track_environment(paths, track)
        .map_err(|error| resources_error_from_state(error, "php"))?;
    if !modules.is_empty() {
        let overlay = ensure_php_runtime_overlay(paths, runtime_key, artifact_root, modules)?;
        let scan_dir = environment
            .entry("PHP_INI_SCAN_DIR".to_string())
            .or_default();
        if !scan_dir.is_empty() {
            scan_dir.push(':');
        }
        scan_dir.push_str(overlay.as_str());
    }

    Ok(environment)
}

pub fn php_runtime_exec_environment(
    paths: &PvPaths,
    track: &str,
    runtime_key: &str,
    artifact_root: &Utf8Path,
    modules: &[PhpExtensionModule],
) -> Result<Vec<(OsString, OsString)>> {
    Ok(
        php_runtime_environment(paths, track, runtime_key, artifact_root, modules)?
            .into_iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect(),
    )
}

impl PhpExtensionModule {
    fn from_raw(raw: RawPhpExtensionModule, resource: &str) -> Result<Self> {
        validate_extension_name(&raw.name, resource)?;
        let relative_path = validate_relative_path(raw.path, resource)?;
        let load_kind = match raw.load_kind.as_str() {
            "extension" => PhpExtensionLoadKind::Extension,
            "zend_extension" => PhpExtensionLoadKind::ZendExtension,
            _ => {
                return Err(ResourcesError::InvalidArtifactLayout {
                    resource: resource.to_string(),
                    reason: format!("invalid PHP extension load kind `{}`", raw.load_kind),
                });
            }
        };

        Ok(Self {
            name: raw.name,
            load_kind,
            relative_path,
        })
    }
}

fn validate_extension_name(name: &str, resource: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if valid {
        return Ok(());
    }

    Err(ResourcesError::InvalidArtifactLayout {
        resource: resource.to_string(),
        reason: format!("invalid PHP extension name `{name}`"),
    })
}

fn validate_relative_path(path: String, resource: &str) -> Result<Utf8PathBuf> {
    let path = Utf8PathBuf::from(path);
    if path.as_str().is_empty()
        || path.as_str().contains('\\')
        || path.as_str().split('/').any(str::is_empty)
        || path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component.as_str(), "." | ".."))
    {
        return Err(ResourcesError::InvalidArtifactLayout {
            resource: resource.to_string(),
            reason: format!("invalid PHP extension path `{path}`"),
        });
    }

    Ok(path)
}

fn resources_error_from_state(error: StateError, resource: &str) -> ResourcesError {
    match error {
        StateError::Filesystem { path, source } => ResourcesError::Filesystem {
            path: path.to_string(),
            reason: source.to_string(),
        },
        error => ResourcesError::InvalidArtifactLayout {
            resource: resource.to_string(),
            reason: error.to_string(),
        },
    }
}
