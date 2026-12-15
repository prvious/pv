use std::collections::BTreeMap;

use camino::Utf8Path;
use state::PvPaths;
pub use state::{
    ProjectEnvAllocationContext as AllocationEnvContext,
    ProjectEnvResourceContext as ResourceEnvContext,
};

use crate::{ConfigError, ProjectConfig};

pub const MANAGED_ENV_START_MARKER: &str = "# >>> PV MANAGED";
pub const MANAGED_ENV_END_MARKER: &str = "# <<< PV MANAGED";
const OVERRIDDEN_ENV_PREFIX: &str = "# pv: ";
const CREATED_PROJECT_ENV_FILE_MODE: u32 = 0o600;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectEnvContext {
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
        served_hostname: Option<&str>,
        resources: BTreeMap<String, ResourceEnvContext>,
    ) -> Self {
        let Some(hostname) = served_hostname else {
            return Self {
                resources,
                ..Self::default()
            };
        };
        Self {
            primary_hostname: hostname.to_owned(),
            tls_ca_path: paths.ca_certificate().to_string(),
            tls_cert_path: paths.project_tls_certificate(project_id).to_string(),
            tls_key_path: paths.project_tls_private_key(project_id).to_string(),
            resources,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RenderedProjectEnv {
    pub values: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedEnvBlockTransform {
    pub content: String,
    pub changed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RenderedEnvEntry {
    source: String,
    value: String,
}

pub fn render_project_env(
    config: &ProjectConfig,
    context: &ProjectEnvContext,
) -> Result<RenderedProjectEnv, ConfigError> {
    let mut project_values = project_context_values(context, config.serve)?;
    let mut values = render_mapping("env", &config.env, &project_values, config.serve, true)?
        .into_iter()
        .map(|(key, entry)| (key, entry.value))
        .collect::<BTreeMap<_, _>>();
    project_values.remove("url");

    let mut resource_values = BTreeMap::new();
    for (resource, resource_config) in &config.resources {
        if resource_config.env.is_empty() {
            continue;
        }

        let resource_context = context.resources.get(resource).ok_or_else(|| {
            ConfigError::MissingResourceEnvContext {
                resource: resource.clone(),
            }
        })?;
        let context_values = resource_context_values(&project_values, resource_context);
        let rendered = render_mapping(
            &format!("{resource}.env"),
            &resource_config.env,
            &context_values,
            config.serve,
            false,
        )?;
        insert_same_depth_entries(&mut resource_values, rendered)?;
    }
    values.extend(
        resource_values
            .into_iter()
            .map(|(key, entry)| (key, entry.value)),
    );

    let mut allocation_values = BTreeMap::new();
    for (resource, resource_config) in &config.resources {
        for (allocation, allocation_config) in &resource_config.allocations {
            if allocation_config.env.is_empty() {
                continue;
            }

            let resource_context = context.resources.get(resource).ok_or_else(|| {
                ConfigError::MissingResourceEnvContext {
                    resource: resource.clone(),
                }
            })?;
            let allocation_context =
                resource_context
                    .allocations
                    .get(allocation)
                    .ok_or_else(|| ConfigError::MissingAllocationEnvContext {
                        resource: resource.clone(),
                        allocation: allocation.clone(),
                    })?;
            let context_values =
                allocation_context_values(&project_values, resource_context, allocation_context);
            let rendered = render_mapping(
                &format!("{resource}.allocations.{allocation}.env"),
                &allocation_config.env,
                &context_values,
                config.serve,
                false,
            )?;
            insert_same_depth_entries(&mut allocation_values, rendered)?;
        }
    }
    values.extend(
        allocation_values
            .into_iter()
            .map(|(key, entry)| (key, entry.value)),
    );

    Ok(RenderedProjectEnv { values })
}

pub fn validate_project_env_shape(config: &ProjectConfig) -> Result<(), ConfigError> {
    let mut resource_values = BTreeMap::new();
    for (resource, resource_config) in &config.resources {
        for (key, value) in &resource_config.env {
            if !config.serve && value_uses_serving_placeholder(value, false) {
                continue;
            }
            insert_same_depth_key(&mut resource_values, key, format!("{resource}.env.{key}"))?;
        }
    }

    let mut allocation_values = BTreeMap::new();
    for (resource, resource_config) in &config.resources {
        for (allocation, allocation_config) in &resource_config.allocations {
            for (key, value) in &allocation_config.env {
                if !config.serve && value_uses_serving_placeholder(value, false) {
                    continue;
                }
                insert_same_depth_key(
                    &mut allocation_values,
                    key,
                    format!("{resource}.allocations.{allocation}.env.{key}"),
                )?;
            }
        }
    }

    Ok(())
}

pub fn format_project_env(rendered: &RenderedProjectEnv) -> String {
    if rendered.values.is_empty() {
        return String::new();
    }

    let mut lines = rendered
        .values
        .iter()
        .map(|(key, value)| format!("{key}={}", format_env_value(value)))
        .collect::<Vec<_>>()
        .join("\n");
    lines.push('\n');
    lines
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
) -> Result<ManagedEnvBlockTransform, ConfigError> {
    let existing_content = existing_content.unwrap_or_default();
    let lines = split_env_lines(existing_content);
    let blocks = managed_blocks(&lines)?;
    let overridden_lines = comment_overridden_assignments(&lines, &blocks, rendered);
    if rendered.values.is_empty() && blocks.is_empty() && overridden_lines == lines {
        return Ok(ManagedEnvBlockTransform {
            content: existing_content.to_string(),
            changed: false,
        });
    }
    let lines = overridden_lines;
    let block_lines = managed_block_lines(rendered);

    let transformed_lines = if blocks.is_empty() && rendered.values.is_empty() {
        lines
    } else if blocks.is_empty() {
        append_managed_block(lines, block_lines)
    } else if let [(start, end)] = blocks.as_slice() {
        replace_managed_block(lines, *start, *end, block_lines)
    } else {
        fold_managed_blocks(lines, &blocks, block_lines)
    };
    let content = join_env_lines(&transformed_lines);

    Ok(ManagedEnvBlockTransform {
        changed: content != existing_content,
        content,
    })
}

pub fn validate_managed_env_block(existing_content: Option<&str>) -> Result<(), ConfigError> {
    let existing_content = existing_content.unwrap_or_default();
    let lines = split_env_lines(existing_content);
    managed_blocks(&lines)?;

    Ok(())
}

pub fn write_project_env_file(
    path: &Utf8Path,
    rendered: &RenderedProjectEnv,
) -> Result<ManagedEnvBlockTransform, ConfigError> {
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

fn project_context_values(
    context: &ProjectEnvContext,
    serve: bool,
) -> Result<BTreeMap<String, String>, ConfigError> {
    if serve && context.primary_hostname.is_empty() {
        return Err(ConfigError::MissingEnvContext {
            field: "project.primary_hostname".to_string(),
            placeholder: "url".to_string(),
        });
    }

    let mut values = BTreeMap::new();
    if !context.primary_hostname.is_empty() {
        values.insert(
            "url".to_string(),
            format!("https://{}", context.primary_hostname),
        );
    }
    if !context.tls_ca_path.is_empty() {
        values.insert("tls.ca".to_string(), context.tls_ca_path.clone());
    }
    if !context.tls_cert_path.is_empty() {
        values.insert("tls.cert".to_string(), context.tls_cert_path.clone());
    }
    if !context.tls_key_path.is_empty() {
        values.insert("tls.key".to_string(), context.tls_key_path.clone());
    }

    Ok(values)
}

fn resource_context_values(
    project_values: &BTreeMap<String, String>,
    resource_context: &ResourceEnvContext,
) -> BTreeMap<String, String> {
    let mut values = resource_context.values.clone();
    values.extend(project_values.clone());
    values
}

fn allocation_context_values(
    project_values: &BTreeMap<String, String>,
    resource_context: &ResourceEnvContext,
    allocation_context: &AllocationEnvContext,
) -> BTreeMap<String, String> {
    let mut values = resource_context.values.clone();
    if !allocation_context.generated_name.is_empty() {
        values.insert(
            "generated_name".to_string(),
            allocation_context.generated_name.clone(),
        );
    }
    values.extend(allocation_context.values.clone());
    values.extend(project_values.clone());
    values
}

fn render_mapping(
    field: &str,
    mapping: &BTreeMap<String, String>,
    context_values: &BTreeMap<String, String>,
    serve: bool,
    project_scope: bool,
) -> Result<BTreeMap<String, RenderedEnvEntry>, ConfigError> {
    let mut rendered = BTreeMap::new();

    for (key, value) in mapping {
        if !serve && value_uses_serving_placeholder(value, project_scope) {
            continue;
        }
        let field = format!("{field}.{key}");
        let value = render_env_value(&field, value, context_values)?;
        rendered.insert(
            key.clone(),
            RenderedEnvEntry {
                source: field,
                value,
            },
        );
    }

    Ok(rendered)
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
) -> impl Iterator<Item = Result<EnvPart<'a>, ConfigError>> {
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

fn render_env_value(
    field: &str,
    value: &str,
    context_values: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    let mut rendered = String::new();
    for part in env_parts(field, value) {
        rendered.push_str(match part? {
            EnvPart::Text(text) => text,
            EnvPart::Placeholder(name) => {
                context_values
                    .get(name)
                    .ok_or_else(|| ConfigError::MissingEnvContext {
                        field: field.to_string(),
                        placeholder: name.to_string(),
                    })?
            }
        });
    }
    Ok(rendered)
}

fn insert_same_depth_entries(
    entries: &mut BTreeMap<String, RenderedEnvEntry>,
    new_entries: BTreeMap<String, RenderedEnvEntry>,
) -> Result<(), ConfigError> {
    for (key, entry) in new_entries {
        if let Some(existing) = entries.get(&key) {
            return Err(ConfigError::DuplicateRenderedEnvKey {
                key,
                first: existing.source.clone(),
                second: entry.source,
            });
        }
        entries.insert(key, entry);
    }

    Ok(())
}

fn insert_same_depth_key(
    entries: &mut BTreeMap<String, String>,
    key: &str,
    source: String,
) -> Result<(), ConfigError> {
    if let Some(existing) = entries.get(key) {
        return Err(ConfigError::DuplicateRenderedEnvKey {
            key: key.to_string(),
            first: existing.clone(),
            second: source,
        });
    }
    entries.insert(key.to_string(), source);

    Ok(())
}

fn is_safe_unquoted_value(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            !character.is_whitespace() && !matches!(character, '#' | '"' | '\'' | '\\' | '$')
        })
}

fn split_env_lines(content: &str) -> Vec<String> {
    if content.is_empty() {
        return Vec::new();
    }

    let mut lines = content
        .split('\n')
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect::<Vec<_>>();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn join_env_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }

    let mut content = lines.join("\n");
    content.push('\n');
    content
}

fn managed_blocks(lines: &[String]) -> Result<Vec<(usize, usize)>, ConfigError> {
    let mut blocks = Vec::new();
    let mut current_start = None;

    for (index, line) in lines.iter().enumerate() {
        if line == MANAGED_ENV_START_MARKER {
            if current_start.is_some() {
                return Err(ConfigError::MalformedManagedEnvBlock {
                    reason: "nested start marker",
                });
            }
            current_start = Some(index);
            continue;
        }

        if line == MANAGED_ENV_END_MARKER {
            let Some(start) = current_start.take() else {
                return Err(ConfigError::MalformedManagedEnvBlock {
                    reason: "end marker without start marker",
                });
            };
            blocks.push((start, index));
        }
    }

    if current_start.is_some() {
        return Err(ConfigError::MalformedManagedEnvBlock {
            reason: "start marker without end marker",
        });
    }

    Ok(blocks)
}

fn managed_block_lines(rendered: &RenderedProjectEnv) -> Vec<String> {
    let mut lines = Vec::with_capacity(rendered.values.len() + 2);
    lines.push(MANAGED_ENV_START_MARKER.to_string());
    lines.extend(
        rendered
            .values
            .iter()
            .map(|(key, value)| format!("{key}={}", format_env_value(value))),
    );
    lines.push(MANAGED_ENV_END_MARKER.to_string());
    lines
}

fn append_managed_block(mut lines: Vec<String>, block_lines: Vec<String>) -> Vec<String> {
    lines.extend(block_lines);
    lines
}

fn replace_managed_block(
    lines: Vec<String>,
    start: usize,
    end: usize,
    block_lines: Vec<String>,
) -> Vec<String> {
    let mut transformed = Vec::new();

    transformed.extend(lines[..start].iter().cloned());
    transformed.extend(block_lines);
    transformed.extend(lines[end + 1..].iter().cloned());

    transformed
}

fn fold_managed_blocks(
    lines: Vec<String>,
    blocks: &[(usize, usize)],
    block_lines: Vec<String>,
) -> Vec<String> {
    let mut transformed = Vec::new();

    for (index, line) in lines.iter().enumerate() {
        if blocks
            .iter()
            .any(|(start, end)| (*start..=*end).contains(&index))
        {
            continue;
        }
        transformed.push(line.clone());
    }
    transformed.extend(block_lines);

    transformed
}

/// Comments out user-owned assignments of rendered keys and restores PV-commented lines whose
/// keys are no longer rendered. A multiline double-quoted value moves with its assignment, and its
/// continuation lines are never read as assignments. Lines map one-to-one, so managed block
/// indices stay valid.
fn comment_overridden_assignments(
    lines: &[String],
    blocks: &[(usize, usize)],
    rendered: &RenderedProjectEnv,
) -> Vec<String> {
    let mut transformed = Vec::with_capacity(lines.len());
    // While a multiline value is open: whether its lines carry the PV prefix, and whether to
    // toggle it.
    let mut multiline_value = None;

    for (index, line) in lines.iter().enumerate() {
        if blocks
            .iter()
            .any(|(start, end)| (*start..=*end).contains(&index))
        {
            transformed.push(line.clone());
            continue;
        }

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
                (false, rendered.values.contains_key(key), line.as_str())
            } else if let Some(original) = line.strip_prefix(OVERRIDDEN_ENV_PREFIX)
                && let Some(key) = assignment_key(original)
            {
                (true, !rendered.values.contains_key(key), original)
            } else {
                transformed.push(line.clone());
                continue;
            };
            if opens_multiline_value(content) {
                multiline_value = Some((tagged, toggle));
            }
            (tagged, toggle, content)
        };

        transformed.push(match (toggle, tagged) {
            (false, _) => line.clone(),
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
    if is_env_key(key) { Some(key) } else { None }
}

fn is_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };

    let first_valid = first.is_ascii_uppercase() || first == b'_';
    let rest_valid =
        bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');

    first_valid && rest_valid
}
