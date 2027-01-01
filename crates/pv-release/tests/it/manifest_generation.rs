use crate::{PHP_8_4_RECORD, REDIS_RECORD};
use anyhow::Result;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_release::manifest::ManifestRequest;
use resources::ArtifactManifest;
use serde_json::{Value, json};

/// Write fixture inputs separately from the generator, so only its errors reach error snapshots.
pub(super) fn generate_manifest(
    root: &Utf8Path,
    releases: &[&str],
    withdrawals: &str,
    defaults: Option<&str>,
) -> pv_release::Result<String> {
    let records = root.join("records");
    let path = root.join("withdrawn.toml");
    fs_err::write(&path, withdrawals).unwrap();
    fs_err::create_dir_all(&records).unwrap();
    for (index, record) in releases.iter().enumerate() {
        fs_err::write(records.join(format!("{index}.json")), record).unwrap();
    }
    let defaults = defaults.map(|contents| {
        let path = root.join("default-tracks.toml");
        fs_err::write(&path, contents).unwrap();
        path
    });
    let request = ManifestRequest {
        records,
        withdrawals: Some(path),
        defaults,
        output: root.join("dist/manifest.json"),
        base_url: "https://artifacts.example.test".to_owned(),
    };
    request
        .generate()
        .inspect_err(|_| assert!(!request.output.exists()))?;
    Ok(fs_err::read_to_string(request.output).unwrap())
}

#[test]
fn manifest_generator_includes_withdrawal_reason() -> Result<()> {
    let directory = tempdir()?;
    let generate = |minimum: &str, floor: &str| -> Result<String> {
        let mut replacement: Value = serde_json::from_str(&redis_7_2_6())?;
        replacement["minimum_pv_version"] = json!(minimum);
        let output = generate_manifest(
            directory.path(),
            &[REDIS_RECORD, &replacement.to_string()],
            WITHDRAW_REDIS,
            None,
        )?;
        let manifest: Value = serde_json::from_str(&output)?;
        let active = &manifest["resources"][0]["tracks"][0]["artifacts"][1];
        assert_eq!(manifest["minimum_pv_version"], floor);
        assert_eq!(active["artifact_version"], "7.2.6-pv1");
        assert_eq!(active["minimum_pv_version"], minimum);
        Ok(output)
    };
    generate("0.3.1", "0.3.1")?;
    let manifest_json = generate("999.0.0", "0.3.2")?;
    assert_snapshot!(manifest_json);
    Ok(())
}

#[test]
fn manifest_generator_includes_php_extension_metadata() -> Result<()> {
    let mut php: Value = serde_json::from_str(PHP_8_4_RECORD)?;
    php["php_extensions"] = json!([
        {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"},
        {"name":"xdebug","load_kind":"zend_extension","path":"lib/php/extensions/xdebug.so"}
    ]);
    let output = generate_manifest(tempdir()?.path(), &[&php.to_string()], "", None)?;
    ArtifactManifest::parse(&output)?;
    let manifest: Value = serde_json::from_str(&output)?;
    let artifact = &manifest["resources"][0]["tracks"][0]["artifacts"][0];
    assert_eq!(artifact["artifact_version"], "8.4.20-pv1");
    assert_eq!(artifact["php_extensions"], php["php_extensions"]);
    Ok(())
}

#[test]
fn withdrawals_reject_unknown_builds_and_empty_reasons() {
    let directory = tempdir().unwrap();
    let reject = |withdrawals| {
        generate_manifest(directory.path(), &[&redis_7_2_6()], withdrawals, None).unwrap_err()
    };
    assert_debug_snapshot!((
        reject(WITHDRAW_REDIS),
        reject(r#""redis:7.2:7.2.6-pv1:darwin-arm64" = " ""#),
    ));
}

#[test]
fn withdrawing_the_last_build_can_be_reversed() -> Result<()> {
    let directory = tempdir()?;
    for withdrawals in [WITHDRAW_REDIS, ""] {
        let output = generate_manifest(directory.path(), &[REDIS_RECORD], withdrawals, None)?;
        let manifest: Value = serde_json::from_str(&output)?;
        let artifact = &manifest["resources"][0]["tracks"][0]["artifacts"][0];
        assert_eq!(artifact["revoked"] == true, !withdrawals.is_empty());
    }
    Ok(())
}

fn redis_7_2_6() -> String {
    REDIS_RECORD
        .replace("7.2.5", "7.2.6")
        .replace("T12:00:00Z", "T13:00:00Z")
        .replace(&"a".repeat(64), &"c".repeat(64))
        .replace(&"b".repeat(64), &"d".repeat(64))
        .replace("\"size\": 42", "\"size\": 84")
}

const WITHDRAW_REDIS: &str = r#""redis:7.2:7.2.5-pv1:darwin-arm64" = "security issue""#;
