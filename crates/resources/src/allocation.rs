use crate::error::{ResourcesError, Result};
use crate::registry;

const MAX_GENERATED_ALLOCATION_NAME_LEN: usize = 63;
// Leave room for Laravel's `_test_99` suffix. Postgres truncates identifiers at 63 bytes,
// which can send parallel workers to the same database.
const MAX_SQL_DATABASE_NAME_LEN: usize = 55;

/// Resource-specific allocation object created for a linked Project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceAllocationKind {
    /// SQL database allocation for MySQL and Postgres.
    SqlDatabase,
    /// Redis key prefix allocation.
    RedisPrefix,
    /// RustFS bucket allocation.
    RustfsBucket,
}

impl ResourceAllocationKind {
    pub fn normalized_name(self, allocation: &str) -> String {
        match self {
            Self::SqlDatabase => allocation.replace('-', "_"),
            Self::RedisPrefix | Self::RustfsBucket => allocation.replace('_', "-"),
        }
    }
}

/// Generates the stable backing object name for a Resource allocation.
pub fn generated_allocation_name(
    resource_name_or_alias: &str,
    project_slug: &str,
    allocation_name: &str,
) -> Result<String> {
    let descriptor = registry::resolve(resource_name_or_alias)?;
    let Some(allocation_kind) = descriptor.allocation_kind else {
        return Err(ResourcesError::UnsupportedResourceAllocation {
            resource: descriptor.name.to_string(),
        });
    };
    let normalized = allocation_kind.normalized_name(allocation_name);
    let (generated_name, max) = match allocation_kind {
        ResourceAllocationKind::SqlDatabase => (
            format!("{}_{}", project_slug.replace('-', "_"), normalized),
            MAX_SQL_DATABASE_NAME_LEN,
        ),
        ResourceAllocationKind::RedisPrefix => (
            format!("{project_slug}.{normalized}."),
            MAX_GENERATED_ALLOCATION_NAME_LEN,
        ),
        ResourceAllocationKind::RustfsBucket => (
            format!("{project_slug}-{normalized}"),
            MAX_GENERATED_ALLOCATION_NAME_LEN,
        ),
    };

    if generated_name.len() > max {
        return Err(ResourcesError::GeneratedAllocationNameTooLong {
            resource: descriptor.name.to_string(),
            allocation: allocation_name.to_string(),
            generated: generated_name,
            max,
        });
    }

    Ok(generated_name)
}
