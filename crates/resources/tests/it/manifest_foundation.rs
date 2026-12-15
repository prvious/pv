use anyhow::Result;
use insta::assert_debug_snapshot;
use resources::testing::{FixtureArtifact, manifest_document, single_track};
use resources::{
    ArtifactManifest, ArtifactPlatform, ArtifactVersion, ManifestSelection, PhpExtensionLoadKind,
    ResourceName, ResourcesError, Sha256Digest, TargetPlatform, TrackName, TrackSelector, registry,
};
use serde_json::{Value, json};

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct InvalidUrlSnapshot {
    name: &'static str,
    error: ResourcesError,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct InvalidManifestSnapshot {
    name: &'static str,
    error: ResourcesError,
}

#[test]
fn registry_normalizes_compiled_in_aliases() -> Result<()> {
    assert_eq!(registry::resolve("postgresql")?.name, "postgres");
    assert_eq!(registry::resolve("pg")?.name, "postgres");
    assert_eq!(registry::resolve("mail")?.name, "mailpit");
    assert_eq!(registry::resolve("s3")?.name, "rustfs");
    assert_eq!(registry::resolve_canonical("mysql")?.name, "mysql");
    assert!(registry::resolve_canonical("postgresql").is_err());

    Ok(())
}

#[test]
fn identity_types_reject_empty_values_and_bad_checksums() {
    for invalid in ["", ".", ".."] {
        assert!(ResourceName::new(invalid).is_err());
        assert!(TrackName::new(invalid).is_err());
        assert!(ArtifactVersion::new(invalid).is_err());
    }
    assert!(Sha256Digest::new("not-a-sha").is_err());
    assert!(Sha256Digest::new("a".repeat(64)).is_ok());
}

#[test]
fn platform_matching_prefers_exact_matches_over_any() -> Result<()> {
    let target = TargetPlatform::new("darwin-arm64")?;

    assert!(ArtifactPlatform::new("darwin-arm64")?.matches(target));
    assert!(ArtifactPlatform::new("any")?.matches(target));
    assert!(!ArtifactPlatform::new("darwin-amd64")?.matches(target));
    for platform in ["linux-amd64", "linux-arm64"] {
        let linux = TargetPlatform::new(platform)?;
        assert!(ArtifactPlatform::new(platform)?.matches(linux));
        assert!(ArtifactPlatform::Any.matches(linux));
        assert!(!ArtifactPlatform::new(platform)?.matches(target));
    }
    assert!(ArtifactPlatform::new("windows-amd64").is_err());
    assert!(TargetPlatform::new("windows-amd64").is_err());

    Ok(())
}

#[test]
fn latest_selection_prefers_newer_any_artifacts_on_the_default_track() -> Result<()> {
    let manifest = ArtifactManifest::parse(&selection_manifest().to_string())?;
    for (resource, default_track, version) in
        [("composer", "2", "2.8.0-pv2"), ("redis", "7", "7.2.6-pv1")]
    {
        let resource = ResourceName::new(resource)?;
        let track = manifest.resolve_track(&resource, TrackSelector::Latest)?;
        assert_eq!(track.as_str(), default_track);
        let selected = manifest.select_latest(&resource, track, TargetPlatform::DarwinArm64)?;
        assert_eq!(selected.artifact().artifact_version().as_str(), version);
        assert_eq!(selected.artifact().platform(), ArtifactPlatform::Any);
    }
    Ok(())
}

#[test]
fn manifest_rejects_newer_minimum_pv_versions() {
    let mut manifest = valid_manifest();
    manifest["minimum_pv_version"] = json!("999.0.0");
    assert_debug_snapshot!(parse_error(&manifest));
    manifest["minimum_pv_version"] = json!("0.01.0");
    assert_debug_snapshot!(parse_error(&manifest));
}

#[test]
fn latest_selection_reports_revoked_newest_fallback() -> Result<()> {
    let revoked_version = ArtifactVersion::new("7.2.6-pv1")?;
    let mut too_new = revoked_manifest();
    let latest = &mut artifacts(&mut too_new)[1];
    latest["minimum_pv_version"] = json!("999.0.0");
    latest["url"] = json!({"future_encoding": true});
    let resource = ResourceName::new("redis")?;
    let track = TrackName::new("7")?;
    let target = TargetPlatform::DarwinArm64;
    for document in [revoked_manifest(), too_new] {
        let manifest = ArtifactManifest::parse(&document.to_string())?;
        let selected = manifest.select_latest(&resource, &track, target)?;
        let ManifestSelection::RevokedFallback {
            artifact,
            revoked_latest,
        } = selected
        else {
            anyhow::bail!("expected revoked fallback selection");
        };
        assert_eq!(artifact.artifact_version().as_str(), "7.2.5-pv1");
        assert_eq!(revoked_latest.artifact_version(), &revoked_version);

        let revoked = manifest
            .select_artifact(&resource, &track, &revoked_version, target)?
            .ok_or_else(|| anyhow::anyhow!("expected to find the revoked artifact"))?;
        assert_eq!(revoked.revocation_state().reason(), Some("bad package"));
        assert_eq!(
            revoked_latest.revocation_state(),
            revoked.revocation_state()
        );
    }

    Ok(())
}

#[test]
fn latest_selection_reports_manifest_resource_misses_separately() -> Result<()> {
    let manifest = ArtifactManifest::parse(&valid_manifest().to_string())?;
    let resource = ResourceName::new("mysql")?;
    let track = TrackName::new("8")?;

    assert_debug_snapshot!(
        manifest
            .select_latest(&resource, &track, TargetPlatform::DarwinArm64)
            .unwrap_err()
    );

    Ok(())
}

#[test]
fn latest_selection_reports_missing_tracks_separately() -> Result<()> {
    let manifest = ArtifactManifest::parse(&valid_manifest().to_string())?;
    let resource = ResourceName::new("redis")?;
    let track = TrackName::new("8")?;

    assert_debug_snapshot!(
        manifest
            .select_latest(&resource, &track, TargetPlatform::DarwinArm64)
            .unwrap_err()
    );

    Ok(())
}

#[test]
fn latest_selection_errors_when_no_installable_artifact_exists() -> Result<()> {
    let mut revoked_only = revoked_manifest();
    let older = &mut artifacts(&mut revoked_only)[0];
    older["revoked"] = json!(true);
    older["revocation_reason"] = json!("bad package");
    let manifest = ArtifactManifest::parse(&revoked_only.to_string())?;
    let resource = ResourceName::new("redis")?;
    let track = TrackName::new("7")?;

    assert_debug_snapshot!(
        manifest
            .select_latest(&resource, &track, TargetPlatform::DarwinArm64)
            .unwrap_err()
    );

    Ok(())
}

#[test]
fn latest_selection_errors_when_no_platform_candidate_matches() -> Result<()> {
    let mut amd64_only = valid_manifest();
    artifacts(&mut amd64_only)[0]["platform"] = json!("darwin-amd64");
    let manifest = ArtifactManifest::parse(&amd64_only.to_string())?;
    let resource = ResourceName::new("redis")?;
    let track = TrackName::new("7")?;

    assert_debug_snapshot!(
        manifest
            .select_latest(&resource, &track, TargetPlatform::DarwinArm64)
            .unwrap_err()
    );

    Ok(())
}

#[test]
fn manifest_rejects_invalid_artifact_urls() {
    let invalid_urls = [
        (
            "non_https",
            "http://artifacts.example.test/redis-7.2.5-pv1-darwin-arm64.tar.gz",
        ),
        (
            "missing_host",
            "https:///redis-7.2.5-pv1-darwin-arm64.tar.gz",
        ),
        ("missing_file_name", "https://artifacts.example.test/"),
        ("dot_file_name", "https://artifacts.example.test/."),
        ("parent_file_name", "https://artifacts.example.test/.."),
        (
            "backslash_file_name",
            "https://artifacts.example.test/redis\\7.2.5-pv1-darwin-arm64.tar.gz",
        ),
    ]
    .into_iter()
    .map(|(name, url)| {
        let mut manifest = valid_manifest();
        artifacts(&mut manifest)[0]["url"] = json!(url);
        InvalidUrlSnapshot {
            name,
            error: parse_error(&manifest),
        }
    })
    .collect::<Vec<_>>();
    assert_debug_snapshot!(invalid_urls);
}

#[test]
fn manifest_rejects_invalid_manifests() -> Result<()> {
    // Control: the PHP manifest the php_extensions cases mutate parses, keeping metadata order.
    let mut artifact = FixtureArtifact::new("php", "8.4.20-pv1", "darwin-arm64", "bin/php");
    let extensions = json!([
        {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"},
        {"name":"xdebug","load_kind":"zend_extension","path":"lib/php/extensions/xdebug.so"}
    ]);
    artifact.entry["php_extensions"] = extensions.clone();
    let php_document = manifest_document(&[single_track("php", "8.4", &[&artifact])]);
    let php_manifest = ArtifactManifest::parse(&php_document.to_string())?;
    let php = php_manifest.select_latest(
        &ResourceName::new("php")?,
        &TrackName::new("8.4")?,
        TargetPlatform::new("darwin-arm64")?,
    )?;
    let php_extensions = php
        .artifact()
        .php_extensions()
        .iter()
        .map(|module| (module.name.as_str(), module.load_kind))
        .collect::<Vec<_>>();
    assert_eq!(
        php_extensions,
        [
            ("redis", PhpExtensionLoadKind::Extension),
            ("xdebug", PhpExtensionLoadKind::ZendExtension),
        ]
    );

    let mut errors = Vec::new();
    let mut check = |name, mut document: Value, change: fn(&mut Value)| {
        change(&mut document);
        errors.push(InvalidManifestSnapshot {
            name,
            error: parse_error(&document),
        });
    };

    check(
        "mixed_any_and_exact_platforms",
        selection_manifest(),
        |doc| {
            artifacts(doc)[2]["artifact_version"] = json!("7.2.5-pv1");
        },
    );
    check("unsupported_schema_version", valid_manifest(), |doc| {
        doc["schema_version"] = json!(2)
    });
    check("default_track_latest", valid_manifest(), |doc| {
        doc["resources"][0]["default_track"] = json!("latest")
    });
    check("track_named_latest", valid_manifest(), |doc| {
        doc["resources"][0]["tracks"][0]["name"] = json!("latest")
    });
    check("missing_default_track", valid_manifest(), |doc| {
        doc["resources"][0]["default_track"] = json!("8")
    });
    check("resource_alias", valid_manifest(), |doc| {
        doc["resources"][0]["name"] = json!("pg")
    });
    check("revoked_without_reason", valid_manifest(), |doc| {
        artifacts(doc)[0]["revoked"] = json!(true)
    });
    check("reason_without_revoked", valid_manifest(), |doc| {
        artifacts(doc)[0]["revocation_reason"] = json!("bad package")
    });
    check("duplicate_resource", valid_manifest(), |doc| {
        doc["resources"][1]["name"] = json!("redis")
    });
    check("duplicate_track", valid_manifest(), |doc| {
        let tracks = doc["resources"][0]["tracks"].as_array_mut().unwrap();
        tracks.push(tracks[0].clone());
    });
    check("duplicate_artifact", valid_manifest(), |doc| {
        let entries = artifacts(doc);
        entries.push(entries[0].clone());
    });
    check("empty_artifacts", valid_manifest(), |doc| {
        artifacts(doc).clear()
    });
    check("ambiguous_published_at", selection_manifest(), |doc| {
        let entries = artifacts(doc);
        entries[0]["published_at"] = entries[1]["published_at"].clone();
    });
    check("invalid_checksum", valid_manifest(), |doc| {
        artifacts(doc)[0]["sha256"] = json!("bad")
    });
    check("invalid_published_at", valid_manifest(), |doc| {
        artifacts(doc)[0]["published_at"] = json!("not-a-date")
    });
    check("php_extension_empty_path", php_document.clone(), |doc| {
        artifacts(doc)[0]["php_extensions"][0]["path"] = json!("")
    });
    check("php_extension_current_dir", php_document.clone(), |doc| {
        artifacts(doc)[0]["php_extensions"][0]["path"] = json!(".")
    });
    check("php_extension_duplicate_name", php_document, |doc| {
        artifacts(doc)[0]["php_extensions"][1]["name"] = json!("redis")
    });
    let mut redis = valid_manifest();
    artifacts(&mut redis)[0]["php_extensions"] = extensions;
    errors.push(InvalidManifestSnapshot {
        name: "php_extensions_on_non_php_artifact",
        error: parse_error(&redis),
    });

    assert_debug_snapshot!(errors);

    Ok(())
}

#[test]
fn manifest_reader_skips_metadata_that_publication_rejects() -> Result<()> {
    let mut resource = valid_manifest();
    resource["resources"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"name": "future-resource"}));
    let mut platform = valid_manifest();
    artifacts(&mut platform).insert(0, json!({"platform":"windows-amd64"}));
    let mut field = valid_manifest();
    artifacts(&mut field)[0]["extra_metadata"] = json!(true);
    let mut warnings = Vec::new();
    for document in [resource, platform, field] {
        let json = document.to_string();
        let manifest = ArtifactManifest::parse(&json)?;
        manifest.select_latest(
            &ResourceName::new("redis")?,
            &TrackName::new("7")?,
            TargetPlatform::DarwinArm64,
        )?;
        assert!(matches!(
            ArtifactManifest::parse_strict(&json),
            Err(ResourcesError::InvalidManifest { .. })
        ));
        warnings.extend_from_slice(manifest.warnings());
    }
    assert_debug_snapshot!(warnings);

    Ok(())
}

#[test]
fn manifest_allows_same_version_exact_artifacts_for_different_targets() -> Result<()> {
    let mut document = valid_manifest();
    let mut amd64 = redis("7.2.5-pv1", "darwin-amd64");
    amd64.entry["sha256"] = json!("c".repeat(64));
    artifacts(&mut document).insert(0, amd64.entry);
    let manifest = ArtifactManifest::parse(&document.to_string())?;
    let resource = ResourceName::new("redis")?;
    let track = TrackName::new("7")?;

    let arm64 = manifest.select_latest(&resource, &track, TargetPlatform::new("darwin-arm64")?)?;
    let amd64 = manifest.select_latest(&resource, &track, TargetPlatform::new("darwin-amd64")?)?;

    assert_ne!(arm64.artifact().sha256(), amd64.artifact().sha256());
    assert_eq!(
        arm64.artifact().platform(),
        ArtifactPlatform::Native(TargetPlatform::DarwinArm64)
    );
    assert_eq!(
        amd64.artifact().platform(),
        ArtifactPlatform::Native(TargetPlatform::DarwinAmd64)
    );

    Ok(())
}

fn parse_error(document: &Value) -> ResourcesError {
    ArtifactManifest::parse(&document.to_string()).unwrap_err()
}

fn artifacts(document: &mut Value) -> &mut Vec<Value> {
    document["resources"][0]["tracks"][0]["artifacts"]
        .as_array_mut()
        .unwrap()
}

fn redis(version: &str, platform: &str) -> FixtureArtifact {
    FixtureArtifact::new("redis", version, platform, "bin/redis-server")
}

fn valid_manifest() -> Value {
    manifest_document(&[
        single_track("redis", "7", &[&redis("7.2.5-pv1", "darwin-arm64")]),
        single_track(
            "composer",
            "2",
            &[&FixtureArtifact::new(
                "composer",
                "2.8.0-pv1",
                "any",
                "composer.phar",
            )],
        ),
    ])
}

fn selection_manifest() -> Value {
    let mut older = redis("7.2.4-pv1", "darwin-arm64");
    older.entry["published_at"] = json!("2026-05-25T14:30:00Z");
    let composer = FixtureArtifact::new("composer", "2.8.0-pv1", "any", "composer.phar")
        .revoked("bad package");
    let mut rebuild = FixtureArtifact::new("composer", "2.8.0-pv2", "any", "composer.phar");
    rebuild.entry["upstream_version"] = json!("2.8.0");
    rebuild.entry["pv_build_revision"] = json!("pv2");
    manifest_document(&[
        single_track(
            "redis",
            "7",
            &[
                &older,
                &redis("7.2.5-pv1", "darwin-arm64"),
                &redis("7.2.6-pv1", "any"),
            ],
        ),
        single_track("composer", "2", &[&composer, &rebuild]),
    ])
}

fn revoked_manifest() -> Value {
    manifest_document(&[single_track(
        "redis",
        "7",
        &[
            &redis("7.2.5-pv1", "darwin-arm64"),
            &redis("7.2.6-pv1", "darwin-arm64").revoked("bad package"),
        ],
    )])
}
