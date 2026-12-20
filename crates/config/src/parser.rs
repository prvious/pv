use std::collections::{BTreeMap, BTreeSet};

use camino::{Utf8Component, Utf8PathBuf};
use resources::{ResourceAllocationKind, ResourceDescriptor, TrackSelector, registry};
use yaml_serde::{Mapping, Value};

use crate::env::{EnvPart, TLS_PLACEHOLDERS, env_parts, is_env_key};
use crate::model::{HookStep, HookTargets};
use crate::{
    AllocationConfig, ConfigError, PhpConfig, ProjectConfig, ProjectHooks, ResourceConfig, Result,
};

impl ProjectConfig {
    pub fn to_yaml(&self) -> Result<String> {
        Ok(yaml_serde::to_string(self)?)
    }

    pub fn parse(source: &str) -> Result<Self> {
        if source.trim().is_empty() {
            return Ok(Self::default());
        }

        let mut value = yaml_serde::from_str::<Value>(source)?;
        value.apply_merge()?;

        match value {
            Value::Null => Ok(Self::default()),
            Value::Mapping(mapping) => parse_project_mapping(mapping),
            value => Err(ConfigError::RootMustBeMapping {
                found: value_type(&value),
            }),
        }
    }
}

fn parse_project_mapping(mapping: Mapping) -> Result<ProjectConfig> {
    let mut config = ProjectConfig::default();

    for (key, value) in mapping {
        let key = string_key(key)?;
        match key.as_str() {
            "serve" => {
                let Value::Bool(serve) = value else {
                    return Err(invalid_type("serve", "a boolean", &value));
                };
                config.serve = serve;
            }
            "proxy" => {
                config.proxy_port = Some(
                    value
                        .as_u64()
                        .and_then(|port| u16::try_from(port).ok())
                        .filter(|port| *port != 0)
                        .ok_or(ConfigError::InvalidProxyPort)?,
                );
            }
            "env_file" => config.env_file = relative_path("env_file", value)?,
            "php" => config.php = Some(php_config(value)?),
            "root" => config.root = Some(relative_path("root", value)?),
            "env" => config.env = parse_env_mapping("env", &["url"], value)?,
            "hooks" => config.hooks = parse_hooks(value)?,
            resource => {
                let Some(descriptor) = registry::resolve(resource)
                    .ok()
                    .filter(|entry| entry.backing_service)
                else {
                    return Err(ConfigError::UnknownTopLevelKey { key });
                };
                let resource_name = descriptor.name;
                let resource_config = parse_resource_config(descriptor, value)?;
                if config
                    .resources
                    .insert(resource_name.to_string(), resource_config)
                    .is_some()
                {
                    return Err(ConfigError::DuplicateResource {
                        resource: resource_name.to_string(),
                    });
                }
            }
        }
    }

    if config.active_proxy_port().is_some() {
        if config.php.is_some() {
            return Err(ConfigError::ConflictingProxySetting { field: "php" });
        }
        if config.root.is_some() {
            return Err(ConfigError::ConflictingProxySetting { field: "root" });
        }
    }

    Ok(config)
}

fn parse_hooks(value: Value) -> Result<ProjectHooks> {
    let Value::Mapping(mapping) = value else {
        return Err(invalid_type("hooks", "a mapping", &value));
    };
    let mut hooks = ProjectHooks::default();
    for (key, value) in mapping {
        let key = string_key(key)?;
        let commands = match key.as_str() {
            "prepare" => &mut hooks.prepare,
            "setup" => &mut hooks.setup,
            _ => return Err(ConfigError::UnknownHookKey { key }),
        };
        let field = format!("hooks.{key}");
        let Value::Sequence(items) = value else {
            return Err(invalid_type(&field, "a sequence", &value));
        };
        for item in items {
            commands.push(hook_step(&field, item)?);
        }
    }
    Ok(hooks)
}

fn hook_step(field: &str, value: Value) -> Result<HookStep> {
    let Value::Mapping(mut fields) = value else {
        return non_empty_string(field, value).map(HookStep::Shared);
    };
    if fields.len() != 2 || !fields.contains_key("os") || !fields.contains_key("run") {
        return Err(invalid_type(
            field,
            "a string or a mapping with only os and run",
            &Value::Mapping(fields),
        ));
    }
    let target = fields.remove("os").expect("checked os key");
    let run = non_empty_string(
        &format!("{field}.run"),
        fields.remove("run").expect("checked run key"),
    )?;
    let os_field = format!("{field}.os");
    let validate = |value| {
        let name = non_empty_string(&os_field, value)?;
        match name.as_str() {
            "windows" | "linux" | "macos" => Ok(name),
            _ => Err(ConfigError::InvalidHookOs { name }),
        }
    };
    let os = match target {
        Value::Sequence(items) if items.is_empty() => {
            return Err(ConfigError::EmptyField { field: os_field });
        }
        Value::Sequence(items) => {
            HookTargets::Many(items.into_iter().map(validate).collect::<Result<_>>()?)
        }
        name => HookTargets::One(validate(name)?),
    };
    Ok(HookStep::Scoped { os, run })
}

fn parse_resource_config(descriptor: &ResourceDescriptor, value: Value) -> Result<ResourceConfig> {
    let resource = descriptor.name;
    let mut config = ResourceConfig::default();
    for (key, value) in optional_mapping(resource, value)? {
        let key = string_key(key)?;
        match key.as_str() {
            "version" => config.track = Some(resource_track(resource, value)?),
            "env" => {
                config.env = parse_env_mapping(
                    &format!("{resource}.env"),
                    descriptor.resource_placeholders,
                    value,
                )?;
            }
            "allocations" => {
                let Some(kind) = descriptor.allocation_kind else {
                    return Err(ConfigError::UnsupportedResourceAllocations {
                        resource: resource.to_string(),
                    });
                };
                config.allocations = parse_allocations(descriptor, kind, value)?;
            }
            _ => {
                return Err(ConfigError::UnknownResourceKey {
                    resource: resource.to_string(),
                    key,
                });
            }
        }
    }

    Ok(config)
}

fn parse_allocations(
    descriptor: &ResourceDescriptor,
    kind: ResourceAllocationKind,
    value: Value,
) -> Result<BTreeMap<String, AllocationConfig>> {
    let resource = descriptor.name;
    let field = format!("{resource}.allocations");
    let mut allocations = BTreeMap::new();
    let mut names = BTreeSet::new();
    for (key, value) in optional_mapping(&field, value)? {
        let allocation = string_key(key)?;
        validate_allocation_name(&allocation)?;
        let normalized = kind.normalized_name(&allocation);
        if !names.insert(normalized.clone()) {
            return Err(ConfigError::DuplicateNormalizedAllocation {
                resource: resource.to_owned(),
                allocation,
                normalized,
            });
        }
        let path = format!("{field}.{allocation}");
        let mut config = AllocationConfig::default();
        for (key, value) in optional_mapping(&path, value)? {
            let key = string_key(key)?;
            if key != "env" {
                return Err(ConfigError::UnknownAllocationKey {
                    resource: resource.to_owned(),
                    allocation,
                    key,
                });
            }
            config.env = parse_env_mapping(
                &format!("{path}.env"),
                descriptor.allocation_placeholders,
                value,
            )?;
        }
        allocations.insert(allocation, config);
    }
    Ok(allocations)
}

fn relative_path(field: &str, value: Value) -> Result<Utf8PathBuf> {
    let path = Utf8PathBuf::from(non_empty_string(field, value)?);
    let mut depth = 0_u32;
    for component in path.components() {
        match component {
            Utf8Component::Normal(_) => depth += 1,
            Utf8Component::ParentDir if depth > 0 => depth -= 1,
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                return Err(match field {
                    "root" => ConfigError::RootEscapesProject { root: path },
                    _ => ConfigError::EnvFileEscapesProject { env_file: path },
                });
            }
            Utf8Component::RootDir | Utf8Component::Prefix(_) => {
                return Err(match field {
                    "root" => ConfigError::AbsoluteRoot { root: path },
                    _ => ConfigError::AbsoluteEnvFile { env_file: path },
                });
            }
        }
    }
    Ok(path)
}

fn parse_env_mapping(
    field: &str,
    allowed: &[&str],
    value: Value,
) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();

    for (key, value) in optional_mapping(field, value)? {
        let key = string_key(key)?;
        if !is_env_key(&key) {
            return Err(ConfigError::InvalidEnvKey { key });
        }
        let value_field = format!("{field}.{key}");
        let value = match value {
            Value::String(text) => text,
            Value::Number(number) => number.to_string(),
            Value::Bool(boolean) => boolean.to_string(),
            other => {
                return Err(invalid_type(
                    &value_field,
                    "a string, number, or boolean",
                    &other,
                ));
            }
        };
        validate_env_placeholders(&value_field, allowed, &value)?;
        env.insert(key, value);
    }

    Ok(env)
}

fn non_empty_string(field: &str, value: Value) -> Result<String> {
    let Value::String(text) = value else {
        return Err(invalid_type(field, "a string", &value));
    };
    non_empty(field, text)
}

fn non_empty_string_or_number(field: &str, value: Value) -> Result<String> {
    match value {
        Value::String(text) => non_empty(field, text),
        Value::Number(number) => Ok(number.to_string()),
        other => Err(invalid_type(field, "a string or number", &other)),
    }
}

fn non_empty(field: &str, scalar: String) -> Result<String> {
    if scalar.trim().is_empty() {
        return Err(ConfigError::EmptyField {
            field: field.to_string(),
        });
    }

    Ok(scalar)
}

fn php_config(value: Value) -> Result<PhpConfig> {
    let Value::Mapping(mapping) = value else {
        return php_track_field("php", value).map(PhpConfig::version);
    };
    let mut config = PhpConfig::default();

    for (key, value) in mapping {
        let key = string_key(key)?;
        match key.as_str() {
            "version" => config.version = Some(php_track_field("php.version", value)?),
            "extensions" => config.extensions = string_sequence("php.extensions", value)?,
            _ => return Err(ConfigError::UnknownPhpKey { key }),
        }
    }

    Ok(config)
}

fn php_track_field(field: &str, value: Value) -> Result<String> {
    let track = non_empty_string_or_number(field, value)?;
    TrackSelector::parse(track.clone()).map_err(|source| ConfigError::InvalidPhpTrack {
        track: track.clone(),
        reason: source.to_string(),
    })?;

    Ok(track)
}

fn string_sequence(field: &str, value: Value) -> Result<Vec<String>> {
    let Value::Sequence(sequence) = value else {
        return Err(invalid_type(field, "a sequence", &value));
    };
    sequence
        .into_iter()
        .map(|item| non_empty_string(field, item))
        .collect()
}

fn resource_track(resource: &str, value: Value) -> Result<String> {
    let field = format!("{resource}.version");
    let track = non_empty_string_or_number(&field, value)?;
    TrackSelector::parse(track.clone()).map_err(|source| ConfigError::InvalidResourceTrack {
        resource: resource.to_string(),
        track: track.clone(),
        reason: source.to_string(),
    })?;

    Ok(track)
}

fn string_key(value: Value) -> Result<String> {
    match value {
        Value::String(key) => Ok(key),
        other => Err(invalid_type("mapping key", "a string", &other)),
    }
}

fn invalid_type(field: &str, expected: &'static str, value: &Value) -> ConfigError {
    ConfigError::InvalidFieldType {
        field: field.to_string(),
        expected,
        found: value_type(value),
    }
}

fn optional_mapping(field: &str, value: Value) -> Result<Mapping> {
    match value {
        Value::Null => Ok(Mapping::new()),
        Value::Mapping(mapping) => Ok(mapping),
        other => Err(invalid_type(field, "a mapping", &other)),
    }
}

fn validate_env_placeholders(field: &str, allowed: &[&str], value: &str) -> Result<()> {
    for part in env_parts(field, value) {
        let EnvPart::Placeholder(name) = part? else {
            continue;
        };
        if TLS_PLACEHOLDERS.contains(&name) || allowed.contains(&name) {
            continue;
        }
        let mut bytes = name.bytes();
        if !bytes.next().is_some_and(|first| first.is_ascii_lowercase())
            || !bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Err(ConfigError::InvalidEnvPlaceholder {
                field: field.to_string(),
                placeholder: name.to_string(),
                reason: if name.is_empty() {
                    "placeholder name must not be empty"
                } else {
                    "placeholder names must use lowercase snake_case"
                },
            });
        }
        return Err(ConfigError::UnknownEnvPlaceholder {
            field: field.to_string(),
            placeholder: name.to_string(),
        });
    }
    Ok(())
}

/// Checks a Project config allocation name: a lowercase ASCII letter followed
/// by lowercase letters, digits, `_`, or `-`.
pub fn validate_allocation_name(allocation: &str) -> Result<()> {
    if state::identity::is_allocation_name(allocation) {
        Ok(())
    } else {
        Err(ConfigError::InvalidAllocationName {
            allocation: allocation.to_string(),
        })
    }
}

fn value_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Sequence(_) => "sequence",
        Value::Mapping(_) => "mapping",
        Value::Tagged(_) => "tagged value",
    }
}
