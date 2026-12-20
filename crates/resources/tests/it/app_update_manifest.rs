use anyhow::Result;
use insta::{Settings, assert_debug_snapshot};
use resources::TargetPlatform;
use resources::app_update::{AppUpdateManifest, AppUpdateManifestError, parse_version};
use serde_json::{Value, json};

#[test]
fn app_update_manifest_parses_stable_release_and_selects_platform() -> Result<()> {
    let manifest = AppUpdateManifest::parse(&valid_manifest("darwin").to_string())?;
    let selected = manifest.select_platform(TargetPlatform::DarwinArm64)?;

    assert_eq!(selected.platform(), TargetPlatform::DarwinArm64);
    assert_debug_snapshot!(manifest);

    Ok(())
}

#[test]
fn app_update_manifest_selects_linux_platforms() -> Result<()> {
    let manifest = AppUpdateManifest::parse(&valid_manifest("linux").to_string())?;

    for platform in [TargetPlatform::LinuxArm64, TargetPlatform::LinuxAmd64] {
        assert_eq!(manifest.select_platform(platform)?.platform(), platform);
    }

    Ok(())
}

#[test]
fn app_update_manifest_rejects_schema_channel_version_and_compatibility_errors() {
    let errors = invalid_fields([
        ("unsupported_schema", "/schema_version", json!(3)),
        ("preview_channel", "/channel", json!("preview")),
        ("invalid_version", "/version", json!("0.02.0")),
        ("newer_minimum", "/minimum_pv_version", json!("999.0.0")),
    ]);

    let mut settings = Settings::clone_current();
    settings.add_filter(
        r#"current_pv_version: "[^"]+""#,
        r#"current_pv_version: "<current-pv-version>""#,
    );
    settings.bind(|| assert_debug_snapshot!(errors));
}

#[test]
fn app_update_manifest_rejects_invalid_asset_fields() {
    let errors = invalid_fields([
        (
            "invalid_url",
            "/assets/0/url",
            json!("http://downloads.example.test/pv/0.2.0/pv-darwin-arm64"),
        ),
        ("invalid_checksum", "/assets/0/sha256", json!("not-a-sha")),
        ("invalid_timestamp", "/published_at", json!("not-a-date")),
        ("zero_size", "/assets/0/size", json!(0)),
        (
            "duplicate_platform",
            "/assets/1/platform",
            json!("darwin-arm64"),
        ),
    ]);
    assert_debug_snapshot!(errors);
}

#[test]
fn app_update_manifest_rejects_invalid_helper_fields() {
    let errors = invalid_fields([
        (
            "invalid_helper_version",
            "/assets/0/helper/version",
            json!("01.0.0"),
        ),
        (
            "invalid_helper_protocol",
            "/assets/0/helper/protocol_version",
            json!(0),
        ),
        (
            "invalid_helper_url",
            "/assets/0/helper/url",
            json!("http://downloads.example.test/pv/0.2.0/pv-helper-1.0.0-darwin-arm64"),
        ),
        (
            "invalid_helper_checksum",
            "/assets/0/helper/sha256",
            json!("not-a-helper-sha"),
        ),
        ("zero_helper_size", "/assets/0/helper/size", json!(0)),
    ]);
    assert_debug_snapshot!(errors);
}

#[test]
fn app_manifest_reader_skips_metadata_that_publication_rejects() -> Result<()> {
    let mut unknown = valid_manifest("darwin");
    unknown["assets"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"platform":"windows-arm64"}));
    let mut extra = valid_manifest("darwin");
    extra["assets"][0]["helper"]["extra_metadata"] = json!(true);
    let mut warnings = Vec::new();
    for document in [unknown, extra] {
        let json = document.to_string();
        let manifest = AppUpdateManifest::parse(&json)?;
        manifest.select_platform(TargetPlatform::DarwinArm64)?;
        assert!(matches!(
            AppUpdateManifest::parse_strict(&json),
            Err(AppUpdateManifestError::InvalidManifest { .. })
        ));
        warnings.extend_from_slice(manifest.warnings());
    }
    assert_debug_snapshot!(warnings);

    Ok(())
}

#[test]
fn app_update_manifest_selection_reports_missing_platform() -> Result<()> {
    let mut arm64_only = valid_manifest("darwin");
    arm64_only["assets"].as_array_mut().unwrap().truncate(1);
    let manifest = AppUpdateManifest::parse(&arm64_only.to_string())?;
    let error = manifest
        .select_platform(TargetPlatform::DarwinAmd64)
        .unwrap_err();

    assert_debug_snapshot!(error);

    Ok(())
}

#[test]
fn app_update_versions_reject_path_unsafe_values() {
    for value in ["", ".", "..", "../0.2.0", "0.2.0/pv", "0.2.0\\pv"] {
        assert!(parse_version(value).is_err());
    }

    assert!(parse_version("0.2.0").is_ok());
}

fn invalid_fields(
    cases: impl IntoIterator<Item = (&'static str, &'static str, Value)>,
) -> Vec<(&'static str, AppUpdateManifestError)> {
    cases
        .into_iter()
        .map(|(name, path, value)| {
            let mut manifest = valid_manifest("darwin");
            *manifest.pointer_mut(path).unwrap() = value;
            (
                name,
                AppUpdateManifest::parse(&manifest.to_string()).unwrap_err(),
            )
        })
        .collect()
}

fn valid_manifest(os: &str) -> Value {
    let asset = |arch: &str, checksum: &str, helper_checksum: &str| {
        let platform = format!("{os}-{arch}");
        let base = "https://downloads.example.test/pv/0.2.0";
        json!({
            "platform": platform,
            "url": format!("{base}/pv-{platform}"),
            "sha256": checksum.repeat(64),
            "size": 12345678,
            "helper": {
                "version": "1.0.0",
                "protocol_version": 1,
                "url": format!("{base}/pv-helper-1.0.0-{platform}"),
                "sha256": helper_checksum.repeat(64),
                "size": 2345678
            }
        })
    };
    json!({
        "schema_version": 2,
        "channel": "stable",
        "version": "0.2.0",
        "minimum_pv_version": "0.1.0",
        "published_at": "2026-06-11T12:00:00Z",
        "assets": [asset("arm64", "a", "c"), asset("amd64", "b", "d")]
    })
}
