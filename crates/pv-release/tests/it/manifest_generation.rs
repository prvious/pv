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
    revocations: &[&str],
    defaults: Option<&str>,
) -> pv_release::Result<String> {
    let records = root.join("records");
    let revoked = root.join("revocations");
    for (directory, inputs) in [(&records, releases), (&revoked, revocations)] {
        fs_err::create_dir_all(directory).unwrap();
        for (index, record) in inputs.iter().enumerate() {
            fs_err::write(directory.join(format!("{index}.json")), record).unwrap();
        }
    }
    let defaults = defaults.map(|contents| {
        let path = root.join("default-tracks.toml");
        fs_err::write(&path, contents).unwrap();
        path
    });
    let request = ManifestRequest {
        records,
        revocations: revoked,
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
fn manifest_generator_merges_release_and_revocation_records() -> Result<()> {
    let directory = tempdir()?;
    let generate = |minimum: &str, floor: &str| -> Result<String> {
        let mut replacement: Value = serde_json::from_str(REDIS_7_2_6_ARM64)?;
        replacement["minimum_pv_version"] = json!(minimum);
        let output = generate_manifest(
            directory.path(),
            &[REDIS_RECORD, &replacement.to_string()],
            &[REDIS_7_2_5_REVOCATION],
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
    let output = generate_manifest(tempdir()?.path(), &[&php.to_string()], &[], None)?;
    ArtifactManifest::parse(&output)?;
    let manifest: Value = serde_json::from_str(&output)?;
    let artifact = &manifest["resources"][0]["tracks"][0]["artifacts"][0];
    assert_eq!(artifact["artifact_version"], "8.4.20-pv1");
    assert_eq!(artifact["php_extensions"], php["php_extensions"]);
    Ok(())
}

#[test]
fn manifest_generator_rejects_invalid_revocation_replacements() {
    let reject = |records: &[&str], revocations: &[&str]| {
        generate_manifest(tempdir().unwrap().path(), records, revocations, None).unwrap_err()
    };
    let revocations = [REDIS_7_2_5_REVOCATION];
    let missing_target = reject(&[REDIS_7_2_6_ARM64], &revocations);
    let missing_replacement = reject(&[REDIS_RECORD], &revocations);
    let self_replacement = reject(
        &[REDIS_RECORD],
        &[&REDIS_7_2_5_REVOCATION.replace("7.2.6-pv1", "7.2.5-pv1")],
    );
    let amd64 = REDIS_7_2_6_ARM64.replace("darwin-arm64", "darwin-amd64");
    let wrong_platform_replacement = reject(&[REDIS_RECORD, &amd64], &revocations);
    let revoked_replacement = reject(
        &[REDIS_RECORD, REDIS_7_2_6_ARM64],
        &[REDIS_7_2_5_REVOCATION, REDIS_7_2_6_REVOCATION],
    );
    assert_debug_snapshot!((
        missing_target,
        missing_replacement,
        self_replacement,
        wrong_platform_replacement,
        revoked_replacement,
    ));
}

const REDIS_7_2_6_ARM64: &str = r#"{
  "resource": "redis",
  "track": "7.2",
  "upstream_version": "7.2.6",
  "pv_build_revision": "pv1",
  "artifact_version": "7.2.6-pv1",
  "platform": "darwin-arm64",
  "object_key": "resources/redis/7.2/7.2.6-pv1/darwin-arm64/redis-7.2.6-pv1-darwin-arm64.tar.gz",
  "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
  "size": 84,
  "published_at": "2026-06-06T13:00:00Z",
  "minimum_pv_version": "0.1.0",
  "license_files": ["LICENSE"],
  "notice_files": ["NOTICE"],
  "provenance": {
    "source_url": "https://download.redis.io/releases/redis-7.2.6.tar.gz",
    "source_sha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
    "recipe": "release/artifacts/recipes/redis/build.sh",
    "pv_commit": "0123456789abcdef0123456789abcdef01234567",
    "build_run_id": "local-test"
  }
}"#;

const REDIS_7_2_5_REVOCATION: &str = r#"{
  "resource": "redis",
  "track": "7.2",
  "artifact_version": "7.2.5-pv1",
  "platform": "darwin-arm64",
  "reason": "security issue",
  "revoked_at": "2026-06-06T14:00:00Z",
  "replacement_artifact_version": "7.2.6-pv1"
}"#;

const REDIS_7_2_6_REVOCATION: &str = r#"{
  "resource": "redis",
  "track": "7.2",
  "artifact_version": "7.2.6-pv1",
  "platform": "darwin-arm64",
  "reason": "broken archive",
  "revoked_at": "2026-06-06T15:00:00Z"
}"#;
