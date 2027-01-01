use crate::app_publication::{app_manifest_json, rejected_publication};
use crate::{assert_command_success, run_pv_release, sha256};
use anyhow::Result;
use camino_tempfile::tempdir;
use insta::{assert_debug_snapshot, assert_snapshot};
use platform::HELPER_PROTOCOL_VERSION;
use serde_json::{Value, json};

pub(super) type Helper<'a> = (&'a str, u32, &'a [u8]);

pub(super) fn app_record(
    version: &str,
    platform: &str,
    binary: &[u8],
    (helper_version, protocol, helper): Helper<'_>,
) -> Value {
    json!({
        "schema_version": 2,
        "version": version,
        "minimum_pv_version": "0.1.0",
        "published_at": "2026-06-13T15:00:00Z",
        "platform": platform,
        "object_key": format!("pv/{version}/pv-{platform}"),
        "sha256": sha256(binary),
        "size": binary.len(),
        "helper": {
            "version": helper_version,
            "protocol_version": protocol,
            "object_key": format!("pv/{version}/pv-helper-{platform}"),
            "sha256": sha256(helper),
            "size": helper.len(),
        },
        "provenance": {
            "source_url": "https://github.com/prvious/pv/actions/runs/987654321",
            "source_sha256": sha256(binary),
            "recipe": ".github/workflows/app-release.yml",
            "pv_commit": "0123456789abcdef0123456789abcdef01234567",
            "build_run_id": "987654321",
        }
    })
}

fn manifest_record(version: &str, platform: &str) -> Value {
    app_record(
        version,
        platform,
        format!("pv {platform}").as_bytes(),
        (version, 1, format!("pv helper {platform}").as_bytes()),
    )
}

#[test]
fn app_release_record_writer_serializes_binary_metadata() -> Result<()> {
    let tempdir = tempdir()?;
    let binary = tempdir.path().join("pv");
    let helper_binary = tempdir.path().join("pv-helper");
    let record = tempdir.path().join("records/pv/0.2.0/pv-darwin-arm64.json");
    fs_err::write(&binary, b"pv app bytes")?;
    fs_err::write(&helper_binary, b"pv helper bytes")?;

    let args = [
        "write-app-release-record",
        "--record",
        record.as_str(),
        "--binary",
        binary.as_str(),
        "--helper-binary",
        helper_binary.as_str(),
        "--version",
        "0.2.0",
        "--minimum-pv-version",
        "0.1.0",
        "--published-at",
        "2026-06-11T12:00:00Z",
        "--platform",
        "darwin-arm64",
        "--object-key",
        "pv/0.2.0/pv-darwin-arm64",
        "--helper-object-key",
        "pv/0.2.0/pv-helper-darwin-arm64",
        "--source-url",
        "https://github.com/prvious/pv/archive/refs/tags/v0.2.0.tar.gz",
        "--source-sha256",
        "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        "--recipe",
        ".github/workflows/app-release.yml",
        "--pv-commit",
        "0123456789abcdef0123456789abcdef01234567",
        "--build-run-id",
        "123456789",
        "--helper-changed-in",
    ];

    let output = run_pv_release(args.into_iter().chain(["0.1.0"]))?;
    assert_command_success(&output, "write-app-release-record")?;
    let json = fs_err::read_to_string(&record)?;
    assert_snapshot!(json);

    let beta = tempdir.path().join("beta.json");
    // This beta reused an older helper. Its embedded version determines whether to reuse it.
    let mut previous: Value = serde_json::from_str(&app_manifest_json("0.1.11"))?;
    let mut write_with_beta = |marker: &str, protocol: u32| {
        for asset in previous["assets"].as_array_mut().unwrap() {
            asset["helper"]["version"] = json!("0.1.9");
            asset["helper"]["protocol_version"] = json!(protocol);
        }
        fs_err::write(&beta, previous.to_string())?;
        run_pv_release(
            args.into_iter()
                .chain([marker, "--current-app-manifest", beta.as_str()]),
        )
    };
    assert!(
        !write_with_beta("0.2.1", HELPER_PROTOCOL_VERSION)?
            .status
            .success()
    );
    assert!(
        !write_with_beta("0.1.9", HELPER_PROTOCOL_VERSION + 1)?
            .status
            .success()
    );
    // A same-protocol fix uses this app's build even if the marker predates the tag.
    assert_command_success(
        &write_with_beta("0.1.10", HELPER_PROTOCOL_VERSION)?,
        "new helper",
    )?;
    assert_eq!(fs_err::read_to_string(&record)?, json);
    assert_command_success(
        &write_with_beta("0.1.9", HELPER_PROTOCOL_VERSION)?,
        "reuse helper",
    )?;
    let reused: Value = serde_json::from_slice(&fs_err::read(&record)?)?;
    assert_eq!(
        reused["helper"],
        json!({
            "version": "0.1.9",
            "protocol_version": HELPER_PROTOCOL_VERSION,
            "object_key": "pv/0.2.0/pv-helper-darwin-arm64",
            "sha256": sha256(b"pv helper"),
            "size": 9,
        })
    );

    Ok(())
}

#[test]
fn app_release_records_reject_invalid_record_metadata() -> Result<()> {
    let arm64 = manifest_record("0.2.0", "darwin-arm64");
    let mut failures = Vec::new();
    for (field, value) in [
        ("/version", json!("0.02.0")),
        ("/platform", json!("windows-amd64")),
        ("/size", json!(0)),
        ("/object_key", json!("pv/0.2.0/pv-darwin-amd64")),
        ("/helper/version", json!("0.3.0")),
        ("/helper/protocol_version", json!(0)),
        ("/helper/sha256", json!("not-a-sha256")),
        ("/helper/size", json!(0)),
        ("/helper/object_key", json!("pv/wrong-key")),
    ] {
        let mut invalid = arm64.clone();
        *invalid.pointer_mut(field).unwrap() = value;
        failures.push((field, rejected_publication(&[invalid])?));
    }
    let mut duplicate = arm64.clone();
    duplicate["sha256"] = json!(sha256(b"other binary"));
    for (case, record) in [
        ("duplicate_platform", duplicate),
        (
            "inconsistent_metadata",
            manifest_record("0.3.0", "darwin-amd64"),
        ),
    ] {
        failures.push((case, rejected_publication(&[arm64.clone(), record])?));
    }
    assert_debug_snapshot!(failures);
    Ok(())
}
