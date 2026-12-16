use crate::run_pv_release;
use anyhow::Result;
use camino_tempfile::tempdir;
use insta::assert_snapshot;
use pv_release::record::ReleaseRecord;
use serde_json::Value;

#[test]
fn release_record_writer_serializes_record_metadata() -> Result<()> {
    let tempdir = tempdir()?;
    let archive = tempdir.path().join("php-8.4.20-pv1-darwin-arm64.tar.gz");
    let record = tempdir
        .path()
        .join("records/php/8.4/8.4.20-pv1/darwin-arm64/php-8.4.20-pv1-darwin-arm64.json");
    fs_err::write(&archive, b"artifact bytes")?;

    let url = "https://www.php.net/distributions/php-8.4.20.tar.gz?mirror=primary&fallback=1";
    let digest = "a2def5d534d57c6a0236f2265de7537608af871900a4f7955eff463e9e38247d";
    let output = run_pv_release([
        "write-release-record",
        "--record",
        record.as_str(),
        "--archive",
        archive.as_str(),
        "--resource",
        "php",
        "--track",
        "8.4",
        "--upstream-version",
        "8.4.20",
        "--pv-build-revision",
        "pv1",
        "--platform",
        "darwin-arm64",
        "--object-key",
        "resources/php/8.4/8.4.20-pv1/darwin-arm64/php-8.4.20-pv1-darwin-arm64.tar.gz",
        "--source-url",
        url,
        "--source-sha256",
        digest,
        "--recipe",
        "release/artifacts/recipes/php/build.sh",
        "--pv-commit",
        "0123456789abcdef0123456789abcdef01234567",
        "--build-run-id",
        "run\"with\\escaping",
        "--minimum-pv-version",
        "0.1.0",
        "--published-at",
        "2026-06-08T12:00:00Z",
        "--license-file",
        "LICENSE",
        "--notice-file",
        "NOTICE",
        "--php-extension",
        "redis",
        "extension",
        "lib/php/extensions/redis.so",
        "--php-extension",
        "xdebug",
        "zend_extension",
        "lib/php/extensions/xdebug.so",
        "--source-input",
        "php",
        url,
        digest,
    ])?;
    assert!(output.status.success(), "{output:?}");

    let json = fs_err::read_to_string(&record)?;
    let parsed = ReleaseRecord::from_json(&record, &json)?;

    let written: Value = serde_json::from_str(&json)?;
    assert_eq!(
        serde_json::to_value(parsed.provenance())?,
        written["provenance"]
    );
    assert_eq!(
        serde_json::to_value(parsed.php_extensions())?,
        written["php_extensions"]
    );
    assert_snapshot!(json);
    Ok(())
}
