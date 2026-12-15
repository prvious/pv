use crate::{digest_and_size, write_archive, write_file};
use anyhow::{Context, Result};
use camino::Utf8Path;
use camino_tempfile::{Utf8TempDir, tempdir};
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_release::ReleaseError;
use pv_release::publication::{PublicationRequest, prepare_publication};
use resources::{ArtifactManifest, ArtifactPlatform, TargetPlatform};
use serde_json::{Value, json};
use std::iter;
use std::process::Output;

#[expect(
    clippy::disallowed_types,
    reason = "publication tests execute the release upload script against local storage"
)]
type StdCommand = std::process::Command;

type ErrorSummary = (String, String, String);
const DARWIN: [&str; 2] = ["darwin-arm64", "darwin-amd64"];
const NATIVE: [ArtifactPlatform; 2] = [
    ArtifactPlatform::Native(TargetPlatform::DarwinArm64),
    ArtifactPlatform::Native(TargetPlatform::DarwinAmd64),
];
const VERSIONED_KEY: &str = "manifests/runs/123456789/manifest.json";

#[test]
fn publication_stage_rekeys_flat_archives_and_writes_upload_plan() -> Result<()> {
    let (_tempdir, request) = publication_fixture()?;
    write_redis(&request, &DARWIN, RedisRecord::Candidate)?;
    let mut originals = Vec::new();
    for platform in DARWIN {
        let name = format!("redis-8.2.1-pv1-{platform}");
        let archive = request
            .source_archives
            .join("downloaded-artifact")
            .join(format!("{name}.tar.gz"));
        let record = request.candidate_records.join(format!("{name}.json"));
        originals.push((platform, fs_err::read(archive)?, fs_err::read(record)?));
    }

    stage_and_read_manifest(&request, &NATIVE)?;
    let stage = &request.stage;
    for (platform, archive, record) in originals {
        let key = format!("resources/redis/8.2/8.2.1-pv1/{platform}/redis-8.2.1-pv1-{platform}");
        assert_eq!(
            fs_err::read(stage.join(format!("archives/{key}.tar.gz")))?,
            archive
        );
        assert_eq!(
            fs_err::read(stage.join(format!("records/{key}.json")))?,
            record
        );
    }
    assert_snapshot!(fs_err::read_to_string(stage.join("publication-plan.json"))?);

    Ok(())
}

#[test]
fn publication_stage_merges_published_records_revocations_and_candidates() -> Result<()> {
    let (_tempdir, request) = publication_fixture()?;
    write_redis(&request, &DARWIN, RedisRecord::Replacement)?;
    write_redis(&request, &["darwin-arm64"], RedisRecord::Published)?;
    revoke_redis(&request, "darwin-arm64", Some("8.2.2-pv1"))?;
    let stable_manifest = stage_and_read_manifest(&request, &NATIVE)?;
    assert_snapshot!(stable_manifest);

    Ok(())
}

#[test]
fn resource_publication_can_retry_with_the_same_objects() -> Result<()> {
    let (tempdir, mut request) = publication_fixture()?;
    write_redis(&request, &DARWIN, RedisRecord::Candidate)?;
    let bucket = tempdir.path().join("bucket");
    request.published_records = bucket.join("records");
    fs_err::create_dir_all(&request.published_records)?;

    let mut manifests = Vec::new();
    for attempt in [1, 2] {
        request.versioned_manifest_key =
            format!("manifests/runs/123456789/987654321/{attempt}/manifest.json");
        request.stage = tempdir.path().join(format!("stage-{attempt}"));
        prepare_publication(&request, &NATIVE)?;

        let plan: Value = serde_json::from_str(&fs_err::read_to_string(
            request.stage.join("publication-plan.json"),
        )?)?;
        let immutable_uploads = plan["immutable_uploads"]
            .as_array()
            .context("missing immutable uploads")?;
        assert_eq!(immutable_uploads.len(), 4);
        for object in immutable_uploads
            .iter()
            .chain(iter::once(&plan["versioned_manifest"]))
        {
            let path = object["local_path"]
                .as_str()
                .context("missing local path")?;
            let key = object["object_key"]
                .as_str()
                .context("missing object key")?;
            let output = upload_to_test_bucket(&bucket, &request.stage.join(path), key)?;
            assert!(
                output.status.success(),
                "{key}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        manifests.push(fs_err::read_to_string(
            bucket.join(&request.versioned_manifest_key),
        )?);
    }
    assert_eq!(manifests[0], manifests[1]);

    let record_key =
        "records/resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.json";
    let record = bucket.join(record_key);
    let original_bytes = fs_err::read_to_string(&record)?;
    let different_bytes = original_bytes.replacen('\n', "\t", 1);
    assert_eq!(different_bytes.len(), original_bytes.len());
    assert_ne!(different_bytes, original_bytes);
    write_file(&record, &different_bytes)?;

    request.versioned_manifest_key =
        "manifests/runs/123456789/987654321/3/manifest.json".to_owned();
    request.stage = tempdir.path().join("stage");
    let error = prepare_publication(&request, &NATIVE).unwrap_err();
    assert_eq!(
        error,
        ReleaseError::ImmutablePublicationObjectExists {
            key: record_key.to_string()
        }
    );
    assert!(!request.stage.exists());

    let staged_record = tempdir.path().join("stage-1").join(record_key);
    let output = upload_to_test_bucket(&bucket, &staged_record, record_key)?;
    assert!(!output.status.success());
    assert_snapshot!(String::from_utf8(output.stderr)?, @"immutable object already exists with different content: records/resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.json");
    assert_eq!(fs_err::read_to_string(&record)?, different_bytes);

    Ok(())
}

fn upload_to_test_bucket(bucket: &Utf8Path, path: &Utf8Path, key: &str) -> Result<Output> {
    let script = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/release/upload-immutable-object.sh");
    let storage = r#"
aws() {
    [ "$1" = s3api ] || return 2
    local operation=$2 key body condition
    shift 2
    while [ "$#" -gt 1 ]; do
        case "$1" in
            --key) key=$2 ;;
            --body) body=$2 ;;
            --if-none-match) condition=$2 ;;
        esac
        shift 2
    done
    local object="$R2_BUCKET/$key"
    case "$operation" in
        put-object)
            if [ "${condition:-}" = '*' ] && [ -e "$object" ]; then
                printf '%s\n' 'PreconditionFailed' >&2
                return 1
            fi
            mkdir -p "$(dirname "$object")"
            cp "$body" "$object" ;;
        get-object) cp "$object" "$1" ;;
        *) return 2 ;;
    esac
}
source "$@"
"#;
    Ok(StdCommand::new("bash")
        .args([
            "-c",
            storage,
            "upload-test",
            script.as_str(),
            path.as_str(),
            key,
        ])
        .env("R2_BUCKET", bucket)
        .env("R2_ENDPOINT", "https://artifacts.example.test")
        .env(
            "RUNNER_TEMP",
            bucket.parent().context("bucket has no parent")?,
        )
        .output()?)
}

#[test]
fn publication_stage_allows_configured_native_platform_subset() -> Result<()> {
    let (_tempdir, request) = publication_fixture()?;
    write_redis(&request, &["darwin-arm64"], RedisRecord::Candidate)?;
    let stable_manifest = stage_and_read_manifest(&request, &NATIVE[..1])?;
    assert_snapshot!(stable_manifest);
    Ok(())
}

#[test]
fn publication_stage_rejects_missing_archive_before_manifest_write() -> Result<()> {
    let (tempdir, request) = publication_fixture()?;
    write_redis(&request, &["darwin-arm64"], RedisRecord::Candidate)?;
    fs_err::remove_file(
        request
            .source_archives
            .join("downloaded-artifact/redis-8.2.1-pv1-darwin-arm64.tar.gz"),
    )?;
    let error = prepare_publication(&request, &NATIVE).unwrap_err();
    assert_debug_snapshot!(publication_error_summary(error, tempdir.path()));
    assert!(!request.stage.join("manifest.json").exists());
    Ok(())
}

#[test]
fn publication_stage_rejects_colliding_manifest_keys_before_write() -> Result<()> {
    let archive_key =
        "resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.tar.gz";
    let record_key =
        "records/resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.json";
    let cases = [
        (
            "reserved stable key",
            VERSIONED_KEY,
            "records/manifest.json",
        ),
        (
            "versioned key is a candidate record",
            record_key,
            "manifest.json",
        ),
        (
            "versioned key is the publication plan",
            "publication-plan.json",
            "manifest.json",
        ),
        (
            "stable and versioned keys match",
            "manifest.json",
            "manifest.json",
        ),
        (
            "versioned key is a candidate archive",
            archive_key,
            "manifest.json",
        ),
        (
            "stable key outside the manifest entrypoint",
            VERSIONED_KEY,
            archive_key,
        ),
    ];
    let mut outcomes = Vec::new();

    for (case, versioned_key, stable_key) in cases {
        let (tempdir, mut request) = publication_fixture()?;
        write_redis(&request, &DARWIN, RedisRecord::Candidate)?;
        request.versioned_manifest_key = versioned_key.to_owned();
        request.stable_manifest_key = stable_key.to_owned();
        let error = prepare_publication(&request, &NATIVE).unwrap_err();

        for key in [versioned_key, stable_key, "publication-plan.json"] {
            assert!(
                !request.stage.join(key).exists(),
                "{case}: `{key}` was written before the keys were rejected"
            );
        }
        outcomes.push((case, publication_error_summary(error, tempdir.path())));
    }

    assert_debug_snapshot!(outcomes);

    Ok(())
}

#[test]
fn publication_stage_rejects_public_manifest_missing_native_platform_before_write() -> Result<()> {
    let (tempdir, request) = publication_fixture()?;
    write_redis(&request, &["darwin-arm64"], RedisRecord::Candidate)?;
    let error = prepare_publication(&request, &NATIVE).unwrap_err();
    assert_debug_snapshot!(publication_error_summary(error, tempdir.path()));
    assert!(!request.stage.exists());

    Ok(())
}

#[test]
fn publication_stage_rejects_public_manifest_with_only_revoked_native_platform() -> Result<()> {
    let (tempdir, request) = publication_fixture()?;
    write_redis(&request, &DARWIN, RedisRecord::Published)?;
    revoke_redis(&request, "darwin-amd64", None)?;
    let error = prepare_publication(&request, &NATIVE).unwrap_err();
    assert_debug_snapshot!(publication_error_summary(error, tempdir.path()));
    assert!(!request.stage.join("manifest.json").exists());

    Ok(())
}

#[test]
fn publication_stage_rejects_non_default_native_track_missing_platform() -> Result<()> {
    let (tempdir, request) = publication_fixture()?;
    write_redis(&request, &DARWIN, RedisRecord::Candidate)?;
    write_redis(&request, &["darwin-arm64"], RedisRecord::OtherTrack)?;
    let error = prepare_publication(&request, &NATIVE).unwrap_err();
    assert_debug_snapshot!(publication_error_summary(error, tempdir.path()));
    assert!(!request.stage.join("manifest.json").exists());

    Ok(())
}

fn publication_fixture() -> Result<(Utf8TempDir, PublicationRequest)> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let request = PublicationRequest {
        source_archives: root.join("source-archives"),
        candidate_records: root.join("candidate-records"),
        published_records: root.join("published-records"),
        published_revocations: root.join("published-revocations"),
        defaults: root.join("default-tracks.toml"),
        stage: root.join("stage"),
        base_url: "https://artifacts.example.test".to_owned(),
        versioned_manifest_key: VERSIONED_KEY.to_owned(),
        stable_manifest_key: "manifest.json".to_owned(),
    };
    for path in [
        &request.source_archives.join("downloaded-artifact"),
        &request.candidate_records,
        &request.published_records,
        &request.published_revocations,
    ] {
        fs_err::create_dir_all(path)?;
    }
    write_file(
        &request.defaults,
        "[[resource]]\nname = \"redis\"\ndefault_track = \"8.2\"\n",
    )?;
    Ok((tempdir, request))
}

fn stage_and_read_manifest(
    request: &PublicationRequest,
    platforms: &[ArtifactPlatform],
) -> Result<String> {
    prepare_publication(request, platforms)?;
    let versioned = fs_err::read_to_string(request.stage.join(VERSIONED_KEY))?;
    let stable = fs_err::read_to_string(request.stage.join("manifest.json"))?;
    assert_eq!(versioned, stable);
    ArtifactManifest::parse(&stable)?;
    Ok(stable)
}

enum RedisRecord {
    Candidate,
    Published,
    Replacement,
    OtherTrack,
}

fn write_redis(
    request: &PublicationRequest,
    platforms: &[&str],
    record: RedisRecord,
) -> Result<()> {
    let (track, upstream_version, published_at, payload): (_, _, _, &[u8]) = match record {
        RedisRecord::Candidate => ("8.2", "8.2.1", "2026-06-08T12:00:00Z", b"redis"),
        RedisRecord::Published => ("8.2", "8.2.1", "2026-06-08T12:00:00Z", b"redis-old"),
        RedisRecord::Replacement => ("8.2", "8.2.2", "2026-06-08T13:00:00Z", b"redis-new"),
        RedisRecord::OtherTrack => ("7.2", "7.2.5", "2026-06-08T11:00:00Z", b"redis-old-track"),
    };
    let artifact_version = format!("{upstream_version}-pv1");
    for platform in platforms {
        let artifact_basename = format!("redis-{artifact_version}-{platform}");
        let archive = request
            .source_archives
            .join("downloaded-artifact")
            .join(format!("{artifact_basename}.tar.gz"));
        write_archive(
            &archive,
            &[
                (&format!("{artifact_basename}/LICENSE"), b"license"),
                (&format!("{artifact_basename}/NOTICE"), b"notice"),
                (&format!("{artifact_basename}/bin/redis-server"), payload),
            ],
        )?;
        let (sha256, size) = digest_and_size(&fs_err::read(&archive)?);
        let file = format!("{artifact_basename}.json");
        let path = if matches!(record, RedisRecord::Published) {
            request.published_records.join(format!(
                "resources/redis/{track}/{artifact_version}/{platform}/{file}"
            ))
        } else {
            request.candidate_records.join(file)
        };
        write_file(
            &path,
            format!(
                r#"{{
  "resource": "redis",
  "track": "{track}",
  "upstream_version": "{upstream_version}",
  "pv_build_revision": "pv1",
  "artifact_version": "{artifact_version}",
  "platform": "{platform}",
  "object_key": "resources/redis/{track}/{artifact_version}/{platform}/{artifact_basename}.tar.gz",
  "sha256": "{sha256}",
  "size": {size},
  "published_at": "{published_at}",
  "minimum_pv_version": "0.1.0",
  "license_files": ["LICENSE"],
  "notice_files": ["NOTICE"],
  "provenance": {{
    "source_url": "https://download.redis.io/releases/redis-{upstream_version}.tar.gz",
    "source_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "recipe": "release/artifacts/recipes/redis/build.sh",
    "pv_commit": "0123456789abcdef0123456789abcdef01234567",
    "build_run_id": "123456789"
  }}
}}"#
            ),
        )?;
    }
    Ok(())
}

fn revoke_redis(
    request: &PublicationRequest,
    platform: &str,
    replacement: Option<&str>,
) -> Result<()> {
    let mut revocation = json!({
        "resource": "redis",
        "track": "8.2",
        "artifact_version": "8.2.1-pv1",
        "platform": platform,
        "reason": "bad package",
        "revoked_at": "2026-06-08T14:00:00Z",
    });
    if let Some(replacement) = replacement {
        revocation["replacement_artifact_version"] = json!(replacement);
    }
    write_file(
        &request
            .published_revocations
            .join(format!("redis-8.2.1-pv1-{platform}.json")),
        revocation.to_string(),
    )
}

fn publication_error_summary(error: ReleaseError, root: &Utf8Path) -> ErrorSummary {
    match error {
        ReleaseError::InvalidPublicationInput { path, reason } => (
            "InvalidPublicationInput".to_string(),
            relative_path(Utf8Path::new(&path), root),
            reason,
        ),
        ReleaseError::ImmutablePublicationObjectExists { key } => (
            "ImmutablePublicationObjectExists".to_string(),
            key,
            String::new(),
        ),
        ReleaseError::GeneratedManifestInvalid { reason } => (
            "GeneratedManifestInvalid".to_string(),
            String::new(),
            reason,
        ),
        error => ("Other".to_string(), String::new(), error.to_string()),
    }
}

fn relative_path(path: &Utf8Path, root: &Utf8Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string()
}
