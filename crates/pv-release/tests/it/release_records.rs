use crate::{PHP_8_4_RECORD, REDIS_RECORD};
use anyhow::Result;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use pv_release::record::{ReleaseRecord, load_release_records};
use serde_json::{Value, json};

#[test]
fn release_records_reject_invalid_object_key_and_provenance_metadata() -> Result<()> {
    let redis: Value = serde_json::from_str(REDIS_RECORD)?;
    let mut php: Value = serde_json::from_str(PHP_8_4_RECORD)?;
    php["provenance"]["source_inputs"] = json!([
        {"name":"rar","source_url":"https://example.test/rar.tar.gz","source_sha256":"a".repeat(64)},
        {"name":"php","source_url":"https://example.test/php.tar.gz","source_sha256":"b".repeat(64)}
    ]);
    let mut errors = Vec::new();
    let mut reject = |name, original: &Value, field: &str, replacement: Value| {
        let mut record = original.clone();
        *record.pointer_mut(field).expect(field) = replacement;
        let error = ReleaseRecord::from_json(Utf8Path::new("invalid.json"), &record.to_string())
            .expect_err(name);
        errors.push((name, error));
    };
    for (name, field, value) in [
        (
            "absolute_object_key",
            "/object_key",
            "/resources/redis.tar.gz",
        ),
        (
            "parent_object_key",
            "/object_key",
            "resources/../redis.tar.gz",
        ),
        (
            "mismatched_object_key",
            "/object_key",
            "resources/mysql/8.0/7.2.5-pv1/darwin-arm64/redis-7.2.5-pv1-darwin-arm64.tar.gz",
        ),
        ("invalid_source_url", "/provenance/source_url", "not a url"),
        ("invalid_source_sha256", "/provenance/source_sha256", "bad"),
        ("invalid_recipe", "/provenance/recipe", "../build.sh"),
        ("invalid_commit", "/provenance/pv_commit", "not-a-commit"),
        ("empty_build_run", "/provenance/build_run_id", ""),
        (
            "mismatched_artifact_version",
            "/artifact_version",
            "7.2.5-pv2",
        ),
    ] {
        reject(name, &redis, field, json!(value));
    }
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
    let mut valid: Value = serde_json::from_str(PHP_8_4_RECORD)?;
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
