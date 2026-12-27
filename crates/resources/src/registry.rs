use crate::allocation::ResourceAllocationKind;
use crate::error::{ResourcesError, Result};

/// Static registry entry for a PV-managed resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceDescriptor {
    pub name: &'static str,
    pub executable: &'static str,
    aliases: &'static [&'static str],
    pub backing_service: bool,
    pub allocation_kind: Option<ResourceAllocationKind>,
    pub resource_placeholders: &'static [&'static str],
    pub allocation_placeholders: &'static [&'static str],
}

const fn standalone(name: &'static str, executable: &'static str) -> ResourceDescriptor {
    ResourceDescriptor {
        name,
        executable,
        aliases: &[],
        backing_service: false,
        allocation_kind: None,
        resource_placeholders: &[],
        allocation_placeholders: &[],
    }
}

const SQL_RESOURCE_ENV_PLACEHOLDERS: &[&str] = &["host", "password", "port", "url", "username"];
const SQL_ALLOCATION_ENV_PLACEHOLDERS: &[&str] =
    &["database", "host", "password", "port", "url", "username"];
const REDIS_RESOURCE_ENV_PLACEHOLDERS: &[&str] = &["host", "port", "url"];
const REDIS_ALLOCATION_ENV_PLACEHOLDERS: &[&str] = &["host", "port", "prefix", "url"];
const MAILPIT_RESOURCE_ENV_PLACEHOLDERS: &[&str] = &[
    "dashboard_url",
    "smtp_host",
    "smtp_password",
    "smtp_port",
    "smtp_username",
];
const RUSTFS_RESOURCE_ENV_PLACEHOLDERS: &[&str] = &[
    "access_key",
    "endpoint",
    "host",
    "port",
    "secret_key",
    "url",
];
const RUSTFS_ALLOCATION_ENV_PLACEHOLDERS: &[&str] = &[
    "access_key",
    "bucket",
    "endpoint",
    "host",
    "port",
    "secret_key",
    "url",
];

static RESOURCES: &[ResourceDescriptor] = &[
    standalone("php", "bin/php"),
    standalone("frankenphp", "bin/frankenphp"),
    standalone("caddy", "bin/caddy"),
    standalone("composer", "composer.phar"),
    ResourceDescriptor {
        name: "mysql",
        executable: "bin/mysqld",
        aliases: &[],
        backing_service: true,
        allocation_kind: Some(ResourceAllocationKind::SqlDatabase),
        resource_placeholders: SQL_RESOURCE_ENV_PLACEHOLDERS,
        allocation_placeholders: SQL_ALLOCATION_ENV_PLACEHOLDERS,
    },
    ResourceDescriptor {
        name: "postgres",
        executable: "bin/postgres",
        aliases: &["postgresql", "pg"],
        backing_service: true,
        allocation_kind: Some(ResourceAllocationKind::SqlDatabase),
        resource_placeholders: SQL_RESOURCE_ENV_PLACEHOLDERS,
        allocation_placeholders: SQL_ALLOCATION_ENV_PLACEHOLDERS,
    },
    ResourceDescriptor {
        name: "redis",
        executable: "bin/redis-server",
        aliases: &[],
        backing_service: true,
        allocation_kind: Some(ResourceAllocationKind::RedisPrefix),
        resource_placeholders: REDIS_RESOURCE_ENV_PLACEHOLDERS,
        allocation_placeholders: REDIS_ALLOCATION_ENV_PLACEHOLDERS,
    },
    ResourceDescriptor {
        name: "mailpit",
        executable: "bin/mailpit",
        aliases: &["mail"],
        backing_service: true,
        allocation_kind: None,
        resource_placeholders: MAILPIT_RESOURCE_ENV_PLACEHOLDERS,
        allocation_placeholders: &[],
    },
    ResourceDescriptor {
        name: "rustfs",
        executable: "bin/rustfs",
        aliases: &["s3"],
        backing_service: true,
        allocation_kind: Some(ResourceAllocationKind::RustfsBucket),
        resource_placeholders: RUSTFS_RESOURCE_ENV_PLACEHOLDERS,
        allocation_placeholders: RUSTFS_ALLOCATION_ENV_PLACEHOLDERS,
    },
];

/// Resolves a descriptor by canonical resource name only.
pub fn resolve_canonical(name: &str) -> Result<&'static ResourceDescriptor> {
    RESOURCES
        .iter()
        .find(|descriptor| descriptor.name == name)
        .ok_or_else(|| ResourcesError::UnknownResource {
            name: name.to_string(),
        })
}

/// Resolves a descriptor by canonical resource name or registered alias.
pub fn resolve(name_or_alias: &str) -> Result<&'static ResourceDescriptor> {
    RESOURCES
        .iter()
        .find(|descriptor| {
            descriptor.name == name_or_alias || descriptor.aliases.contains(&name_or_alias)
        })
        .ok_or_else(|| ResourcesError::UnknownResource {
            name: name_or_alias.to_string(),
        })
}
