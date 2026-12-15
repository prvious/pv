use std::collections::BTreeMap;

use camino::Utf8PathBuf;
use resources::{ResourceAllocationKind, ResourceDescriptor, TrackSelector, registry};
use yaml_serde::{Mapping, Value};

use crate::discovery::validate_root_shape;
use crate::env::{EnvPart, TLS_PLACEHOLDERS, env_parts};
use crate::{
    AllocationConfig, ConfigError, PhpConfig, ProjectConfig, ProjectHooks, ResourceConfig,
};

impl ProjectConfig {
    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        if source.trim().is_empty() {
            return Ok(Self::default());
        }

        let mut value = yaml_serde::from_str::<Value>(source)
            .map_err(|source| ConfigError::Parse { source })?;
        value
            .apply_merge()
            .map_err(|source| ConfigError::Parse { source })?;

        Self::from_value(value)
    }

    fn from_value(value: Value) -> Result<Self, ConfigError> {
        match value {
            Value::Null => Ok(Self::default()),
            Value::Mapping(mapping) => parse_project_mapping(mapping),
            value => Err(ConfigError::RootMustBeMapping {
                found: value_type(&value),
            }),
        }
    }
}

fn parse_project_mapping(mapping: Mapping) -> Result<ProjectConfig, ConfigError> {
    let mut config = ProjectConfig::default();

    for (key, value) in mapping {
        let key = string_key(&key)?;
        match key.as_str() {
            "serve" => {
                config.serve = bool_scalar("serve", &value)?;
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
            "env_file" => {
                let env_file = non_empty_string("env_file", &value)?;
                config.env_file = validate_env_file(Utf8PathBuf::from(env_file))?;
            }
            "php" => {
                config.php = Some(php_config(&value)?);
            }
            "root" => {
                let root = non_empty_string("root", &value)?;
                let root = Utf8PathBuf::from(root);
                validate_root_shape(&root)?;
                config.root = Some(root);
            }
            "env" => {
                config.env = parse_env_mapping("env", &["url"], &value)?;
            }
            "hooks" => {
                config.hooks = parse_hooks(&value)?;
            }
            resource => {
                let Some(descriptor) = registry::resolve(resource)
                    .ok()
                    .filter(|entry| entry.backing_service)
                else {
                    return Err(ConfigError::UnknownTopLevelKey { key });
                };
                let resource_name = descriptor.name;
                let resource_config = parse_resource_config(descriptor, &value)?;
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

fn parse_hooks(value: &Value) -> Result<ProjectHooks, ConfigError> {
    let Value::Mapping(mapping) = value else {
        return Err(invalid_type("hooks", "a mapping", value));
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
        *commands = string_sequence(&field, value)?;
    }
    Ok(hooks)
}

fn parse_resource_config(
    descriptor: &ResourceDescriptor,
    value: &Value,
) -> Result<ResourceConfig, ConfigError> {
    let resource = descriptor.name;
    let Some(mapping) = optional_mapping(resource, value)? else {
        return Ok(ResourceConfig::default());
    };
    let mut config = ResourceConfig::default();

    for (key, value) in mapping {
        let key = string_key(key)?;
        match key.as_str() {
            "version" => {
                config.track = Some(resource_track(resource, value)?);
            }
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
    value: &Value,
) -> Result<BTreeMap<String, AllocationConfig>, ConfigError> {
    let resource = descriptor.name;
    let Some(mapping) = optional_mapping(&format!("{resource}.allocations"), value)? else {
        return Ok(BTreeMap::new());
    };
    let mut allocations = BTreeMap::new();
    let mut normalized_allocations = BTreeMap::new();

    for (key, value) in mapping {
        let allocation = string_key(key)?;
        validate_allocation_name(&allocation)?;
        let normalized = kind.normalized_name(&allocation);
        if normalized_allocations
            .insert(normalized.clone(), allocation.clone())
            .is_some()
        {
            return Err(ConfigError::DuplicateNormalizedAllocation {
                resource: resource.to_string(),
                allocation,
                normalized,
            });
        }

        let config = parse_allocation_config(descriptor, &allocation, value)?;
        allocations.insert(allocation, config);
    }

    Ok(allocations)
}

fn parse_allocation_config(
    descriptor: &ResourceDescriptor,
    allocation: &str,
    value: &Value,
) -> Result<AllocationConfig, ConfigError> {
    let resource = descriptor.name;
    let Some(mapping) = optional_mapping(&format!("{resource}.allocations.{allocation}"), value)?
    else {
        return Ok(AllocationConfig::default());
    };
    let mut config = AllocationConfig::default();

    for (key, value) in mapping {
        let key = string_key(key)?;
        match key.as_str() {
            "env" => {
                config.env = parse_env_mapping(
                    &format!("{resource}.allocations.{allocation}.env"),
                    descriptor.allocation_placeholders,
                    value,
                )?;
            }
            _ => {
                return Err(ConfigError::UnknownAllocationKey {
                    resource: resource.to_string(),
                    allocation: allocation.to_string(),
                    key,
                });
            }
        }
    }

    Ok(config)
}

fn validate_env_file(env_file: Utf8PathBuf) -> Result<Utf8PathBuf, ConfigError> {
    if env_file.is_absolute() {
        return Err(ConfigError::AbsoluteEnvFile { env_file });
    }

    let mut depth = 0_u32;
    for component in env_file.components() {
        match component {
            camino::Utf8Component::Normal(_) => depth += 1,
            camino::Utf8Component::ParentDir if depth == 0 => {
                return Err(ConfigError::EnvFileEscapesProject { env_file });
            }
            camino::Utf8Component::ParentDir => depth -= 1,
            camino::Utf8Component::CurDir => {}
            camino::Utf8Component::RootDir | camino::Utf8Component::Prefix(_) => {
                return Err(ConfigError::AbsoluteEnvFile { env_file });
            }
        }
    }

    Ok(env_file)
}

fn parse_env_mapping(
    field: &str,
    allowed: &[&str],
    value: &Value,
) -> Result<BTreeMap<String, String>, ConfigError> {
    let Some(mapping) = optional_mapping(field, value)? else {
        return Ok(BTreeMap::new());
    };
    let mut env = BTreeMap::new();

    for (key, value) in mapping {
        let key = string_key(key)?;
        validate_env_key(&key)?;
        let value_field = format!("{field}.{key}");
        let value = env_scalar_to_string(&value_field, value)?;
        validate_env_placeholders(&value_field, allowed, &value)?;
        env.insert(key, value);
    }

    Ok(env)
}

fn non_empty_string(field: &str, value: &Value) -> Result<String, ConfigError> {
    non_empty(field, string_scalar(field, value)?)
}

fn non_empty_string_or_number(field: &str, value: &Value) -> Result<String, ConfigError> {
    let scalar = match value {
        Value::String(value) => value.clone(),
        Value::Number(number) => number.to_string(),
        value => return Err(invalid_type(field, "a string or number", value)),
    };
    non_empty(field, scalar)
}

fn non_empty(field: &str, scalar: String) -> Result<String, ConfigError> {
    if scalar.trim().is_empty() {
        return Err(ConfigError::EmptyField {
            field: field.to_string(),
        });
    }

    Ok(scalar)
}

fn php_config(value: &Value) -> Result<PhpConfig, ConfigError> {
    match value {
        Value::Mapping(mapping) => php_config_mapping(mapping),
        value => php_track_field("php", value).map(PhpConfig::version),
    }
}

fn php_config_mapping(mapping: &Mapping) -> Result<PhpConfig, ConfigError> {
    let mut config = PhpConfig::default();

    for (key, value) in mapping {
        let key = string_key(key)?;
        match key.as_str() {
            "version" => {
                config.version = Some(php_track_field("php.version", value)?);
            }
            "extensions" => {
                config.extensions = string_sequence("php.extensions", value)?;
            }
            _ => {
                return Err(ConfigError::UnknownPhpKey { key });
            }
        }
    }

    Ok(config)
}

fn php_track_field(field: &str, value: &Value) -> Result<String, ConfigError> {
    let track = non_empty_string_or_number(field, value)?;
    TrackSelector::parse(track.clone()).map_err(|source| ConfigError::InvalidPhpTrack {
        track: track.clone(),
        reason: source.to_string(),
    })?;

    Ok(track)
}

fn string_sequence(field: &str, value: &Value) -> Result<Vec<String>, ConfigError> {
    let Value::Sequence(sequence) = value else {
        return Err(invalid_type(field, "a sequence", value));
    };
    sequence
        .iter()
        .map(|item| non_empty_string(field, item))
        .collect()
}

fn resource_track(resource: &str, value: &Value) -> Result<String, ConfigError> {
    let field = format!("{resource}.version");
    let track = non_empty_string_or_number(&field, value)?;
    TrackSelector::parse(track.clone()).map_err(|source| ConfigError::InvalidResourceTrack {
        resource: resource.to_string(),
        track: track.clone(),
        reason: source.to_string(),
    })?;

    Ok(track)
}

fn string_scalar(field: &str, value: &Value) -> Result<String, ConfigError> {
    match value {
        Value::String(value) => Ok(value.clone()),
        value => Err(invalid_type(field, "a string", value)),
    }
}

fn bool_scalar(field: &str, value: &Value) -> Result<bool, ConfigError> {
    match value {
        Value::Bool(value) => Ok(*value),
        value => Err(invalid_type(field, "a boolean", value)),
    }
}

fn env_scalar_to_string(field: &str, value: &Value) -> Result<String, ConfigError> {
    match value {
        Value::String(value) => Ok(value.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(value) => Ok(value.to_string()),
        value => Err(invalid_type(field, "a string, number, or boolean", value)),
    }
}

fn string_key(value: &Value) -> Result<String, ConfigError> {
    string_scalar("mapping key", value)
}

fn invalid_type(field: &str, expected: &'static str, value: &Value) -> ConfigError {
    ConfigError::InvalidFieldType {
        field: field.to_string(),
        expected,
        found: value_type(value),
    }
}

fn optional_mapping<'a>(field: &str, value: &'a Value) -> Result<Option<&'a Mapping>, ConfigError> {
    match value {
        Value::Null => Ok(None),
        Value::Mapping(mapping) => Ok(Some(mapping)),
        value => Err(invalid_type(field, "a mapping", value)),
    }
}

fn validate_env_placeholders(
    field: &str,
    allowed: &[&str],
    value: &str,
) -> Result<(), ConfigError> {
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

fn validate_env_key(key: &str) -> Result<(), ConfigError> {
    let mut bytes = key.bytes();
    let first_valid = bytes
        .next()
        .is_some_and(|first| first.is_ascii_uppercase() || first == b'_');
    let rest_valid =
        bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');

    if first_valid && rest_valid {
        Ok(())
    } else {
        Err(ConfigError::InvalidEnvKey {
            key: key.to_string(),
        })
    }
}

/// Checks a Project config allocation name: a lowercase ASCII letter followed
/// by lowercase letters, digits, `_`, or `-`.
pub fn validate_allocation_name(allocation: &str) -> Result<(), ConfigError> {
    let mut bytes = allocation.bytes();
    let first_valid = bytes.next().is_some_and(|first| first.is_ascii_lowercase());
    let rest_valid = bytes.all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
    });

    if first_valid && rest_valid {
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
