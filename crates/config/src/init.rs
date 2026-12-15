use std::collections::{BTreeMap, BTreeSet};

use camino::{Utf8Path, Utf8PathBuf};
use serde_json::Value as JsonValue;

use crate::discovery::validate_config_for_root;
use crate::{ConfigError, PhpConfig, ProjectConfig, ProjectConfigFile, validate_project_env_shape};
use pv_fs::{metadata, path_entry_exists, read_optional_to_string, read_to_string};

const SUPPORTED_PHP_TRACKS: &[&str] = &["8.3", "8.4", "8.5"];
/// Client settings rather than connection keys. An inherited value, such as a project-wide AWS
/// region, is kept and must not move an allocation's connection keys to a prefix.
const PREFIX_NEUTRAL_ENV_KEYS: &[&str] = &["AWS_DEFAULT_REGION", "AWS_USE_PATH_STYLE_ENDPOINT"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectInitDetection {
    pub config_file: ProjectConfigFile,
    pub signals: Vec<ProjectInitSignal>,
    pub suggested_php: String,
    pub suggested_root: Option<Utf8PathBuf>,
    pub include_app_url: bool,
    pub include_vite_tls: bool,
    pub resources: BTreeMap<ProjectInitResourceName, ProjectInitResourceDetection>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectInitSignal {
    pub label: String,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectInitResourceDetection {
    pub selected: bool,
    pub reason: String,
    pub default_allocations: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectInitSelection {
    pub php: String,
    pub root: Option<Utf8PathBuf>,
    pub include_app_url: bool,
    pub include_vite_tls: bool,
    pub resources: BTreeMap<ProjectInitResourceName, ProjectInitResourceSelection>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectInitResourceSelection {
    pub selected: bool,
    pub track: String,
    pub allocations: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ProjectInitResourceName {
    Mailpit,
    Mysql,
    Postgres,
    Redis,
    Rustfs,
}

impl ProjectInitResourceName {
    pub fn config_key(self) -> &'static str {
        match self {
            Self::Mailpit => "mailpit",
            Self::Mysql => "mysql",
            Self::Postgres => "postgres",
            Self::Redis => "redis",
            Self::Rustfs => "rustfs",
        }
    }
}

pub fn detect_project_init(project_root: &Utf8Path) -> Result<ProjectInitDetection, ConfigError> {
    let config_file = ProjectConfigFile::read_from_root(project_root)?;
    let project_root = config_file
        .path
        .parent()
        .map(Utf8Path::to_path_buf)
        .ok_or_else(|| ConfigError::ProjectRootNotDirectory {
            path: project_root.to_path_buf(),
        })?;
    let env = read_env_shape(&project_root)?;
    let composer = read_json_file(&project_root.join("composer.json"))?;
    let package = read_json_file(&project_root.join("package.json"))?;
    let laravel_detected = is_laravel_project(&project_root, composer.as_ref())?;
    let vite_detected = package_has_key(package.as_ref(), "devDependencies", "vite")
        || package_has_key(package.as_ref(), "dependencies", "vite");
    let mut signals = Vec::new();

    if laravel_detected {
        signals.push(ProjectInitSignal {
            label: "Laravel".to_string(),
            detail: "Detected composer.json, artisan, and Laravel project files".to_string(),
        });
    }
    if vite_detected {
        signals.push(ProjectInitSignal {
            label: "Vite".to_string(),
            detail: "Detected Vite in package.json".to_string(),
        });
    }

    let suggested_php = composer
        .as_ref()
        .and_then(detect_php_track_from_composer)
        .unwrap_or_else(|| "latest".to_string());
    let public = project_root.join("public");
    let suggested_root = if path_entry_exists(&public)? && metadata(&public)?.is_dir() {
        Some(Utf8PathBuf::from("public"))
    } else {
        None
    };
    let include_app_url = env.contains_key("APP_URL") || laravel_detected;
    let include_vite_tls = vite_detected && config_file.config.proxy_port.is_none();
    let resources = detect_resources(&env);

    Ok(ProjectInitDetection {
        config_file,
        signals,
        suggested_php,
        suggested_root,
        include_app_url,
        include_vite_tls,
        resources,
    })
}

pub fn default_project_init_selection(detection: &ProjectInitDetection) -> ProjectInitSelection {
    let config = &detection.config_file.config;
    let resources = detection
        .resources
        .iter()
        .map(|(name, detected)| {
            let existing = config.resources.get(name.config_key());
            let existing_allocations =
                existing.map(|resource| resource.allocations.keys().cloned().collect());

            (
                *name,
                ProjectInitResourceSelection {
                    selected: detected.selected || existing.is_some(),
                    track: existing
                        .and_then(|resource| resource.track.clone())
                        .unwrap_or_else(|| "latest".to_string()),
                    allocations: existing_allocations
                        .unwrap_or_else(|| detected.default_allocations.clone()),
                },
            )
        })
        .collect();

    ProjectInitSelection {
        php: config
            .php
            .as_ref()
            .and_then(PhpConfig::version_selector)
            .map(str::to_string)
            .unwrap_or_else(|| detection.suggested_php.clone()),
        root: config
            .root
            .clone()
            .or_else(|| detection.suggested_root.clone()),
        include_app_url: detection.include_app_url || config.env.contains_key("APP_URL"),
        include_vite_tls: detection.include_vite_tls,
        resources,
    }
}

pub fn render_project_init_config(
    detection: &ProjectInitDetection,
    selection: &ProjectInitSelection,
) -> Result<ProjectConfig, ConfigError> {
    let mut config = detection.config_file.config.clone();
    if config.proxy_port.is_none() {
        config.php.get_or_insert_with(PhpConfig::default).version = Some(selection.php.clone());
        config.root = selection.root.clone();
        if selection.include_vite_tls {
            config
                .env
                .entry("VITE_DEV_SERVER_CERT".to_string())
                .or_insert_with(|| "${tls.cert}".to_string());
            config
                .env
                .entry("VITE_DEV_SERVER_KEY".to_string())
                .or_insert_with(|| "${tls.key}".to_string());
        }
    }
    if selection.include_app_url {
        config
            .env
            .entry("APP_URL".to_string())
            .or_insert_with(|| "${url}".to_string());
    }
    merge_resources(&mut config, selection);

    let content = config.to_yaml()?;
    let config = ProjectConfig::parse(&content)?;
    let project_root = detection.config_file.path.parent().ok_or_else(|| {
        ConfigError::ProjectRootNotDirectory {
            path: detection.config_file.path.clone(),
        }
    })?;
    let config = validate_config_for_root(project_root, config)?;
    validate_project_env_shape(&config)?;

    Ok(config)
}

fn read_json_file(path: &Utf8Path) -> Result<Option<JsonValue>, ConfigError> {
    let Some(contents) = read_optional_to_string(path)? else {
        return Ok(None);
    };
    serde_json::from_str(&contents)
        .map(Some)
        .map_err(|source| ConfigError::InvalidInitJson {
            path: path.to_owned(),
            reason: source.to_string(),
        })
}

fn read_env_shape(project_root: &Utf8Path) -> Result<BTreeMap<String, String>, ConfigError> {
    for name in [".env.example", ".env"] {
        let path = project_root.join(name);
        if path_entry_exists(&path)? {
            return read_env_file(&path);
        }
    }
    Ok(BTreeMap::new())
}

fn read_env_file(path: &Utf8Path) -> Result<BTreeMap<String, String>, ConfigError> {
    let mut values = BTreeMap::new();
    let contents = read_to_string(path)?;
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            values.insert(
                key.trim().to_string(),
                trim_env_value(value.trim()).to_string(),
            );
        }
    }

    Ok(values)
}

fn trim_env_value(value: &str) -> &str {
    value.trim_matches('"').trim_matches('\'')
}

fn is_laravel_project(
    project_root: &Utf8Path,
    composer: Option<&JsonValue>,
) -> Result<bool, ConfigError> {
    if !package_has_key(composer, "require", "laravel/framework")
        || !path_entry_exists(&project_root.join("artisan"))?
    {
        return Ok(false);
    }

    for relative_path in ["bootstrap/app.php", "config/app.php", "public/index.php"] {
        if path_entry_exists(&project_root.join(relative_path))? {
            return Ok(true);
        }
    }

    Ok(false)
}

fn package_has_key(package: Option<&JsonValue>, section: &str, key: &str) -> bool {
    package
        .and_then(|package| package.get(section))
        .and_then(JsonValue::as_object)
        .is_some_and(|dependencies| dependencies.contains_key(key))
}

fn detect_php_track_from_composer(composer: &JsonValue) -> Option<String> {
    let constraint = composer.get("require")?.as_object()?.get("php")?.as_str()?;
    let constraint = constraint.trim();
    let version = constraint
        .strip_prefix("==")
        .or_else(|| constraint.strip_prefix(['^', '~', '=']))
        .unwrap_or(constraint);
    let mut parts = version.split('.');
    let track = format!("{}.{}", parts.next()?, parts.next()?);
    if !SUPPORTED_PHP_TRACKS.contains(&track.as_str()) {
        return None;
    }
    parts
        .all(|part| {
            matches!(part, "*" | "x" | "X")
                || (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .then_some(track)
}

fn detect_resources(
    env: &BTreeMap<String, String>,
) -> BTreeMap<ProjectInitResourceName, ProjectInitResourceDetection> {
    let mut resources = BTreeMap::new();
    let mut add = |name, selected, reason: &str, allocations: &[&str]| {
        resources.insert(
            name,
            ProjectInitResourceDetection {
                selected,
                reason: reason.to_string(),
                default_allocations: allocations.iter().map(|name| (*name).to_owned()).collect(),
            },
        );
    };
    let connection = env.get("DB_CONNECTION").map_or("", String::as_str);
    for (name, label, selected) in [
        (
            ProjectInitResourceName::Mysql,
            "MySQL",
            connection == "mysql",
        ),
        (
            ProjectInitResourceName::Postgres,
            "Postgres",
            matches!(connection, "pgsql" | "postgres"),
        ),
    ] {
        let reason = if selected {
            format!("Detected DB_CONNECTION={connection}")
        } else {
            format!("No strong {label} signal")
        };
        add(name, selected, &reason, &["app"]);
    }
    let has_any = |keys: &[&str]| keys.iter().any(|&key| env.contains_key(key));
    add(
        ProjectInitResourceName::Redis,
        has_any(&["REDIS_HOST", "REDIS_URL"])
            || [
                "CACHE_STORE",
                "CACHE_DRIVER",
                "SESSION_DRIVER",
                "QUEUE_CONNECTION",
            ]
            .iter()
            .any(|&key| env.get(key).is_some_and(|value| value == "redis")),
        "Detected Redis-compatible env keys when selected",
        &["cache"],
    );
    add(
        ProjectInitResourceName::Mailpit,
        env.get("MAIL_MAILER").is_some_and(|value| value == "smtp")
            || has_any(&["MAIL_HOST", "MAIL_PORT", "MAIL_FROM_ADDRESS"]),
        "Detected SMTP mail env keys when selected",
        &[],
    );
    add(
        ProjectInitResourceName::Rustfs,
        env.keys()
            .any(|key| key.starts_with("AWS_") || key.starts_with("S3_")),
        "Detected AWS/S3 env keys when selected",
        &["uploads"],
    );
    resources
}

fn merge_resources(config: &mut ProjectConfig, selection: &ProjectInitSelection) {
    let mut used = config
        .env
        .keys()
        .chain(
            config
                .resources
                .values()
                .flat_map(|resource| resource.env.keys()),
        )
        .cloned()
        .collect::<BTreeSet<_>>();

    // Resource defaults only defer to project and resource keys. Allocations also
    // defer to every existing allocation, including ones not selected this time.
    let mailpit = ProjectInitResourceName::Mailpit;
    if selection
        .resources
        .get(&mailpit)
        .is_some_and(|resource| resource.selected)
    {
        let resource = config
            .resources
            .entry(mailpit.config_key().to_owned())
            .or_default();
        for (key, value) in [
            ("MAIL_MAILER", "smtp"),
            ("MAIL_HOST", "${smtp_host}"),
            ("MAIL_PORT", "${smtp_port}"),
        ] {
            if used.insert(key.to_owned()) {
                resource.env.insert(key.to_owned(), value.to_owned());
            }
        }
    }
    used.extend(
        config
            .resources
            .values()
            .flat_map(|resource| resource.allocations.values())
            .flat_map(|allocation| allocation.env.keys().cloned()),
    );

    for (&name, selection) in &selection.resources {
        if !selection.selected {
            continue;
        }
        let resource = config
            .resources
            .entry(name.config_key().to_owned())
            .or_default();
        resource.track = Some(selection.track.clone());
        let defaults: &[(&str, &str)] = match name {
            ProjectInitResourceName::Mysql | ProjectInitResourceName::Postgres => &[
                (
                    "DB_CONNECTION",
                    if name == ProjectInitResourceName::Mysql {
                        "mysql"
                    } else {
                        "pgsql"
                    },
                ),
                ("DB_HOST", "${host}"),
                ("DB_PORT", "${port}"),
                ("DB_DATABASE", "${database}"),
                ("DB_USERNAME", "${username}"),
                ("DB_PASSWORD", "${password}"),
            ],
            ProjectInitResourceName::Redis => &[
                ("REDIS_HOST", "${host}"),
                ("REDIS_PORT", "${port}"),
                ("REDIS_PREFIX", "${prefix}"),
            ],
            ProjectInitResourceName::Rustfs => &[
                ("AWS_ENDPOINT", "${endpoint}"),
                ("AWS_BUCKET", "${bucket}"),
                ("AWS_DEFAULT_REGION", "us-east-1"),
                ("AWS_USE_PATH_STYLE_ENDPOINT", "true"),
                ("AWS_ACCESS_KEY_ID", "${access_key}"),
                ("AWS_SECRET_ACCESS_KEY", "${secret_key}"),
            ],
            ProjectInitResourceName::Mailpit => &[],
        };
        let mut seen = BTreeSet::new();
        for allocation in &selection.allocations {
            if seen.insert(allocation) {
                let entry = resource.allocations.entry(allocation.clone()).or_default();
                merge_allocation_env(name, allocation, &mut entry.env, &mut used, defaults);
            }
        }
    }
}

fn merge_allocation_env(
    resource: ProjectInitResourceName,
    allocation: &str,
    env: &mut BTreeMap<String, String>,
    used: &mut BTreeSet<String>,
    defaults: &[(&str, &str)],
) {
    let allocation = allocation.replace('-', "_").to_ascii_uppercase();
    let qualified = format!(
        "{}_{allocation}",
        resource.config_key().to_ascii_uppercase()
    );
    let prefixes = [
        String::new(),
        format!("{allocation}_"),
        format!("{qualified}_"),
    ]
    .into_iter()
    .chain((2_usize..).map(|suffix| format!("{qualified}_{suffix}_")));
    for prefix in prefixes {
        if defaults.iter().any(|&(key, _)| {
            let candidate = format!("{prefix}{key}");
            !PREFIX_NEUTRAL_ENV_KEYS.contains(&key)
                && !env.contains_key(key)
                && !env.contains_key(&candidate)
                && used.contains(&candidate)
        }) {
            continue;
        }
        for &(key, value) in defaults {
            let candidate = format!("{prefix}{key}");
            if !env.contains_key(key) && used.insert(candidate.clone()) {
                env.insert(candidate, value.to_owned());
            }
        }
        break;
    }
}
