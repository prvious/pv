use crate::REDIS_RECORD;
use anyhow::Result;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use pv_release::Result as ReleaseResult;
use pv_release::record::{
    ReleaseRecord, RevocationRecord, load_release_records, load_revocation_records,
};
use serde_json::{Value, json};

#[test]
fn release_records_reject_invalid_object_key_and_provenance_metadata() -> Result<()> {
    let redis: Value = serde_json::from_str(REDIS_RECORD)?;
    let php: Value = serde_json::from_str(FRANKENPHP_RELEASE_RECORD_WITH_SOURCE_INPUTS)?;
    let mut errors = Vec::new();
    let mut reject = |name, original: &Value, field: &str, replacement: Value| {
        let mut record = original.clone();
        *record.pointer_mut(field).expect(field) = replacement;
        let error = ReleaseRecord::from_json(Utf8Path::new("invalid.json"), &record.to_string())
            .expect_err(name);
        errors.push((name, error));
    };
    reject(
        "absolute_object_key",
        &redis,
        "/object_key",
        json!("/resources/redis.tar.gz"),
    );
    reject(
        "parent_object_key",
        &redis,
        "/object_key",
        json!("resources/../redis.tar.gz"),
    );
    reject(
        "mismatched_object_key",
        &redis,
        "/object_key",
        json!("resources/mysql/8.0/7.2.5-pv1/darwin-arm64/redis-7.2.5-pv1-darwin-arm64.tar.gz"),
    );
    reject(
        "invalid_source_url",
        &redis,
        "/provenance/source_url",
        json!("not a url"),
    );
    reject(
        "invalid_source_sha256",
        &redis,
        "/provenance/source_sha256",
        json!("bad"),
    );
    reject(
        "invalid_recipe",
        &redis,
        "/provenance/recipe",
        json!("../build.sh"),
    );
    reject(
        "invalid_commit",
        &redis,
        "/provenance/pv_commit",
        json!("not-a-commit"),
    );
    reject(
        "empty_build_run",
        &redis,
        "/provenance/build_run_id",
        json!(""),
    );
    reject(
        "mismatched_artifact_version",
        &redis,
        "/artifact_version",
        json!("7.2.5-pv2"),
    );
    reject("missing_license", &redis, "/license_files", json!([]));
    for (name, field, value) in [
        ("invalid_source_input_name", "name", "PHP source"),
        ("invalid_source_input_url", "source_url", "not a url"),
        ("invalid_source_input_sha256", "source_sha256", "bad"),
    ] {
        reject(
            name,
            &php,
            &format!("/provenance/source_inputs/1/{field}"),
            json!(value),
        );
    }
    assert_debug_snapshot!(errors);
    Ok(())
}

#[test]
fn release_records_reject_invalid_php_extension_metadata() -> Result<()> {
    let mut valid: Value = serde_json::from_str(FRANKENPHP_RELEASE_RECORD_WITH_SOURCE_INPUTS)?;
    valid["php_extensions"] = json!([
        {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"},
        {"name":"xdebug","load_kind":"zend_extension","path":"lib/php/extensions/xdebug.so"}
    ]);
    let path = Utf8Path::new("invalid-php-extension.json");
    ReleaseRecord::from_json(path, &valid.to_string())?;
    let mut cases = Vec::new();
    for (name, index, field, value) in [
        ("empty_name", 0, "name", ""),
        ("invalid_load_kind", 0, "load_kind", "module"),
        ("empty_path", 0, "path", ""),
        ("current_dir_path", 0, "path", "."),
        ("parent_path", 0, "path", "../redis.so"),
        ("duplicate_name", 1, "name", "redis"),
    ] {
        let mut record = valid.clone();
        record["php_extensions"][index][field] = json!(value);
        cases.push((
            name,
            ReleaseRecord::from_json(path, &record.to_string()).expect_err(name),
        ));
    }
    let mut redis: Value = serde_json::from_str(REDIS_RECORD)?;
    redis["php_extensions"] = json!([valid["php_extensions"][0]]);
    cases.push((
        "non_php_resource",
        ReleaseRecord::from_json(path, &redis.to_string()).unwrap_err(),
    ));
    assert_debug_snapshot!(cases);
    Ok(())
}

#[test]
fn release_record_loader_rejects_duplicate_artifact_identity() -> Result<()> {
    let tempdir = tempdir()?;
    fs_err::write(tempdir.path().join("one.json"), REDIS_RECORD)?;
    fs_err::write(tempdir.path().join("two.json"), REDIS_RECORD)?;

    assert_debug_snapshot!(load_release_records(tempdir.path()));

    Ok(())
}

#[test]
fn revocation_loader_rejects_conflicting_revocations() -> Result<()> {
    let cases = [
        ("duplicate", VALID_REVOCATION_RECORD.to_string()),
        (
            "different_reason",
            VALID_REVOCATION_RECORD.replace("security issue", "broken archive"),
        ),
        (
            "different_replacement",
            VALID_REVOCATION_RECORD.replace(
                "\"replacement_artifact_version\": \"7.2.6-pv1\"",
                "\"replacement_artifact_version\": \"7.2.7-pv1\"",
            ),
        ),
        (
            "different_revoked_at",
            VALID_REVOCATION_RECORD.replace(
                "\"revoked_at\": \"2026-06-06T13:00:00Z\"",
                "\"revoked_at\": \"2026-06-06T14:00:00Z\"",
            ),
        ),
    ]
    .into_iter()
    .map(|(name, second_record)| Ok((name, load_revocation_pair(&second_record)?)))
    .collect::<Result<Vec<_>>>()?;

    assert_debug_snapshot!(cases);

    Ok(())
}

fn load_revocation_pair(second_record: &str) -> Result<ReleaseResult<Vec<RevocationRecord>>> {
    let tempdir = tempdir()?;
    fs_err::write(tempdir.path().join("one.json"), VALID_REVOCATION_RECORD)?;
    fs_err::write(tempdir.path().join("two.json"), second_record)?;

    Ok(load_revocation_records(tempdir.path()))
}

const FRANKENPHP_RELEASE_RECORD_WITH_SOURCE_INPUTS: &str = r#"{
  "resource": "frankenphp",
  "track": "8.4",
  "upstream_version": "8.4.20-frankenphp1.12.3",
  "pv_build_revision": "pv1",
  "artifact_version": "8.4.20-frankenphp1.12.3-pv1",
  "platform": "darwin-arm64",
  "object_key": "resources/frankenphp/8.4/8.4.20-frankenphp1.12.3-pv1/darwin-arm64/frankenphp-8.4.20-frankenphp1.12.3-pv1-darwin-arm64.tar.gz",
  "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "size": 42,
  "published_at": "2026-06-06T12:00:00Z",
  "minimum_pv_version": "0.1.0",
  "license_files": ["LICENSE"],
  "notice_files": ["NOTICE"],
  "provenance": {
    "source_url": "https://github.com/php/frankenphp/archive/refs/tags/v1.12.3.tar.gz",
    "source_sha256": "2996fb95bbdf8410847fdcd59df04cd2e297568f6472ebe488af5fb5f3c79363",
    "source_inputs": [
      {
        "name": "frankenphp",
        "source_url": "https://github.com/php/frankenphp/archive/refs/tags/v1.12.3.tar.gz",
        "source_sha256": "2996fb95bbdf8410847fdcd59df04cd2e297568f6472ebe488af5fb5f3c79363"
      },
      {
        "name": "php",
        "source_url": "https://www.php.net/distributions/php-8.4.20.tar.gz",
        "source_sha256": "a2def5d534d57c6a0236f2265de7537608af871900a4f7955eff463e9e38247d"
      }
    ],
    "recipe": "release/artifacts/recipes/php/build.sh",
    "pv_commit": "0123456789abcdef0123456789abcdef01234567",
    "build_run_id": "local-test"
  }
}"#;

const VALID_REVOCATION_RECORD: &str = r#"{
  "resource": "redis",
  "track": "7.2",
  "artifact_version": "7.2.5-pv1",
  "platform": "darwin-arm64",
  "reason": "security issue",
  "revoked_at": "2026-06-06T13:00:00Z",
  "replacement_artifact_version": "7.2.6-pv1"
}"#;
