use std::io::{BufRead, BufReader, Error, Write};
use std::net::TcpListener;
use std::time::Duration;

use anyhow::Result;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use platform::clock;
use resources::{
    ArtifactDownloader, ArtifactManifest, ArtifactManifestCache, ArtifactManifestSource,
    DOWNLOAD_RETRY_BACKOFF, ManifestArtifact,
    ManifestPolicy::{AllowCached, LatestOnly},
    ResourceHttpClient, ResourceName, ResourcesError, TargetPlatform, TrackName,
    UreqResourceHttpClient,
};
use state::fs::read_dir_paths;

use crate::download::{RecordingDownloadProgress, ScriptedClient};

#[test]
fn manifest_cache_fetches_latest_and_falls_back_to_cached_manifest() -> Result<()> {
    let tempdir = tempdir()?;
    let cache = ArtifactManifestCache::new(tempdir.path().join("downloads"));
    let client = ScriptedClient::default().with_text(VALID_MANIFEST);

    let manifest = cache.refresh(AllowCached, MANIFEST_URL, &client)?;
    assert_eq!(manifest.source, ArtifactManifestSource::Latest);

    let offline = ResourcesError::HttpRequestFailed {
        url: MANIFEST_URL.to_owned(),
        reason: "offline".to_owned(),
    };
    let client = ScriptedClient::default()
        .with_text_error(offline.clone())
        .with_text_error(offline.clone());
    assert_eq!(
        cache
            .refresh(LatestOnly, MANIFEST_URL, &client)
            .unwrap_err(),
        offline
    );
    let cached = cache.refresh(AllowCached, MANIFEST_URL, &client)?;

    assert_debug_snapshot!(cached.source);
    assert_debug_snapshot!(cached.manifest);

    Ok(())
}

#[test]
fn manifest_cache_rejects_invalid_manifest_url_with_or_without_cached_manifest() -> Result<()> {
    let tempdir = tempdir()?;
    let cache = ArtifactManifestCache::new(tempdir.path().join("downloads"));
    let invalid_url = "http://artifacts.example.test/manifest.json";

    let refresh = || cache.refresh(AllowCached, invalid_url, &ScriptedClient::default());
    let without_cache = refresh();
    cache.refresh(
        AllowCached,
        MANIFEST_URL,
        &ScriptedClient::default().with_text(VALID_MANIFEST),
    )?;
    let with_cache = refresh();

    assert_debug_snapshot!([without_cache, with_cache]);

    Ok(())
}

#[test]
fn manifest_cache_falls_back_only_when_latest_manifest_is_unavailable_or_unreadable() -> Result<()>
{
    let tempdir = tempdir()?;
    let cache = ArtifactManifestCache::new(tempdir.path().join("downloads"));
    cache.refresh(
        AllowCached,
        MANIFEST_URL,
        &ScriptedClient::default().with_text(VALID_MANIFEST),
    )?;

    let status_client = |status_code| {
        ScriptedClient::default().with_text_error(ResourcesError::HttpStatusFailed {
            url: MANIFEST_URL.to_string(),
            status_code,
        })
    };
    let cases = [
        ("status_403", status_client(403)),
        ("status_404", status_client(404)),
        ("status_500", status_client(500)),
        ("invalid_payload", ScriptedClient::default().with_text("{")),
        (
            "newer_minimum_pv_version",
            ScriptedClient::default().with_text(&VALID_MANIFEST.replacen(
                "\"minimum_pv_version\": \"0.1.0\"",
                "\"minimum_pv_version\": \"999.0.0\"",
                1,
            )),
        ),
        (
            "unsupported_schema_version",
            ScriptedClient::default().with_text(&VALID_MANIFEST.replacen(
                "\"schema_version\": 1",
                "\"schema_version\": 2",
                1,
            )),
        ),
    ];
    let results = cases
        .into_iter()
        .map(|(name, client)| {
            (
                name,
                cache
                    .refresh(AllowCached, MANIFEST_URL, &client)
                    .map(|refresh| refresh.source),
            )
        })
        .collect::<Vec<_>>();

    assert_debug_snapshot!(results);
    assert_eq!(state::fs::read_to_string(cache.path())?, VALID_MANIFEST);

    Ok(())
}

#[test]
fn artifact_downloader_caches_verified_artifacts_by_manifest_checksum() -> Result<()> {
    let tempdir = tempdir()?;
    let downloads_dir = tempdir.path().join("downloads");
    let downloader = ArtifactDownloader::new(&downloads_dir);
    let artifact = redis_artifact()?;
    let client = ScriptedClient::default()
        .with_bytes(ARTIFACT_BYTES)
        .with_bytes(ARTIFACT_BYTES);
    let progress = RecordingDownloadProgress::default();
    let downloaded = downloader.download_with_progress(&artifact, &client, &progress)?;
    assert!(!downloaded.is_from_cache());
    assert_debug_snapshot!(
        "artifact_downloader_reports_download_progress_events",
        progress.events()
    );

    let cached = downloader.download(&artifact, &client)?;
    assert_eq!(client.byte_request_count(), 1);
    assert!(cached.is_from_cache());
    assert_eq!(downloaded.path(), cached.path());
    assert_debug_snapshot!(cached.path().file_name());
    assert_eq!(
        read_dir_paths(&downloads_dir)?,
        vec![cached.path().to_path_buf()],
        "live verified snapshots must stay outside persistent downloads"
    );

    fs_err::write(cached.path(), b"old corrupt cache")?;
    let replacement = downloader.download(&artifact, &client)?;
    assert!(!replacement.is_from_cache());
    assert_eq!(client.byte_request_count(), 2);
    assert_eq!(replacement.path(), cached.path());
    assert_eq!(fs_err::read(cached.path())?, ARTIFACT_BYTES);

    Ok(())
}

#[test]
fn artifact_downloader_expires_only_old_resource_downloads() -> Result<()> {
    clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let downloads_dir = tempdir.path().join("downloads");
    let old = downloads_dir.join(format!("{}-old.tar.gz", "0".repeat(64)));
    let recent = downloads_dir.join(format!("{}-recent.tar.gz", "1".repeat(64)));
    let partial = downloads_dir.join(format!("{}-old.tar.gz.123.0.tmp", "2".repeat(64)));
    let unrelated = downloads_dir.join(format!("{}-unrelated.tar.gz", "A".repeat(64)));
    let manifest = downloads_dir.join("manifest.json");
    let rollback = downloads_dir.join("pv-helper-rollback-123-0.tmp");
    let now = clock::system_time();
    for (path, days_old) in [
        (&old, 8),
        (&recent, 6),
        (&partial, 8),
        (&unrelated, 8),
        (&manifest, 8),
        (&rollback, 8),
    ] {
        let file = state::fs::open_append_file(path)?;
        file.set_modified(now - Duration::from_secs(days_old * 24 * 60 * 60))?;
    }

    let artifact = redis_artifact()?;
    let client = ScriptedClient::default().with_bytes(ARTIFACT_BYTES);
    ArtifactDownloader::new(&downloads_dir).download(&artifact, &client)?;

    assert!(!old.exists());
    assert!(recent.exists());
    assert!(!partial.exists());
    assert!(unrelated.exists());
    assert!(manifest.exists());
    assert!(rollback.exists());

    Ok(())
}

#[test]
fn artifact_downloader_skips_expiry_in_a_symlinked_download_directory() -> Result<()> {
    clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let target = tempdir.path().join("target");
    let downloads_dir = tempdir.path().join("downloads");
    let artifact = redis_artifact()?;
    let client = ScriptedClient::default()
        .with_bytes(ARTIFACT_BYTES)
        .with_bytes(ARTIFACT_BYTES);
    let archive = ArtifactDownloader::new(&target).download(&artifact, &client)?;
    state::fs::open_append_file(archive.path())?
        .set_modified(clock::system_time() - Duration::from_secs(8 * 24 * 60 * 60))?;
    state::fs::symlink_file(&target, &downloads_dir)?;

    let cached = ArtifactDownloader::new(&downloads_dir).download(&artifact, &client)?;

    assert!(cached.is_from_cache());
    assert!(archive.path().exists());

    Ok(())
}

#[test]
fn ureq_client_distinguishes_destination_failures_from_http_errors() -> Result<()> {
    let client = UreqResourceHttpClient::default();
    serve_once("200 OK", |url| {
        assert_eq!(
            client.download(&url, &mut FailingWriter),
            Err(ResourcesError::DownloadWriteFailed {
                url,
                reason: "disk full".to_owned()
            })
        );
    })?;
    for manifest in [true, false] {
        serve_once("404 Not Found", |url| {
            let result = if manifest {
                client.get_text(&url).map(drop)
            } else {
                client.download(&url, &mut FailingWriter)
            };
            assert_eq!(
                result,
                Err(ResourcesError::HttpStatusFailed {
                    url,
                    status_code: 404
                })
            );
        })?;
    }
    Ok(())
}

#[test]
fn artifact_downloader_deletes_bad_downloads_and_reports_checksum_mismatch() -> Result<()> {
    let tempdir = tempdir()?;
    let downloads_dir = tempdir.path().join("downloads");
    let downloader = ArtifactDownloader::new(&downloads_dir);
    let artifact = redis_artifact()?;
    let client = ScriptedClient::default().with_bytes(b"tampered");
    assert_debug_snapshot!(downloader.download(&artifact, &client));
    assert_eq!(client.byte_request_count(), 1);
    assert!(read_dir_paths(&downloads_dir)?.is_empty());

    Ok(())
}

#[test]
fn artifact_downloader_retries_transient_failures_only() -> Result<()> {
    let clock = platform::clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let artifact = redis_artifact()?;
    let cases = [
        (
            "connection_reset",
            true,
            ResourcesError::HttpRequestFailed {
                url: artifact.url().to_string(),
                reason: "connection reset".to_string(),
            },
        ),
        (
            "status_500",
            true,
            ResourcesError::HttpStatusFailed {
                url: artifact.url().to_string(),
                status_code: 500,
            },
        ),
        (
            "status_404",
            false,
            ResourcesError::HttpStatusFailed {
                url: artifact.url().to_string(),
                status_code: 404,
            },
        ),
    ];

    let results = cases
        .into_iter()
        .map(|(name, retries, error)| {
            if retries {
                clock.advance_when_waiting_in_background(&DOWNLOAD_RETRY_BACKOFF);
            }
            let downloader = ArtifactDownloader::new(tempdir.path().join(name));
            let client = ScriptedClient::default()
                .with_download_error(error)
                .with_bytes(ARTIFACT_BYTES);
            let result = downloader.download(&artifact, &client).map(|downloaded| {
                (
                    downloaded.is_from_cache(),
                    downloaded.path().file_name().map(str::to_owned),
                )
            });

            (name, result)
        })
        .collect::<Vec<_>>();

    assert_debug_snapshot!(results);

    Ok(())
}

fn redis_artifact() -> Result<ManifestArtifact> {
    let manifest = ArtifactManifest::parse(VALID_MANIFEST)?;
    let resource = ResourceName::new("redis")?;
    let track = TrackName::new("7.2")?;
    let selected =
        manifest.select_latest(&resource, &track, TargetPlatform::new("darwin-arm64")?)?;

    Ok(selected.artifact.clone())
}

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
        Err(Error::other("disk full"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serve_once(status: &str, request: impl FnOnce(String)) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let url = format!("http://{}/artifact.tar.gz", listener.local_addr()?);
    std::thread::scope(|scope| {
        let server = scope.spawn(|| -> Result<()> {
            let (mut stream, _) = listener.accept()?;
            for line in BufReader::new(&stream).lines() {
                if line?.is_empty() {
                    break;
                }
            }
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata");
            stream.write_all(response.as_bytes())?;
            Ok(())
        });
        request(url);
        server.join().unwrap()
    })
}

const MANIFEST_URL: &str = "https://artifacts.example.test/manifest.json";
const ARTIFACT_BYTES: &[u8] = b"redis artifact fixture";

const VALID_MANIFEST: &str = r#"
{
  "schema_version": 1,
  "minimum_pv_version": "0.1.0",
  "resources": [
    {
      "name": "redis",
      "default_track": "7.2",
      "tracks": [
        {
          "name": "7.2",
          "artifacts": [
            {
              "artifact_version": "7.2.5-pv1",
              "upstream_version": "7.2.5",
              "pv_build_revision": "1",
              "platform": "darwin-arm64",
              "url": "https://artifacts.example.test/redis-7.2.5-pv1-darwin-arm64.tar.gz",
              "sha256": "87698b18df0047a6404165a79250f5728ecc25b65fed27077ed9dff23e1232a9",
              "size": 22,
              "published_at": "2026-05-26T14:30:00Z"
            }
          ]
        }
      ]
    }
  ]
}
"#;
