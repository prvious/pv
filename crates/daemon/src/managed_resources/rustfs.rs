use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use aws_sdk_s3::config::retry::{RetryConfig, RetryPartition};
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::create_bucket::CreateBucketError;
use aws_sdk_s3::types::{Delete, ObjectIdentifier};
use aws_sdk_s3::{Client, Config};
use aws_smithy_http_client::Builder as HttpClientBuilder;
use state::{
    Database, EnvContextValues, PvPaths, ResourceAllocationRecord, ResourceAllocationStatus,
    fs::{ensure_user_dir, path_entry_exists},
};

use crate::managed_resources::{
    ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, RESOURCE_HOST,
};
use crate::{DaemonError, ProcessSpec, ReadinessCheck, Result};

const RESOURCE_NAME: &str = "rustfs";
const ACCESS_KEY: &str = "pv-rustfs";
const REGION: &str = "us-east-1";

#[derive(Clone, Debug)]
pub(crate) struct RustfsRuntimeAdapter([(&'static str, u16); 2]);

impl RustfsRuntimeAdapter {
    pub(super) const DEFAULT: Self = Self::new(9000, 9001);

    pub(super) const fn new(api: u16, console: u16) -> Self {
        Self([("api", api), ("console", console)])
    }
}

#[async_trait]
impl ManagedResourceRuntimeAdapter for RustfsRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        RESOURCE_NAME
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        &self.0
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec> {
        let api_port = context.required_port("api")?;
        let console_port = context.required_port("console")?;
        ensure_user_dir(&context.data_dir)?;
        let mut spec = context.json_process_spec(
            paths,
            [
                ("api_port", api_port.into()),
                ("console_port", console_port.into()),
            ],
            vec![
                "--address".to_string(),
                format!("{RESOURCE_HOST}:{api_port}"),
                "--console-address".to_string(),
                format!("{RESOURCE_HOST}:{console_port}"),
                context.data_dir.to_string(),
            ],
        )?;
        spec.private_environment = process_environment(&context.env)?;
        Ok(spec)
    }

    fn readiness(&self, context: &ManagedResourceRuntimeContext) -> Result<ReadinessCheck> {
        Ok(ReadinessCheck::Http {
            host: RESOURCE_HOST.to_string(),
            port: context.required_port("api")?,
            path: "/health".to_string(),
        })
    }

    fn resource_env(&self, context: &ManagedResourceRuntimeContext) -> Result<EnvContextValues> {
        rustfs_resource_env(context)
    }

    async fn reconcile_allocations(
        &self,
        _paths: &PvPaths,
        database: &mut Database,
        context: &ManagedResourceRuntimeContext,
        allocations: &[ResourceAllocationRecord],
    ) -> Result<()> {
        let client = s3_client(&context.env)?;

        for allocation in allocations {
            let bucket = allocation.generated_name.as_str();
            ensure_bucket(&client, bucket).await?;
            if allocation.status != ResourceAllocationStatus::Ready {
                database.mark_resource_allocation_ready(allocation, &allocation_env(bucket))?;
            }
        }

        Ok(())
    }

    async fn delete_allocation(
        &self,
        context: &ManagedResourceRuntimeContext,
        generated_name: &str,
    ) -> Result<()> {
        delete_bucket(&s3_client(&context.env)?, generated_name).await
    }
}

/// Deletes a bucket's objects one listed page at a time, then the bucket. PV never turns on
/// versioning, so there are no object versions to delete.
pub(super) async fn delete_bucket(client: &Client, bucket: &str) -> Result<()> {
    loop {
        let listed = match client.list_objects_v2().bucket(bucket).send().await {
            Ok(output) => output,
            Err(error) if missing_bucket(&error) => return Ok(()),
            Err(error) => {
                return Err(rustfs_admin_error(
                    format!("failed to list objects in `{bucket}`"),
                    error,
                ));
            }
        };
        let objects = listed
            .contents()
            .iter()
            .filter_map(|object| object.key())
            .map(|key| ObjectIdentifier::builder().key(key).build())
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|source| rustfs_admin_error("failed to name objects to delete", source))?;
        if objects.is_empty() {
            break;
        }
        let delete = Delete::builder()
            .set_objects(Some(objects))
            .quiet(true)
            .build()
            .map_err(|source| rustfs_admin_error("failed to build object deletion", source))?;
        let deleted = client
            .delete_objects()
            .bucket(bucket)
            .delete(delete)
            .send()
            .await
            .map_err(|source| {
                rustfs_admin_error(format!("failed to delete objects in `{bucket}`"), source)
            })?;
        // A successful response still lists any object that failed to delete.
        if let Some(failure) = deleted.errors().first() {
            return Err(rustfs_admin_error(
                format!(
                    "failed to delete `{}` in `{bucket}`",
                    failure.key().unwrap_or_default()
                ),
                failure.message().unwrap_or_default(),
            ));
        }
    }

    match client.delete_bucket().bucket(bucket).send().await {
        Ok(_output) => Ok(()),
        Err(error) if missing_bucket(&error) => Ok(()),
        Err(error) => Err(rustfs_admin_error(
            format!("failed to delete bucket `{bucket}`"),
            error,
        )),
    }
}

fn missing_bucket<Error: ProvideErrorMetadata, Response>(
    error: &SdkError<Error, Response>,
) -> bool {
    error.code() == Some("NoSuchBucket")
}

fn rustfs_resource_env(context: &ManagedResourceRuntimeContext) -> Result<EnvContextValues> {
    let api_port = context.required_port("api")?;
    let endpoint = format!("http://{RESOURCE_HOST}:{api_port}");
    // Saved keys belong to the saved data. An interrupted prune can leave them without it, and new
    // data must not accept the keys that Projects had for the old data.
    let new_data = !path_entry_exists(&context.data_dir)?;
    let (access_key, secret_key) = if context.env.is_empty() || new_data {
        (ACCESS_KEY.to_string(), generated_secret_key()?)
    } else {
        (
            required_env_value(&context.env, "access_key")?,
            required_env_value(&context.env, "secret_key")?,
        )
    };

    Ok(BTreeMap::from([
        ("access_key".to_string(), access_key),
        ("secret_key".to_string(), secret_key),
        ("endpoint".to_string(), endpoint.clone()),
        ("host".to_string(), RESOURCE_HOST.to_string()),
        ("port".to_string(), api_port.to_string()),
        ("url".to_string(), endpoint),
    ]))
}

fn allocation_env(bucket: &str) -> EnvContextValues {
    BTreeMap::from([("bucket".to_string(), bucket.to_string())])
}

fn process_environment(resource_env: &EnvContextValues) -> Result<BTreeMap<String, String>> {
    Ok(BTreeMap::from([
        (
            "RUSTFS_ACCESS_KEY".to_string(),
            required_env_value(resource_env, "access_key")?,
        ),
        (
            "RUSTFS_SECRET_KEY".to_string(),
            required_env_value(resource_env, "secret_key")?,
        ),
    ]))
}

pub(super) async fn ensure_bucket(client: &Client, bucket: &str) -> Result<()> {
    // Local RustFS can serve /health a few milliseconds before it accepts bucket creation.
    // Keep about three seconds of total backoff, with the first retry within 25 ms.
    // A fresh budget keeps previous starts from exhausting the SDK's shared retry quota.
    let retry = RetryConfig::standard()
        .with_initial_backoff(Duration::from_millis(25))
        .with_max_attempts(8);
    let config = Config::builder()
        .retry_config(retry)
        .retry_partition(RetryPartition::custom("rustfs-create-bucket").build());
    if let Err(error) = client
        .create_bucket()
        .bucket(bucket)
        .customize()
        .config_override(config)
        .send()
        .await
        && !bucket_already_exists(&error)
    {
        return Err(rustfs_admin_error(
            format!("failed to create bucket `{bucket}`"),
            error,
        ));
    }

    client
        .head_bucket()
        .bucket(bucket)
        .send()
        .await
        .map_err(|source| {
            rustfs_admin_error(format!("failed to access bucket `{bucket}`"), source)
        })?;

    Ok(())
}

pub(super) fn s3_client(resource_env: &EnvContextValues) -> Result<Client> {
    let config = Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .credentials_provider(Credentials::new(
            required_env_value(resource_env, "access_key")?,
            required_env_value(resource_env, "secret_key")?,
            None,
            None,
            "pv-rustfs",
        ))
        .region(Region::new(REGION))
        .endpoint_url(required_env_value(resource_env, "endpoint")?)
        .force_path_style(true)
        .http_client(HttpClientBuilder::new().build_http())
        .build();

    Ok(Client::from_conf(config))
}

fn bucket_already_exists(error: &SdkError<CreateBucketError>) -> bool {
    error.as_service_error().is_some_and(|error| {
        error.is_bucket_already_exists() || error.is_bucket_already_owned_by_you()
    })
}

fn required_env_value(env: &EnvContextValues, key: &str) -> Result<String> {
    env.get(key)
        .cloned()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| DaemonError::unexpected(format!("RustFS resource env is missing `{key}`")))
}

fn generated_secret_key() -> Result<String> {
    crate::random_hex()
        .map_err(|source| rustfs_admin_error("failed to generate RustFS secret key", source))
}

fn rustfs_admin_error(context: impl Into<String>, source: impl std::fmt::Display) -> DaemonError {
    DaemonError::unexpected(format!("RustFS admin error: {}; {source}", context.into()))
}
