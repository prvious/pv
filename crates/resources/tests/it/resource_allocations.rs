use anyhow::{Result, anyhow};
use insta::assert_debug_snapshot;
use resources::registry;
use resources::{
    ConcreteTrackName, ResourceAllocationName, ResourceName, ResourcesError,
    allocation_env_placeholders, generated_allocation_name, resource_env_placeholders,
};

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct AllocationNameSnapshot {
    resource_name: String,
    allocation_name: String,
    generated_name: String,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct PlaceholderContractSnapshot {
    resource: &'static str,
    allocation_kind: Option<String>,
    resource_placeholders: Vec<&'static str>,
    allocation_placeholders: Vec<&'static str>,
}

#[test]
fn resource_allocations_generate_resource_specific_names() -> Result<()> {
    let allocations = [
        ("mysql", "acme", "app-db"),
        ("postgres", "api", "analytics"),
        ("redis", "acme", "cache"),
        ("rustfs", "acme", "uploads_bucket"),
        ("mysql", "acme-store", "app-db"),
        ("redis", "acme-store", "cache_bucket"),
        ("rustfs", "acme-store", "cache_bucket"),
        ("pg", "acme", "app-db"),
        ("s3", "acme", "uploads_bucket"),
    ]
    .into_iter()
    .map(|(resource, project_slug, allocation)| {
        Ok(allocation_name_summary(generated_allocation_name(
            resource,
            project_slug,
            allocation,
        )?))
    })
    .collect::<Result<Vec<_>>>()?;

    assert_debug_snapshot!(allocations);

    Ok(())
}

#[test]
fn generated_allocation_names_enforce_resource_limits() -> Result<()> {
    let mut errors = Vec::new();
    for (resource, allocation_len, limit) in [
        ("mysql", 53, 55),
        ("postgres", 53, 55),
        ("redis", 60, 63),
        ("rustfs", 61, 63),
    ] {
        let allocation = "a".repeat(allocation_len);
        assert_eq!(
            generated_allocation_name(resource, "a", &allocation)?
                .generated_name()
                .len(),
            limit
        );
        errors.push(allocation_error(resource, "a", &format!("{allocation}a"))?);
    }

    assert_debug_snapshot!(errors);

    Ok(())
}

#[test]
fn unsupported_resource_allocations_report_canonical_resource_names() -> Result<()> {
    let errors = ["mailpit", "mail", "php", "frankenphp", "composer"]
        .into_iter()
        .map(|resource| allocation_error(resource, "acme", "app"))
        .collect::<Result<Vec<_>>>()?;

    assert_debug_snapshot!(errors);

    Ok(())
}

#[test]
fn concrete_track_names_reject_latest_and_missing_tracks() -> Result<()> {
    let mysql = ResourceName::new("mysql")?;
    let concrete = ConcreteTrackName::required(&mysql, Some("8.0"))?;
    let track = concrete.clone().into_track_name();

    assert_eq!(concrete.as_str(), "8.0");
    assert_eq!(concrete.track_name().as_str(), "8.0");
    assert_eq!(track.as_str(), "8.0");

    let errors = vec![
        concrete_track_error(ConcreteTrackName::new("latest"))?,
        concrete_track_error(ConcreteTrackName::required(&mysql, None))?,
    ];

    assert_debug_snapshot!(errors);

    Ok(())
}

#[test]
fn placeholder_contracts_are_resource_specific_and_alias_aware() -> Result<()> {
    let contracts = [
        "php",
        "frankenphp",
        "composer",
        "mysql",
        "postgres",
        "redis",
        "mailpit",
        "rustfs",
    ]
    .into_iter()
    .map(placeholder_contract_summary)
    .collect::<Result<Vec<_>>>()?;

    assert_eq!(
        resource_env_placeholders("pg")?,
        resource_env_placeholders("postgres")?
    );
    assert_eq!(
        allocation_env_placeholders("s3")?,
        allocation_env_placeholders("rustfs")?
    );

    assert_debug_snapshot!(contracts);

    Ok(())
}

fn allocation_name_summary(name: ResourceAllocationName) -> AllocationNameSnapshot {
    AllocationNameSnapshot {
        resource_name: name.resource_name().as_str().to_string(),
        allocation_name: name.allocation_name().to_string(),
        generated_name: name.generated_name().to_string(),
    }
}

fn allocation_error(
    resource: &str,
    project_slug: &str,
    allocation: &str,
) -> Result<ResourcesError> {
    match generated_allocation_name(resource, project_slug, allocation) {
        Ok(name) => Err(anyhow!("expected allocation error, got {name:?}")),
        Err(error) => Ok(error),
    }
}

fn concrete_track_error(
    result: std::result::Result<ConcreteTrackName, ResourcesError>,
) -> Result<ResourcesError> {
    match result {
        Ok(track) => Err(anyhow!("expected concrete track error, got {track:?}")),
        Err(error) => Ok(error),
    }
}

fn placeholder_contract_summary(resource: &'static str) -> Result<PlaceholderContractSnapshot> {
    let descriptor = registry::resolve(resource)?;

    Ok(PlaceholderContractSnapshot {
        resource: descriptor.name(),
        allocation_kind: descriptor
            .allocation_kind()
            .map(|allocation_kind| format!("{allocation_kind:?}")),
        resource_placeholders: resource_env_placeholders(resource)?.to_vec(),
        allocation_placeholders: allocation_env_placeholders(resource)?.to_vec(),
    })
}
