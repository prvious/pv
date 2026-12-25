use std::collections::BTreeMap;

use async_trait::async_trait;
use state::{Database, EnvContextValues, PvPaths, ResourceAllocationRecord};

use crate::managed_resources::{
    ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, RESOURCE_HOST,
    write_runtime_config,
};
use crate::{ProcessSpec, ReadinessCheck, Result};

/// Redis's default `databases` setting, which PV's config keeps.
const DATABASES: u8 = 16;
/// How many keys each `SCAN` call looks at.
const SCAN_COUNT: u32 = 1000;

#[derive(Clone, Debug)]
pub(crate) struct RedisRuntimeAdapter([(&'static str, u16); 1]);

impl RedisRuntimeAdapter {
    pub(super) const DEFAULT: Self = Self::new(6379);

    pub(super) const fn new(port: u16) -> Self {
        Self([("redis", port)])
    }
}

#[async_trait]
impl ManagedResourceRuntimeAdapter for RedisRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        "redis"
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        &self.0
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec> {
        let port = context.required_port("redis")?;
        let config_path = paths.resource_runtime_config(&context.resource_name, &context.track);
        let data_dir = serde_json::to_string(context.data_dir.as_str())?;
        let config = format!(
            "\
bind {RESOURCE_HOST}
port {port}
dir {data_dir}
save \"\"
appendonly yes
appendfsync everysec
set-proc-title no
"
        );
        let arguments = vec![config_path.as_str().to_string()];

        pv_fs::create_dir_all(&context.data_dir).map_err(|error| error.source)?;
        write_runtime_config(&config_path, &config)?;

        context.process_spec(paths, config_path, arguments)
    }

    fn readiness(&self, context: &ManagedResourceRuntimeContext) -> Result<ReadinessCheck> {
        Ok(ReadinessCheck::RedisPing {
            host: RESOURCE_HOST.to_string(),
            port: context.required_port("redis")?,
        })
    }

    fn resource_env(&self, context: &ManagedResourceRuntimeContext) -> Result<EnvContextValues> {
        let port = context.required_port("redis")?;

        Ok(redis_env(port, None))
    }

    async fn reconcile_allocations(
        &self,
        _paths: &PvPaths,
        database: &mut Database,
        context: &ManagedResourceRuntimeContext,
        allocations: &[ResourceAllocationRecord],
    ) -> Result<()> {
        let port = context.required_port("redis")?;

        for allocation in allocations {
            let env = redis_env(port, Some(&allocation.generated_name));
            database.reconcile_allocation_env(allocation, &env)?;
        }

        Ok(())
    }

    async fn delete_allocation(
        &self,
        context: &ManagedResourceRuntimeContext,
        generated_name: &str,
        other_names: &[String],
    ) -> Result<()> {
        delete_prefixed_keys(context.required_port("redis")?, generated_name, other_names).await
    }
}

/// Deletes every key that starts with `prefix`, in each logical database: an app can keep one
/// prefix's keys in several, as Laravel keeps its cache in database 1. Generated prefixes contain
/// no glob characters, so the `MATCH` pattern only matches keys that start with the prefix.
///
/// A prefix from before the `<slug>.<allocation>.` format can be the start of another one, as
/// `acme-cache-` is of `acme-cache-v2-`. Keys under a longer recorded prefix belong to that one.
async fn delete_prefixed_keys(port: u16, prefix: &str, other_prefixes: &[String]) -> Result<()> {
    let pattern = format!("{prefix}*");
    let longer_prefixes = other_prefixes
        .iter()
        .filter(|other| other.starts_with(prefix))
        .collect::<Vec<_>>();

    for database in 0..DATABASES {
        let client = redis::Client::open(format!("redis://{RESOURCE_HOST}:{port}/{database}"))?;
        let mut connection = client.get_multiplexed_async_connection().await?;
        let mut cursor = 0_u64;
        loop {
            let (next, mut keys): (u64, Vec<Vec<u8>>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(SCAN_COUNT)
                .query_async(&mut connection)
                .await?;
            keys.retain(|key| {
                !longer_prefixes
                    .iter()
                    .any(|longer| key.starts_with(longer.as_bytes()))
            });
            if !keys.is_empty() {
                let _deleted: u64 = redis::cmd("UNLINK")
                    .arg(&keys)
                    .query_async(&mut connection)
                    .await?;
            }
            if next == 0 {
                break;
            }
            cursor = next;
        }
    }

    Ok(())
}

fn redis_env(port: u16, prefix: Option<&str>) -> EnvContextValues {
    let mut env = BTreeMap::from([
        ("host".to_string(), RESOURCE_HOST.to_string()),
        ("port".to_string(), port.to_string()),
        (
            "url".to_string(),
            format!("redis://{RESOURCE_HOST}:{port}/0"),
        ),
    ]);

    if let Some(prefix) = prefix {
        env.insert("prefix".to_string(), prefix.to_string());
    }

    env
}
