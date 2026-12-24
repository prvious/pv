//! Download and manifest fixtures shared by the resource, daemon and CLI suites.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Write};
use std::iter;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Context;
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use state::testing::initialized_home;
use state::{Database, PvPaths, fs};
use tar::{Builder, EntryType, Header};

use crate::{
    ManagedResourceCommands, PHP_EXTENSION_METADATA_PATH, ResourceHttpClient, ResourcesError,
    Result, TargetPlatform,
};

pub const MANIFEST_URL: &str = "https://artifacts.example.test/manifest.json";

/// A disposable PV home for tests that opt into installing real resources.
#[expect(
    clippy::disallowed_methods,
    reason = "real-artifact tests require an explicit opt-in and a manifest URL"
)]
pub fn real_artifact_home()
-> anyhow::Result<Option<(Utf8TempDir, PvPaths, ManagedResourceCommands)>> {
    if std::env::var("PV_E2E_REAL_ARTIFACTS").as_deref() != Ok("1") {
        return Ok(None);
    }
    let url = std::env::var("PV_E2E_ARTIFACT_MANIFEST_URL")
        .context("PV_E2E_ARTIFACT_MANIFEST_URL is required")?;
    let (directory, paths) = initialized_home()?;
    let commands = ManagedResourceCommands::new(paths.clone(), url, TargetPlatform::current()?);
    Ok(Some((directory, paths, commands)))
}

/// Opt into a disposable home with an unpacked build at
/// `$PV_E2E_MYSQL_ARTIFACTS/<track>/bin/mysqld`, without a manifest download.
#[expect(
    clippy::disallowed_methods,
    reason = "real-artifact tests require an explicit opt-in"
)]
pub fn local_mysql_home(
    track: &str,
) -> anyhow::Result<Option<(Utf8TempDir, PvPaths, Utf8PathBuf)>> {
    let Ok(builds) = std::env::var("PV_E2E_MYSQL_ARTIFACTS") else {
        return Ok(None);
    };
    let artifact = state::fs::canonicalize(&Utf8PathBuf::from(builds).join(track))?;
    let (tempdir, paths) = initialized_home()?;
    Database::open(&paths)?
        .record_managed_resource_track_installed("mysql", track, "local", &artifact)?;
    Ok(Some((tempdir, paths, artifact)))
}

/// Expected package layout, independent of the production adapters.
pub fn fixture_executable(resource: &str) -> Utf8PathBuf {
    match resource {
        "mysql" => "bin/mysqld".into(),
        "redis" => "bin/redis-server".into(),
        "composer" => "composer.phar".into(),
        name => Utf8Path::new("bin").join(name),
    }
}

/// Files expected alongside the Postgres and initdb executables, in validation order.
/// Keep the fixture independent of the runtime adapter's platform mapping.
pub fn postgres_support_files(target: TargetPlatform) -> impl Iterator<Item = &'static str> {
    let libraries = match target {
        TargetPlatform::DarwinArm64 | TargetPlatform::DarwinAmd64 => [
            "lib/libcrypto.3.dylib",
            "lib/libssl.3.dylib",
            "lib/postgresql/pg_trgm.dylib",
            "lib/postgresql/pgcrypto.dylib",
            "lib/postgresql/sslinfo.dylib",
        ],
        TargetPlatform::LinuxAmd64 | TargetPlatform::LinuxArm64 => [
            "lib/libcrypto.so.3",
            "lib/libssl.so.3",
            "lib/postgresql/pg_trgm.so",
            "lib/postgresql/pgcrypto.so",
            "lib/postgresql/sslinfo.so",
        ],
    };
    iter::once("share/postgres.bki").chain(libraries).chain([
        "share/extension/pg_trgm.control",
        "share/extension/pgcrypto.control",
        "share/extension/sslinfo.control",
    ])
}

/// Write PHP modules in artifact order, which can differ from the project's request.
pub fn write_php_extensions(
    artifact: &Utf8Path,
    directory: &str,
    names: &[&str],
) -> state::Result<()> {
    let mut modules = Vec::new();
    for &name in names {
        let path = format!("{directory}/{name}.so");
        fs::write_sensitive_file(&artifact.join(&path), "")?;
        let load_kind = if name == "xdebug" {
            "zend_extension"
        } else {
            "extension"
        };
        modules.push(json!({"name": name, "load_kind": load_kind, "path": path}));
    }
    fs::write_sensitive_file(
        &artifact.join(PHP_EXTENSION_METADATA_PATH),
        &Value::Array(modules).to_string(),
    )
}

/// Contents shared by the installer and release validator fixtures.
pub enum TarEntry<'a> {
    File(&'a str, u32, &'a [u8]),
    UncheckedPath(&'a str, u32, &'a [u8]),
    Directory(&'a str),
    Link(EntryType, &'a str, &'a str),
    Fifo(&'a str),
}

pub fn archive_bytes<'a>(entries: impl IntoIterator<Item = TarEntry<'a>>) -> io::Result<Vec<u8>> {
    let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for entry in entries {
        let mut header = Header::new_gnu();
        header.set_size(0);
        match entry {
            TarEntry::File(name, mode, bytes) => {
                header.set_mode(mode);
                header.set_size(bytes.len() as u64);
                tar.append_data(&mut header, name, bytes)?;
            }
            TarEntry::UncheckedPath(name, mode, bytes) => {
                // append_data would reject or normalize the path before PV sees it.
                header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
                header.set_mode(mode);
                header.set_size(bytes.len() as u64);
                header.set_cksum();
                tar.append(&header, bytes)?;
            }
            TarEntry::Link(kind, name, target) => {
                header.set_entry_type(kind);
                tar.append_link(&mut header, name, target)?;
            }
            TarEntry::Directory(name) => {
                header.set_entry_type(EntryType::Directory);
                header.set_mode(0o755);
                tar.append_data(&mut header, name, io::empty())?;
            }
            TarEntry::Fifo(name) => {
                header.set_entry_type(EntryType::Fifo);
                tar.append_data(&mut header, name, io::empty())?;
            }
        }
    }
    tar.into_inner()?.finish()
}

/// Clones observe the same requests and consume the same queue.
#[derive(Clone, Debug, Default)]
pub struct ScriptedClient(Arc<Mutex<Responses>>);

#[derive(Debug, Default)]
struct Responses {
    texts: VecDeque<Result<String>>,
    downloads: VecDeque<Download>,
    repository: Option<Repository>,
    text_requests: Vec<String>,
    byte_requests: usize,
}

#[derive(Debug)]
struct Repository {
    manifest: String,
    archives: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug)]
enum Download {
    Bytes(Vec<u8>),
    Error(ResourcesError),
    Status(u16),
}

impl ScriptedClient {
    /// Serve a repeatable manifest and archives by URL after any queued responses.
    pub fn serving(
        manifest: String,
        archives: impl IntoIterator<Item = (String, Vec<u8>)>,
    ) -> Self {
        let client = Self::default();
        client.responses().repository = Some(Repository {
            manifest,
            archives: archives.into_iter().collect(),
        });
        client
    }

    fn responses(&self) -> MutexGuard<'_, Responses> {
        self.0.lock().expect("scripted HTTP client lock poisoned")
    }

    pub fn queue_text(&self, response: Result<String>) {
        self.responses().texts.push_back(response);
    }

    pub fn with_text(self, text: &str) -> Self {
        self.queue_text(Ok(text.to_owned()));
        self
    }

    pub fn with_text_error(self, error: ResourcesError) -> Self {
        self.queue_text(Err(error));
        self
    }

    pub fn with_bytes(self, bytes: &[u8]) -> Self {
        self.responses()
            .downloads
            .push_back(Download::Bytes(bytes.to_vec()));
        self
    }

    pub fn with_download_error(self, error: ResourcesError) -> Self {
        self.responses().downloads.push_back(Download::Error(error));
        self
    }

    pub fn with_download_status(self, status: u16) -> Self {
        self.responses()
            .downloads
            .push_back(Download::Status(status));
        self
    }

    pub fn text_requests(&self) -> Vec<String> {
        self.responses().text_requests.clone()
    }

    pub fn text_request_count(&self) -> usize {
        self.responses().text_requests.len()
    }

    pub fn byte_request_count(&self) -> usize {
        self.responses().byte_requests
    }
}

/// Inspect each request before the scripted response is consumed.
pub struct ObservedClient<F> {
    pub client: ScriptedClient,
    pub before: F,
}

pub enum Request<'a> {
    Text,
    Download(&'a str),
}

impl<F: Fn(Request<'_>)> ResourceHttpClient for ObservedClient<F> {
    fn get_text(&self, url: &str) -> Result<String> {
        (self.before)(Request::Text);
        self.client.get_text(url)
    }
    fn download(&self, url: &str, writer: &mut dyn Write) -> Result<()> {
        (self.before)(Request::Download(url));
        self.client.download(url, writer)
    }
}

impl ResourceHttpClient for ScriptedClient {
    fn get_text(&self, url: &str) -> Result<String> {
        let mut responses = self.responses();
        responses.text_requests.push(url.to_owned());
        if let Some(reply) = responses.texts.pop_front() {
            return reply;
        }
        responses
            .repository
            .as_ref()
            .map(|repo| repo.manifest.clone())
            .ok_or_else(|| ResourcesError::HttpRequestFailed {
                url: url.to_owned(),
                reason: "no scripted text response".to_owned(),
            })
    }

    fn download(&self, url: &str, writer: &mut dyn Write) -> Result<()> {
        let bytes = {
            let mut responses = self.responses();
            responses.byte_requests += 1;
            match responses.downloads.pop_front() {
                Some(Download::Bytes(bytes)) => bytes,
                Some(Download::Error(error)) => return Err(error),
                Some(Download::Status(status_code)) => {
                    return Err(ResourcesError::HttpStatusFailed {
                        url: url.to_owned(),
                        status_code,
                    });
                }
                None => {
                    let repo = responses.repository.as_ref().ok_or_else(|| {
                        ResourcesError::HttpRequestFailed {
                            url: url.to_owned(),
                            reason: "no scripted byte response".to_owned(),
                        }
                    })?;
                    repo.archives.get(url).cloned().ok_or_else(|| {
                        ResourcesError::HttpRequestFailed {
                            url: url.to_owned(),
                            reason: "missing scripted archive".to_owned(),
                        }
                    })?
                }
            }
        };
        writer
            .write_all(&bytes)
            .map_err(|source| ResourcesError::DownloadWriteFailed {
                url: url.to_owned(),
                reason: source.to_string(),
            })
    }
}

/// A manifest entry for an existing release or a downloadable archive. Tests can
/// edit the JSON directly to exercise malformed and newer manifest fields.
#[derive(Clone, Debug)]
pub struct FixtureArtifact {
    pub resource_name: String,
    pub version: String,
    pub entry: Value,
    pub bytes: Vec<u8>,
}

impl FixtureArtifact {
    pub fn new(resource: &str, version: &str, platform: &str) -> Self {
        Self {
            resource_name: resource.to_owned(),
            version: version.to_owned(),
            bytes: Vec::new(),
            entry: json!({
                "artifact_version": version,
                "upstream_version": version.trim_end_matches("-pv1"),
                "pv_build_revision": "1",
                "platform": platform,
                "url": format!("https://artifacts.example.test/{resource}-{version}-{platform}.tar.gz"),
                "sha256": "0".repeat(64),
                "size": 0,
                "published_at": published_at_for(version),
            }),
        }
    }

    pub fn with_archive(mut self, bytes: Vec<u8>) -> Self {
        self.entry["sha256"] = format!("{:x}", Sha256::digest(&bytes)).into();
        self.entry["size"] = bytes.len().into();
        self.bytes = bytes;
        self
    }

    pub fn revoked(mut self, reason: &str) -> Self {
        self.entry["revoked"] = true.into();
        self.entry["revocation_reason"] = reason.into();
        self
    }
}

pub fn manifest_with_resources(resources: &[Value]) -> String {
    manifest_document(resources).to_string()
}

pub fn manifest_document(resources: &[Value]) -> Value {
    json!({
        "schema_version": 1,
        "channel": "stable",
        "minimum_pv_version": "0.1.0",
        "resources": resources,
    })
}

pub fn single_track(name: &str, track: &str, artifacts: &[&FixtureArtifact]) -> Value {
    manifest_resource(name, track, vec![manifest_track(track, artifacts)])
}

pub fn manifest_resource(name: &str, default_track: &str, tracks: Vec<Value>) -> Value {
    json!({"name": name, "default_track": default_track, "tracks": tracks})
}

pub fn manifest_track(name: &str, artifacts: &[&FixtureArtifact]) -> Value {
    let entries = artifacts
        .iter()
        .map(|artifact| &artifact.entry)
        .collect::<Vec<_>>();
    json!({"name": name, "artifacts": entries})
}

pub fn seed_publication_time(path: &Utf8Path, published_at: &str) -> anyhow::Result<()> {
    pv_fs::write_creating_parents(&path.join(crate::install::PUBLICATION_TIME), published_at)?;
    Ok(())
}

pub fn published_at_for(version: &str) -> &'static str {
    match version {
        "1.0.0-pv1" => "2026-05-25T16:30:00Z",
        "1.0.1-pv1" => "2026-05-26T16:00:00Z",
        "2.8.0-pv1" => "2026-05-26T16:30:00Z",
        "2.8.1-pv1" => "2026-05-27T16:30:00Z",
        "2.11.4-pv1" => "2026-05-26T17:30:00Z",
        "2.11.5-pv1" => "2026-05-27T17:30:00Z",
        "8.3.22-pv1" => "2026-05-25T12:30:00Z",
        "8.3.23-pv1" => "2026-05-26T12:30:00Z",
        "8.3.24-pv1" => "2026-05-27T12:30:00Z",
        "8.4.7-pv1" => "2026-05-25T13:30:00Z",
        "8.4.8-pv1" => "2026-05-26T13:30:00Z",
        "8.4.9-pv1" => "2026-05-27T13:30:00Z",
        "7.2.5-pv1" => "2026-05-26T14:30:00Z",
        "7.2.6-pv1" => "2026-05-27T14:30:00Z",
        "7.2.7-pv1" => "2026-05-28T14:30:00Z",
        "8.0.1-pv1" => "2026-05-26T15:30:00Z",
        "8.0.2-pv1" => "2026-05-27T15:30:00Z",
        "8.5.0-pv1" => "2026-05-26T13:30:00Z",
        _ => "2026-05-28T14:30:00Z",
    }
}
