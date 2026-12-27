use anyhow::Result;
use insta::{assert_debug_snapshot, assert_snapshot};
use resources::{generated_allocation_name, registry};

#[test]
fn resource_allocations_generate_resource_specific_names() {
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
    .map(|(resource, project_slug, allocation)| {
        let generated = generated_allocation_name(resource, project_slug, allocation).unwrap();
        (
            registry::resolve(resource).unwrap().name,
            allocation,
            generated,
        )
    });

    assert_debug_snapshot!(allocations);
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
            generated_allocation_name(resource, "a", &allocation)?.len(),
            limit
        );
        errors
            .push(generated_allocation_name(resource, "a", &format!("{allocation}a")).unwrap_err());
    }

    assert_debug_snapshot!(errors);

    Ok(())
}

#[test]
fn unsupported_resource_allocations_report_canonical_resource_names() {
    let errors = ["mailpit", "mail", "php", "frankenphp", "composer"]
        .map(|resource| generated_allocation_name(resource, "acme", "app").unwrap_err());
    assert_debug_snapshot!(errors);
}

#[test]
fn placeholder_contracts_are_resource_specific_and_alias_aware() -> Result<()> {
    for (alias, name) in [
        ("postgresql", "postgres"),
        ("pg", "postgres"),
        ("mail", "mailpit"),
        ("s3", "rustfs"),
    ] {
        assert_eq!(
            registry::resolve(alias)?,
            registry::resolve_canonical(name)?
        );
        assert!(registry::resolve_canonical(alias).is_err());
    }
    assert_eq!(registry::resolve_canonical("mysql")?.name, "mysql");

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
    .map(|name| {
        let descriptor = registry::resolve(name).unwrap();
        format!(
            "{}: {:?}, resource {:?}, allocation {:?}",
            descriptor.name,
            descriptor.allocation_kind,
            descriptor.resource_placeholders,
            descriptor.allocation_placeholders,
        )
    });
    assert_snapshot!(contracts.join("\n"));
    Ok(())
}
