use crate::PHP_8_4_RECORD;
use crate::manifest_generation::generate_manifest;
use anyhow::Result;
use camino_tempfile::tempdir;
use insta::{assert_debug_snapshot, assert_snapshot};
use resources::{ArtifactManifest, ResourceName, TrackSelector};

const PHP_TRACKS: &[&str] = &[PHP_8_3_RECORD, PHP_8_4_RECORD];

#[test]
fn manifest_generator_uses_default_track_metadata_for_multi_track_resources() -> Result<()> {
    let manifest_json = generate_manifest(
        tempdir()?.path(),
        PHP_TRACKS,
        &[],
        Some("[[resource]]\nname = 'php'\ndefault_track = '8.4'\n"),
    )?;
    let manifest = ArtifactManifest::parse(&manifest_json)?;
    let default_track =
        manifest.resolve_track(&ResourceName::new("php")?, TrackSelector::Latest)?;
    assert_eq!(default_track.as_str(), "8.4");
    assert_snapshot!(manifest_json);
    Ok(())
}

#[test]
fn manifest_generator_rejects_default_track_metadata_that_does_not_match_the_records() {
    let reject = |records: &[&str], defaults| {
        generate_manifest(tempdir().unwrap().path(), records, &[], defaults).unwrap_err()
    };
    let missing_default = reject(PHP_TRACKS, None);
    let missing_track = reject(
        PHP_TRACKS,
        Some("[[resource]]\nname = 'php'\ndefault_track = '8.5'\n"),
    );
    let missing_resource = reject(
        &[PHP_8_4_RECORD],
        Some("[[resource]]\nname = 'mysql'\ndefault_track = '8.0'\n"),
    );
    assert_debug_snapshot!((missing_default, missing_track, missing_resource));
}

const PHP_8_3_RECORD: &str = r#"{
  "resource": "php",
  "track": "8.3",
  "upstream_version": "8.3.31",
  "pv_build_revision": "pv1",
  "artifact_version": "8.3.31-pv1",
  "platform": "darwin-arm64",
  "object_key": "resources/php/8.3/8.3.31-pv1/darwin-arm64/php-8.3.31-pv1-darwin-arm64.tar.gz",
  "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "size": 42,
  "published_at": "2026-06-07T12:00:00Z",
  "minimum_pv_version": "0.1.0",
  "license_files": ["LICENSE"],
  "notice_files": ["NOTICE"],
  "provenance": {
    "source_url": "https://www.php.net/distributions/php-8.3.31.tar.gz",
    "source_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "recipe": "release/artifacts/recipes/php/build.sh",
    "pv_commit": "0123456789abcdef0123456789abcdef01234567",
    "build_run_id": "local-test"
  }
}"#;
