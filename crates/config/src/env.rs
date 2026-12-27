use std::collections::BTreeMap;

use camino::Utf8Path;
use state::PvPaths;
pub use state::{
    ProjectEnvAllocationContext as AllocationEnvContext,
    ProjectEnvResourceContext as ResourceEnvContext,
};

use crate::{ConfigError, ProjectConfig, Result, resolve_project_env_file_path};

pub const MANAGED_ENV_START_MARKER: &str = "# >>> PV MANAGED";
pub const MANAGED_ENV_END_MARKER: &str = "# <<< PV MANAGED";
const OVERRIDDEN_ENV_PREFIX: &str = "# pv: ";
const CREATED_PROJECT_ENV_FILE_MODE: u32 = 0o600;
/// Mailpit accepts any password, but SMTP clients need one to send the username.
const SMTP_PASSWORD: &str = "pv";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectEnvContext {
    pub project_slug: String,
    pub primary_hostname: String,
    pub tls_ca_path: String,
    pub tls_cert_path: String,
    pub tls_key_path: String,
    pub resources: BTreeMap<String, ResourceEnvContext>,
}

impl ProjectEnvContext {
    pub fn for_project(
        paths: &PvPaths,
        project_id: &str,
        project_slug: &str,
        served_hostname: Option<&str>,
        resources: BTreeMap<String, ResourceEnvContext>,
    ) -> Self {
        let context = Self {
            project_slug: project_slug.to_owned(),
            resources,
            ..Self::default()
        };
        let Some(hostname) = served_hostname else {
            return context;
        };
        Self {
            primary_hostname: hostname.to_owned(),
            tls_ca_path: paths.ca_certificate().to_string(),
            tls_cert_path: paths.project_tls_certificate(project_id).to_string(),
            tls_key_path: paths.project_tls_private_key(project_id).to_string(),
            ..context
        }
    }

    fn tls_path(&self, name: &str) -> Option<&str> {
        let path = match name {
            "tls.ca" => &self.tls_ca_path,
            "tls.cert" => &self.tls_cert_path,
            "tls.key" => &self.tls_key_path,
            _ => return None,
        };
        (!path.is_empty()).then_some(path)
    }

    fn resource_placeholders<'a>(
        &'a self,
        resource: &str,
        allocation: Option<&str>,
    ) -> Result<impl Fn(&str) -> Option<&'a str>> {
        let service =
            self.resources
                .get(resource)
                .ok_or_else(|| ConfigError::MissingResourceEnvContext {
                    resource: resource.to_owned(),
                })?;
        let allocation = allocation
            .map(|name| {
                service.allocations.get(name).ok_or_else(|| {
                    ConfigError::MissingAllocationEnvContext {
                        resource: resource.to_owned(),
                        allocation: name.to_owned(),
                    }
                })
            })
            .transpose()?;
        Ok(move |name: &str| {
            if let Some(path) = self.tls_path(name) {
                return Some(path);
            }
            if let Some(allocation) = allocation {
                if let Some(value) = allocation.values.get(name) {
                    return Some(value.as_str());
                }
                if name == "generated_name" && !allocation.generated_name.is_empty() {
                    return Some(allocation.generated_name.as_str());
                }
            }
            match name {
                // Only Mailpit's placeholder contract has these. It tags mail with the username.
                "smtp_username" => Some(self.project_slug.as_str()),
                "smtp_password" => Some(SMTP_PASSWORD),
                _ => service.values.get(name).map(String::as_str),
            }
        })
    }
}

pub type RenderedProjectEnv = BTreeMap<String, String>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedEnvBlockTransform {
    pub content: String,
    pub changed: bool,
}

pub fn render_project_env(
    config: &ProjectConfig,
    context: &ProjectEnvContext,
) -> Result<RenderedProjectEnv> {
    if config.serve && context.primary_hostname.is_empty() {
        return Err(ConfigError::MissingEnvContext {
            field: "project.primary_hostname".to_owned(),
            placeholder: "url".to_owned(),
        });
    }
    let url = format!("https://{}", context.primary_hostname);
    let mut rendered = RenderedProjectEnv::new();
    for (key, value) in &config.env {
        if !config.serve && value_uses_serving_placeholder(value, true) {
            continue;
        }
        let value = render_env_value(&format!("env.{key}"), value, |name| match name {
            "url" => Some(url.as_str()),
            _ => context.tls_path(name),
        })?;
        rendered.insert(key.clone(), value);
    }
    apply_resource_env(config, Some(context), &mut rendered)?;
    Ok(rendered)
}

pub fn validate_project_env_shape(config: &ProjectConfig) -> Result<()> {
    apply_resource_env(config, None, &mut RenderedProjectEnv::new())
}

/// Process each depth in order so allocations override resources and both override
/// the project. Before resources exist we check the same keys without rendering.
fn apply_resource_env(
    config: &ProjectConfig,
    context: Option<&ProjectEnvContext>,
    rendered: &mut RenderedProjectEnv,
) -> Result<()> {
    let resources = config
        .resources
        .iter()
        .map(|(name, resource)| (name, None, &resource.env));
    let allocations = config.resources.iter().flat_map(|(resource, config)| {
        config
            .allocations
            .iter()
            .map(move |(name, allocation)| (resource, Some(name.as_str()), &allocation.env))
    });

    let mut resource_keys = BTreeMap::new();
    let mut allocation_keys = BTreeMap::new();
    for (resource, allocation, env) in resources.chain(allocations) {
        if env.is_empty() {
            continue;
        }
        let keys = if allocation.is_some() {
            &mut allocation_keys
        } else {
            &mut resource_keys
        };
        let lookup = context
            .map(|project| project.resource_placeholders(resource, allocation))
            .transpose()?;
        let mut duplicate = None;
        for (key, value) in env {
            if !config.serve && value_uses_serving_placeholder(value, false) {
                continue;
            }
            let field = |resource: &str, allocation: Option<&str>| match allocation {
                Some(name) => format!("{resource}.allocations.{name}.env.{key}"),
                None => format!("{resource}.env.{key}"),
            };
            if let Some(lookup) = &lookup {
                let value = render_env_value(&field(resource, allocation), value, lookup)?;
                rendered.insert(key.clone(), value);
            }
            // Missing values within this mapping take precedence over sibling collisions.
            if duplicate.is_none()
                && let Some((first, name)) = keys.insert(key, (resource, allocation))
            {
                duplicate = Some(ConfigError::DuplicateRenderedEnvKey {
                    key: key.clone(),
                    first: field(first, name),
                    second: field(resource, allocation),
                });
            }
        }
        if let Some(error) = duplicate {
            return Err(error);
        }
    }
    Ok(())
}

pub fn format_project_env(rendered: &RenderedProjectEnv) -> String {
    let mut output = String::new();
    for (key, value) in rendered {
        output.push_str(key);
        output.push('=');
        output.push_str(&format_env_value(value));
        output.push('\n');
    }
    output
}

pub fn format_env_value(value: &str) -> String {
    if is_safe_unquoted_value(value) {
        return value.to_string();
    }

    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '$' => escaped.push_str("\\$"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character => escaped.push(character),
        }
    }

    format!("\"{escaped}\"")
}

pub fn transform_managed_env_block(
    existing_content: Option<&str>,
    rendered: &RenderedProjectEnv,
) -> Result<ManagedEnvBlockTransform> {
    let existing_content = existing_content.unwrap_or_default();
    let (lines, placement) = user_env_lines(existing_content)?;
    let mut updated = comment_overridden_assignments(&lines, rendered);
    if matches!(placement, ManagedBlock::Absent) && rendered.is_empty() {
        if updated == lines {
            // Leave line endings alone when there is no managed work to do.
            return Ok(ManagedEnvBlockTransform {
                content: existing_content.to_string(),
                changed: false,
            });
        }
    } else {
        let index = match placement {
            ManagedBlock::Single(index) => index,
            ManagedBlock::Absent | ManagedBlock::Multiple => updated.len(),
        };
        let assignments = format_project_env(rendered);
        updated.insert(
            index,
            format!("{MANAGED_ENV_START_MARKER}\n{assignments}{MANAGED_ENV_END_MARKER}"),
        );
    }
    let mut content = updated.join("\n");
    content.push('\n');
    Ok(ManagedEnvBlockTransform {
        changed: content != existing_content,
        content,
    })
}

/// Keep config errors distinct from a failed file read in both CLI and daemon diagnostics.
pub fn validate_managed_env_block<E: From<ConfigError> + From<pv_fs::Error>>(
    root: &Utf8Path,
    config: &ProjectConfig,
) -> std::result::Result<(), E> {
    let path = resolve_project_env_file_path(root, config)?;
    let content = state::fs::read_optional_to_string(&path)?;
    user_env_lines(content.as_deref().unwrap_or_default())?;
    Ok(())
}

pub fn write_project_env_file(
    path: &Utf8Path,
    rendered: &RenderedProjectEnv,
) -> Result<ManagedEnvBlockTransform> {
    let existing_content = pv_fs::read_optional_to_string(path)?;
    let existing_mode = if existing_content.is_some() {
        Some(pv_fs::file_mode(path)?)
    } else {
        None
    };
    let transform = transform_managed_env_block(existing_content.as_deref(), rendered)?;

    if transform.changed {
        let mode = existing_mode.unwrap_or(CREATED_PROJECT_ENV_FILE_MODE);
        pv_fs::write_with_mode(path, &transform.content, mode)?;
    }

    Ok(transform)
}

pub(crate) const TLS_PLACEHOLDERS: &[&str] = &["tls.ca", "tls.cert", "tls.key"];

pub(crate) enum EnvPart<'a> {
    Text(&'a str),
    Placeholder(&'a str),
}

/// Validation, serving detection and rendering must agree on escaped dollars.
pub(crate) fn env_parts<'a>(
    field: &'a str,
    mut value: &'a str,
) -> impl Iterator<Item = Result<EnvPart<'a>>> {
    std::iter::from_fn(move || {
        if value.is_empty() {
            return None;
        }
        let Some(rest) = value.strip_prefix('$') else {
            let (text, rest) = value.split_at(value.find('$').unwrap_or(value.len()));
            value = rest;
            return Some(Ok(EnvPart::Text(text)));
        };
        if let Some(rest) = rest.strip_prefix('$') {
            value = rest;
            return Some(Ok(EnvPart::Text("$")));
        }
        let Some(body) = rest.strip_prefix('{') else {
            value = rest;
            return Some(Err(ConfigError::InvalidEnvPlaceholder {
                field: field.to_string(),
                placeholder: "$".to_string(),
                reason: "literal dollar signs must be escaped as `$$`",
            }));
        };
        let Some((name, rest)) = body.split_once('}') else {
            let placeholder = value.to_string();
            value = "";
            return Some(Err(ConfigError::InvalidEnvPlaceholder {
                field: field.to_string(),
                placeholder,
                reason: "placeholder must end with `}`",
            }));
        };
        value = rest;
        Some(Ok(EnvPart::Placeholder(name)))
    })
}

pub(crate) fn value_uses_serving_placeholder(value: &str, project_scope: bool) -> bool {
    env_parts("env", value).any(|part| {
        matches!(part, Ok(EnvPart::Placeholder(name))
            if TLS_PLACEHOLDERS.contains(&name) || (project_scope && name == "url"))
    })
}

fn render_env_value<'a>(
    field: &str,
    value: &str,
    lookup: impl Fn(&str) -> Option<&'a str>,
) -> Result<String> {
    let mut rendered = String::new();
    for part in env_parts(field, value) {
        rendered.push_str(match part? {
            EnvPart::Text(text) => text,
            EnvPart::Placeholder(name) => {
                lookup(name).ok_or_else(|| ConfigError::MissingEnvContext {
                    field: field.to_string(),
                    placeholder: name.to_string(),
                })?
            }
        });
    }
    Ok(rendered)
}

fn is_safe_unquoted_value(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            !character.is_whitespace() && !matches!(character, '#' | '"' | '\'' | '\\' | '$')
        })
}

enum ManagedBlock {
    Absent,
    Single(usize),
    Multiple,
}

/// Strip complete blocks, remembering where to put a single one back.
/// Multiple blocks are folded into one at the end of the file.
fn user_env_lines(content: &str) -> Result<(Vec<&str>, ManagedBlock)> {
    let mut lines = Vec::new();
    let mut placement = ManagedBlock::Absent;
    let mut inside = false;
    for line in content.split_terminator('\n') {
        match line.trim_end_matches('\r') {
            MANAGED_ENV_START_MARKER if inside => {
                return Err(ConfigError::MalformedManagedEnvBlock {
                    reason: "nested start marker",
                });
            }
            MANAGED_ENV_START_MARKER => {
                inside = true;
                placement = match placement {
                    ManagedBlock::Absent => ManagedBlock::Single(lines.len()),
                    _ => ManagedBlock::Multiple,
                };
            }
            MANAGED_ENV_END_MARKER if !inside => {
                return Err(ConfigError::MalformedManagedEnvBlock {
                    reason: "end marker without start marker",
                });
            }
            MANAGED_ENV_END_MARKER => inside = false,
            line if !inside => lines.push(line),
            _ => {}
        }
    }
    if inside {
        return Err(ConfigError::MalformedManagedEnvBlock {
            reason: "start marker without end marker",
        });
    }
    Ok((lines, placement))
}

/// Comments out user-owned assignments of rendered keys and restores PV-commented lines whose
/// keys are no longer rendered. A multiline double-quoted value moves with its assignment, and its
/// continuation lines are never read as assignments. The line count stays unchanged.
fn comment_overridden_assignments(lines: &[&str], rendered: &RenderedProjectEnv) -> Vec<String> {
    let mut transformed = Vec::with_capacity(lines.len());
    // While a multiline value is open: whether its lines carry the PV prefix, and whether to
    // toggle it.
    let mut multiline_value = None;

    for &line in lines {
        let (tagged, toggle, content) = if let Some((tagged, toggle)) = multiline_value {
            let content = if tagged {
                line.strip_prefix(OVERRIDDEN_ENV_PREFIX).unwrap_or(line)
            } else {
                line
            };
            if has_closing_quote(content) {
                multiline_value = None;
            }
            (tagged, toggle, content)
        } else {
            let (tagged, toggle, content) = if let Some(key) = assignment_key(line) {
                (false, rendered.contains_key(key), line)
            } else if let Some(original) = line.strip_prefix(OVERRIDDEN_ENV_PREFIX)
                && let Some(key) = assignment_key(original)
            {
                (true, !rendered.contains_key(key), original)
            } else {
                transformed.push(line.to_owned());
                continue;
            };
            if opens_multiline_value(content) {
                multiline_value = Some((tagged, toggle));
            }
            (tagged, toggle, content)
        };

        transformed.push(match (toggle, tagged) {
            (false, _) => line.to_owned(),
            (true, false) => format!("{OVERRIDDEN_ENV_PREFIX}{line}"),
            (true, true) => content.to_string(),
        });
    }

    transformed
}

/// Whether an assignment's value opens a double quote that it does not close, which dotenv
/// parsers continue onto the following lines.
fn opens_multiline_value(assignment: &str) -> bool {
    assignment
        .split_once('=')
        .and_then(|(_, value)| value.strip_prefix('"'))
        .is_some_and(|value| !has_closing_quote(value))
}

fn has_closing_quote(text: &str) -> bool {
    let mut escaped = false;
    for character in text.chars() {
        match character {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return true,
            _ => {}
        }
    }

    false
}

fn assignment_key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    let assignment = line
        .strip_prefix("export")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(line, str::trim_start);
    let (key, _) = assignment.split_once('=')?;
    let key = key.trim();
    is_env_key(key).then_some(key)
}

pub(crate) fn is_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };

    let first_valid = first.is_ascii_uppercase() || first == b'_';
    let rest_valid =
        bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');

    first_valid && rest_valid
}
