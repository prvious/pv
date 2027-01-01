use crate::{digest_and_size, sha256, snapshot_settings, write_archive, write_file};
use anyhow::{Context, Result};
use camino::Utf8Path;
use camino_tempfile::{Utf8TempDir, tempdir};
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_release::ReleaseError;
use pv_release::publication::{
    PublicationRequest, prepare_publication, validate_resource_candidate,
};
use resources::{ArtifactManifest, PvVersion, ReleaseChannel, TargetPlatform};
use serde_json::Value;
use std::iter;
use std::process::{Command, Output};

const DARWIN: [&str; 2] = ["darwin-arm64", "darwin-amd64"];
const NATIVE: [TargetPlatform; 2] = [TargetPlatform::DarwinArm64, TargetPlatform::DarwinAmd64];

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

    stage_and_read_manifest(&request)?;
    let stage = &request.stage;
    for (platform, archive, record) in originals {
        let key = format!("resources/redis/8.2/8.2.1-pv1/{platform}/redis-8.2.1-pv1-{platform}");
        assert_eq!(fs_err::read(stage.join(format!("{key}.tar.gz")))?, archive);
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
    revoke_redis(&request, "darwin-arm64")?;
    let candidate = stage_and_read_manifest(&request)?;
    let builds = ArtifactManifest::parse_for_channel(&candidate, ReleaseChannel::Beta)?
        .artifacts()
        .map(|artifact| {
            format!(
                "{} {} {} {:?}",
                artifact.artifact_version(),
                artifact.platform(),
                artifact.sha256().as_str(),
                artifact.revocation_state()
            )
        })
        .collect::<Vec<_>>();
    assert_snapshot!(builds.join("\n"), @r#"
    8.2.1-pv1 darwin-arm64 08c6024e302862dfd24934559fdf5c44a03f00260a27513cd34a98acd5a9a7da Revoked { reason: "bad package" }
    8.2.2-pv1 darwin-amd64 8b5ece5b07b5b53b0923c47ad446058dbf0591ed635931961ab4d31e6827c1cd Active
    8.2.2-pv1 darwin-arm64 da4fd14815b677b0c35d837bff87c204993a92a298601fe638d96a0572f09870 Active
    "#);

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
        request.stage = tempdir.path().join(format!("stage-{attempt}"));
        prepare_publication(&request)?;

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
            let key = object.as_str().context("missing object key")?;
            let output = upload_to_test_bucket(&bucket, &request.stage.join(key), key)?;
            assert!(
                output.status.success(),
                "{key}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        manifests.push(fs_err::read_to_string(
            bucket.join(plan["versioned_manifest"].as_str().unwrap()),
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

    request.stage = tempdir.path().join("stage");
    let error = prepare_publication(&request).unwrap_err();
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
                case "$key" in
                    records/*) echo 'An error occurred (ObjectLockedByBucketPolicy) 409' >&2 ;;
                    *) echo 'PreconditionFailed' >&2 ;;
                esac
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
    Ok(Command::new("bash")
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
    let candidate = stage_and_read_manifest(&request)?;
    assert_snapshot!(candidate);
    Ok(())
}

#[test]
fn publication_stage_requires_one_source_archive_per_candidate() -> Result<()> {
    let (tempdir, request) = publication_fixture()?;
    let name = "redis-8.2.1-pv1-darwin-arm64.tar.gz";
    let archive = request
        .source_archives
        .join("downloaded-artifact")
        .join(name);
    let reject = || {
        let error = prepare_publication(&request).unwrap_err();
        assert!(!request.stage.exists());
        error
    };

    write_redis(&request, &["darwin-arm64"], RedisRecord::Candidate)?;
    fs_err::remove_file(&archive)?;
    let missing = reject();

    write_redis(&request, &DARWIN, RedisRecord::Candidate)?;
    fs_err::copy(&archive, request.source_archives.join(name))?;
    let ambiguous = reject();
    snapshot_settings(tempdir.path()).bind(|| assert_debug_snapshot!((missing, ambiguous)));
    Ok(())
}

#[test]
fn promotion_requires_defaults_on_each_target_and_honors_withdrawals() -> Result<()> {
    let mut errors = Vec::new();
    for withdrawn in [false, true] {
        let (_tempdir, request) = publication_fixture()?;
        if withdrawn {
            write_redis(&request, &DARWIN, RedisRecord::Published)?;
            revoke_redis(&request, "darwin-amd64")?;
        } else {
            write_redis(&request, &["darwin-arm64"], RedisRecord::Candidate)?;
        }
        let candidate = stage_and_read_manifest(&request)?;
        validate_resource_candidate(
            &candidate,
            ReleaseChannel::Beta,
            &PvVersion::current()?,
            &request.defaults,
            &request.withdrawals,
            &NATIVE[..1],
        )?;
        errors.push(
            validate_resource_candidate(
                &candidate,
                ReleaseChannel::Beta,
                &PvVersion::current()?,
                &request.defaults,
                &request.withdrawals,
                &NATIVE,
            )
            .unwrap_err(),
        );
    }
    assert_debug_snapshot!(errors);
    Ok(())
}

#[test]
fn promotion_uses_saved_defaults_and_allows_an_incomplete_optional_track() -> Result<()> {
    let (tempdir, request) = publication_fixture()?;
    write_redis(&request, &DARWIN, RedisRecord::Candidate)?;
    write_redis(&request, &["darwin-arm64"], RedisRecord::OtherTrack)?;
    let candidate = stage_and_read_manifest(&request)?;
    write_file(&request.defaults, "redis = '7.2'\n")?;
    validate_resource_candidate(
        &candidate,
        ReleaseChannel::Beta,
        &PvVersion::current()?,
        &request.defaults,
        &request.withdrawals,
        &NATIVE,
    )?;
    revoke_redis(&request, "darwin-amd64")?;
    let error = validate_resource_candidate(
        &candidate,
        ReleaseChannel::Beta,
        &PvVersion::current()?,
        &request.defaults,
        &request.withdrawals,
        &NATIVE,
    )
    .unwrap_err();
    snapshot_settings(tempdir.path()).bind(|| assert_debug_snapshot!(error));
    Ok(())
}

fn publication_fixture() -> Result<(Utf8TempDir, PublicationRequest)> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let request = PublicationRequest {
        source_archives: root.join("source-archives"),
        candidate_records: root.join("candidate-records"),
        published_records: root.join("published-records"),
        withdrawals: root.join("withdrawn.toml"),
        defaults: root.join("default-tracks.toml"),
        stage: root.join("stage"),
        base_url: "https://artifacts.example.test".to_owned(),
    };
    for path in [
        &request.source_archives.join("downloaded-artifact"),
        &request.candidate_records,
        &request.published_records,
    ] {
        fs_err::create_dir_all(path)?;
    }
    write_file(&request.withdrawals, "")?;
    write_file(&request.defaults, "redis = '8.2'\n")?;
    Ok((tempdir, request))
}

fn stage_and_read_manifest(request: &PublicationRequest) -> Result<String> {
    prepare_publication(request)?;
    let plan: Value = serde_json::from_str(&fs_err::read_to_string(
        request.stage.join("publication-plan.json"),
    )?)?;
    let key = plan["versioned_manifest"]
        .as_str()
        .context("missing candidate key")?;
    let candidate = fs_err::read_to_string(request.stage.join(key))?;
    assert_eq!(
        key,
        format!("candidates/resources/{}.json", sha256(candidate.as_bytes()))
    );
    ArtifactManifest::parse_for_channel(&candidate, ReleaseChannel::Beta)?;
    Ok(candidate)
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

fn revoke_redis(request: &PublicationRequest, platform: &str) -> Result<()> {
    write_file(
        &request.withdrawals,
        format!(r#""redis:8.2:8.2.1-pv1:{platform}" = "bad package""#),
    )
}
