use std::io::{BufRead, BufReader, Error, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use camino_tempfile::tempdir;
use insta::{Settings, assert_debug_snapshot, assert_snapshot};
use platform::clock;
use resources::testing::{
    FixtureArtifact, MANIFEST_URL, ObservedClient, Request, manifest_document, single_track,
};
use resources::{
    ArtifactDownloader, ArtifactManifest, ArtifactManifestCache, ArtifactManifestSource,
    DOWNLOAD_RETRY_BACKOFF, DownloadProgress, DownloadProgressEvent, ManifestArtifact,
    ManifestPolicy::{AllowCached, LatestOnly},
    NoDownloadProgress, ResourceHttpClient, ResourceName, ResourcesError, TargetPlatform,
    TrackName, UreqResourceHttpClient,
};
use serde_json::Value;
use state::fs::read_dir_paths;

use crate::download::{OnWaiting, ScriptedClient};

#[test]
fn manifest_cache_fetches_latest_and_falls_back_to_cached_manifest() -> Result<()> {
    let tempdir = tempdir()?;
    let cache = ArtifactManifestCache::new(tempdir.path().join("downloads"));
    let client = ScriptedClient::default().with_text(&redis_manifest().to_string());
    let invalid_url = "http://artifacts.example.test/manifest.json";
    let without_cache = cache.refresh(AllowCached, invalid_url, &client);
    let manifest = cache.refresh(AllowCached, MANIFEST_URL, &client)?;
    assert_eq!(manifest.source, ArtifactManifestSource::Latest);
    let with_cache = cache.refresh(AllowCached, invalid_url, &client);
    assert_eq!(client.text_requests(), [MANIFEST_URL]);
    assert_debug_snapshot!(
        "manifest_cache_rejects_invalid_manifest_url_with_or_without_cached_manifest",
        [without_cache, with_cache]
    );

    let offline = ResourcesError::HttpRequestFailed {
        url: MANIFEST_URL.to_owned(),
        reason: "offline".to_owned(),
    };
    client.queue_text(Err(offline.clone()));
    client.queue_text(Err(offline.clone()));
    assert_eq!(
        cache
            .refresh(LatestOnly, MANIFEST_URL, &client)
            .unwrap_err(),
        offline
    );
    let cached = cache.refresh(AllowCached, MANIFEST_URL, &client)?;

    let reason = offline.to_string();
    assert_eq!(cached.source, ArtifactManifestSource::Cached { reason });
    assert_eq!(
        format!("{:?}", cached.manifest),
        format!("{:?}", manifest.manifest)
    );

    Ok(())
}

#[test]
fn manifest_cache_falls_back_only_when_latest_manifest_is_unavailable_or_unreadable() -> Result<()>
{
    let tempdir = tempdir()?;
    let cache = ArtifactManifestCache::new(tempdir.path().join("downloads"));
    let manifest = redis_manifest();
    let original = manifest.to_string();
    let client = ScriptedClient::default().with_text(&original);
    cache.refresh(AllowCached, MANIFEST_URL, &client)?;

    let status = |status_code| {
        Err(ResourcesError::HttpStatusFailed {
            url: MANIFEST_URL.to_owned(),
            status_code,
        })
    };
    let mut newer = manifest.clone();
    newer["minimum_pv_version"] = "999.0.0".into();
    let mut unsupported = manifest;
    unsupported["schema_version"] = 2.into();
    let cases = [
        ("status_403", status(403)),
        ("status_404", status(404)),
        ("status_500", status(500)),
        ("invalid_payload", Ok("{".to_owned())),
        ("newer_minimum_pv_version", Ok(newer.to_string())),
        ("unsupported_schema_version", Ok(unsupported.to_string())),
    ];
    let results = cases
        .into_iter()
        .map(|(name, response)| {
            client.queue_text(response.clone());
            client.queue_text(response);
            assert!(
                cache.refresh(LatestOnly, MANIFEST_URL, &client).is_err(),
                "{name}"
            );
            (
                name,
                cache
                    .refresh(AllowCached, MANIFEST_URL, &client)
                    .map(|refresh| refresh.source),
            )
        })
        .collect::<Vec<_>>();

    let mut settings = Settings::clone_current();
    settings.add_filter(
        concat!(r#"current_pv_version: ""#, env!("CARGO_PKG_VERSION"), '"'),
        r#"current_pv_version: "<current-pv-version>""#,
    );
    settings.bind(|| assert_debug_snapshot!(results));
    assert_eq!(state::fs::read_to_string(cache.path())?, original);

    Ok(())
}

#[test]
fn artifact_downloader_caches_verified_artifacts_by_manifest_checksum() -> Result<()> {
    let tempdir = tempdir()?;
    let downloads_dir = tempdir.path().join("downloads");
    let downloader = ArtifactDownloader::new(&downloads_dir);
    let mut document = redis_manifest();
    document["resources"][0]["tracks"][0]["artifacts"][0]["url"] =
        "https://artifacts.example.test/redis.tar.gz?mirror=/other#download".into();
    let manifest = ArtifactManifest::parse(&document.to_string())?;
    let artifact = manifest.artifacts().next().unwrap();
    let client = ScriptedClient::default()
        .with_bytes(ARTIFACT_BYTES)
        .with_bytes(ARTIFACT_BYTES);
    let downloaded = downloader.download(artifact, &client, &NoDownloadProgress)?;
    assert_eq!(client.byte_request_count(), 1);
    assert_eq!(
        downloaded.path(),
        downloads_dir.join(format!("{}-redis.tar.gz", artifact.sha256().as_str()))
    );

    let cached = downloader.download(artifact, &client, &NoDownloadProgress)?;
    assert_eq!(client.byte_request_count(), 1);
    assert_eq!(downloaded.path(), cached.path());
    assert_eq!(
        read_dir_paths(&downloads_dir)?,
        vec![cached.path().to_path_buf()],
        "live verified snapshots must stay outside persistent downloads"
    );

    fs_err::write(cached.path(), b"old corrupt cache")?;
    let replacement = downloader.download(artifact, &client, &NoDownloadProgress)?;
    assert_eq!(client.byte_request_count(), 2);
    assert_eq!(replacement.path(), cached.path());
    assert_eq!(fs_err::read(cached.path())?, ARTIFACT_BYTES);

    Ok(())
}

#[test]
fn downloads_of_one_archive_at_the_same_time_share_a_transfer() -> Result<()> {
    let tempdir = tempdir()?;
    let downloads_dir = tempdir.path().join("downloads");
    let downloader = ArtifactDownloader::new(&downloads_dir);
    let artifact = redis_artifact()?;
    let (started, wait_for_start) = mpsc::channel();
    let (finish, wait_for_finish) = mpsc::channel();
    let wait_for_finish = Mutex::new(wait_for_finish);
    let slow = ObservedClient {
        client: ScriptedClient::default().with_bytes(ARTIFACT_BYTES),
        before: |_: Request<'_>| {
            started.send(()).unwrap();
            // Closed when the second download returns without waiting for this one.
            let _finished = wait_for_finish.lock().unwrap().recv();
        },
    };
    let unused = ScriptedClient::default();

    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| downloader.download(&artifact, &slow, &NoDownloadProgress));
        wait_for_start.recv().unwrap();
        let progress = OnWaiting(|| finish.send(()).unwrap());
        let second = downloader.download(&artifact, &unused, &progress);
        drop(finish);
        (first.join().unwrap(), second)
    });

    let (first, second) = (first?, second?);
    assert_eq!(unused.byte_request_count(), 0);
    assert_eq!(first.path(), second.path());
    assert_eq!(fs_err::read(second.path())?, ARTIFACT_BYTES);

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
    let with_query = downloads_dir.join(format!("{}-old.tar.gz?download", "3".repeat(64)));
    let manifest = downloads_dir.join("manifest.json");
    let rollback = downloads_dir.join("pv-helper-rollback-123-0.tmp");
    let now = clock::system_time();
    for (path, hours_old) in [
        (&old, 25),
        (&recent, 23),
        (&partial, 25),
        (&unrelated, 25),
        (&with_query, 25),
        (&manifest, 25),
        (&rollback, 25),
    ] {
        let file = state::fs::open_private_append_file(path)?;
        file.set_modified(now - Duration::from_secs(hours_old * 60 * 60))?;
    }

    let artifact = redis_artifact()?;
    let client = ScriptedClient::default().with_bytes(ARTIFACT_BYTES);
    ArtifactDownloader::new(&downloads_dir).download(&artifact, &client, &NoDownloadProgress)?;

    assert!(!old.exists());
    assert!(recent.exists());
    assert!(!partial.exists());
    assert!(unrelated.exists());
    assert!(with_query.exists());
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
    let archive =
        ArtifactDownloader::new(&target).download(&artifact, &client, &NoDownloadProgress)?;
    state::fs::open_private_append_file(archive.path())?
        .set_modified(clock::system_time() - Duration::from_secs(8 * 24 * 60 * 60))?;
    state::fs::symlink_file(&target, &downloads_dir)?;

    let cached = ArtifactDownloader::new(&downloads_dir).download(
        &artifact,
        &client,
        &NoDownloadProgress,
    )?;

    assert_eq!(client.byte_request_count(), 1);
    assert_eq!(fs_err::read(cached.path())?, ARTIFACT_BYTES);
    assert!(archive.path().exists());

    Ok(())
}

#[test]
fn ureq_client_distinguishes_destination_failures_from_http_errors() -> Result<()> {
    let client = UreqResourceHttpClient::default();
    serve(&[reply("200 OK", 4, b"data")], |url| {
        assert_eq!(
            client.download(&url, 0, &mut FailingWriter),
            Err(ResourcesError::DownloadWriteFailed {
                url,
                reason: "disk full".to_owned()
            })
        );
    })?;
    for manifest in [true, false] {
        serve(&[reply("404 Not Found", 4, b"data")], |url| {
            let result = if manifest {
                client.get_text(&url).map(drop)
            } else {
                client.download(&url, 0, &mut FailingWriter)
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
    assert_debug_snapshot!(downloader.download(&artifact, &client, &NoDownloadProgress));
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
            let result = downloader
                .download(&artifact, &client, &NoDownloadProgress)
                .map(|downloaded| downloaded.path().file_name().map(str::to_owned));
            assert_eq!(
                client.byte_request_count(),
                if retries { 2 } else { 1 },
                "{name}"
            );
            (name, result)
        })
        .collect::<Vec<_>>();

    assert_debug_snapshot!(results);

    Ok(())
}

#[test]
fn artifact_downloader_resumes_interrupted_downloads() -> Result<()> {
    let fake_clock = clock::install_fake_for_test();
    let tempdir = tempdir()?;
    let artifact = redis_artifact()?;
    let size = ARTIFACT_BYTES.len();
    // The server closes the connection after each reply, so one shorter than promised is a drop.
    let whole = || reply("200 OK", size, ARTIFACT_BYTES);
    let first = |end| reply("200 OK", size, &ARTIFACT_BYTES[..end]);
    let rest_as = |range: &str, body: &[u8], promised| {
        let status = format!("206 Partial Content\r\nContent-Range: bytes {range}/{size}");
        reply(&status, promised, body)
    };
    let part = |start, end| {
        let range = format!("{start}-{}", size - 1);
        rest_as(&range, &ARTIFACT_BYTES[start..end], size - start)
    };
    let tampered = || rest_as("10-21", b"not the rest", 12);
    let nothing = Vec::new;
    let cases = [
        ("one drop", vec![first(10), part(10, size)]),
        ("two drops", vec![first(10), part(10, 15), part(15, size)]),
        (
            "server caps the range",
            vec![
                first(10),
                rest_as("10-14", &ARTIFACT_BYTES[10..15], 5),
                part(15, size),
            ],
        ),
        (
            "two drops, the second before any data",
            vec![first(10), nothing(), part(10, size)],
        ),
        ("no data at all", vec![nothing(), nothing()]),
        (
            "no data after a drop",
            vec![first(10), nothing(), nothing()],
        ),
        (
            "endless drops",
            vec![first(1), part(1, 2), part(2, 3), part(3, 4), part(4, 5)],
        ),
        ("range ignored", vec![first(10), whole()]),
        (
            "wrong Content-Range",
            vec![first(10), rest_as("0-21", ARTIFACT_BYTES, size), whole()],
        ),
        (
            "range refused",
            vec![
                first(10),
                reply("416 Range Not Satisfiable", 0, b""),
                whole(),
            ],
        ),
        ("wrong rest", vec![first(10), tampered(), whole()]),
        (
            "gone after a drop",
            vec![first(10), reply("404 Not Found", 0, b""), whole()],
        ),
        (
            "refuses the last range",
            vec![
                first(1),
                part(1, 2),
                part(2, 3),
                part(3, 4),
                reply("416 Range Not Satisfiable", 0, b""),
                whole(),
            ],
        ),
    ];

    let mut rows = Vec::new();
    for (name, replies) in cases {
        let downloads_dir = tempdir.path().join(name);
        let progress = ProgressEvents::default();
        let started_at = clock::now();
        let (ranges, result) = thread::scope(|scope| {
            let download = scope.spawn(|| {
                serve(&replies, |url| {
                    let client = TestServerClient {
                        url,
                        client: UreqResourceHttpClient::new(),
                    };
                    ArtifactDownloader::new(&downloads_dir).download(&artifact, &client, &progress)
                })
            });
            // Skip every backoff, so one too many fails the test instead of hanging it.
            while !download.is_finished() {
                let now = clock::now();
                if fake_clock.is_waiting(&DOWNLOAD_RETRY_BACKOFF) {
                    fake_clock.advance_when_waiting_in_background(&DOWNLOAD_RETRY_BACKOFF);
                    while clock::now() == now {
                        clock::poll_blocking(Duration::from_millis(1));
                    }
                }
                clock::poll_blocking(Duration::from_millis(1));
            }
            download.join().unwrap()
        })?;
        let waited = clock::elapsed(started_at);
        let outcome = match result {
            Ok(download) => {
                assert_eq!(fs_err::read(download.path())?, ARTIFACT_BYTES, "{name}");
                "verified"
            }
            Err(error) => {
                assert!(read_dir_paths(&downloads_dir)?.is_empty(), "{name}");
                match error {
                    ResourcesError::HttpRequestFailed { .. } => "connection failed",
                    ResourcesError::ArtifactChecksumMismatch { .. } => "checksum mismatch",
                    ResourcesError::HttpStatusFailed {
                        status_code: 404, ..
                    } => "not found",
                    ResourcesError::HttpStatusFailed {
                        status_code: 416, ..
                    } => "range refused",
                    error => return Err(error.into()),
                }
            }
        };
        rows.push(format!(
            "{name}: {outcome} after waiting {waited:?}\n  asked for {}\n  reported {:?}",
            ranges.join(", "),
            progress.0.into_inner().unwrap()
        ));
    }

    assert_snapshot!(rows.join("\n"));

    Ok(())
}

fn redis_manifest() -> Value {
    let redis = FixtureArtifact::new("redis", "7.2.5-pv1", "darwin-arm64")
        .with_archive(ARTIFACT_BYTES.to_vec());
    manifest_document(&[single_track("redis", "7.2", &[&redis])])
}

fn redis_artifact() -> Result<ManifestArtifact> {
    let manifest = ArtifactManifest::parse(&redis_manifest().to_string())?;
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

#[derive(Default)]
struct ProgressEvents(Mutex<Vec<DownloadProgressEvent>>);

impl DownloadProgress for ProgressEvents {
    fn report(&self, _artifact: &ManifestArtifact, event: DownloadProgressEvent) {
        self.0.lock().unwrap().push(event);
    }
}

/// PV's client, pointed at a local server because a manifest accepts only HTTPS URLs.
struct TestServerClient {
    url: String,
    client: UreqResourceHttpClient,
}

impl ResourceHttpClient for TestServerClient {
    fn get_text(&self, _url: &str) -> resources::Result<String> {
        self.client.get_text(&self.url)
    }

    fn download(&self, _url: &str, offset: u64, writer: &mut dyn Write) -> resources::Result<()> {
        self.client.download(&self.url, offset, writer)
    }
}

fn reply(status: &str, promised: usize, body: &[u8]) -> Vec<u8> {
    let head =
        format!("HTTP/1.1 {status}\r\nContent-Length: {promised}\r\nConnection: close\r\n\r\n");
    [head.as_bytes(), body].concat()
}

/// Gives each request the next reply, or none after the last, and returns the range each asked for.
fn serve<T>(replies: &[Vec<u8>], request: impl FnOnce(String) -> T) -> Result<(Vec<String>, T)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let address = listener.local_addr()?;
    thread::scope(|scope| {
        let server = scope.spawn(move || -> Result<Vec<String>> {
            let mut replies = replies.iter();
            let mut ranges = Vec::new();
            loop {
                let (mut stream, _) = listener.accept()?;
                stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                let mut lines = BufReader::new(&stream).lines();
                if lines.next().transpose()?.is_none() {
                    return Ok(ranges);
                }
                let mut range = "everything".to_owned();
                for line in lines {
                    let line = line?.to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("range: ") {
                        range = value.to_owned();
                    }
                }
                ranges.push(range);
                if let Some(reply) = replies.next() {
                    stream.write_all(reply)?;
                }
            }
        });
        let stop = StopServer(address);
        let result = request(format!("http://{address}/artifact.tar.gz"));
        drop(stop);
        Ok((server.join().unwrap()?, result))
    })
}

/// Ends the server with a connection that asks for nothing, even when the client panics.
struct StopServer(SocketAddr);

impl Drop for StopServer {
    fn drop(&mut self) {
        drop(TcpStream::connect(self.0));
    }
}

const ARTIFACT_BYTES: &[u8] = b"redis artifact fixture";
