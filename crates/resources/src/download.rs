use std::collections::BTreeMap;
use std::fs::TryLockError;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use platform::clock::{self, Limit};
use sha2::{Digest, Sha256};

use crate::fs::write_atomically_with;
use crate::http::ResourceHttpClient;
use crate::{ManifestArtifact, ResourcesError, Result};

/// An attempt that receives nothing new uses up the one retry, so a dead host fails after two.
const MAX_EMPTY_DOWNLOAD_ATTEMPTS: usize = 2;
/// Attempts that do receive data are free up to this total.
const MAX_DOWNLOAD_ATTEMPTS: usize = 5;
const DOWNLOAD_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a download waits after a transient failure before its next attempt.
pub const DOWNLOAD_RETRY_BACKOFF: Limit =
    Limit::new("download retry backoff", Duration::from_millis(300));
const MAX_PARALLEL_ARTIFACT_DOWNLOADS: usize = 4;

#[derive(Debug)]
pub struct ArtifactDownload {
    path: Utf8PathBuf,
    verified_file: VerifiedArtifactFile,
}

#[derive(Debug)]
struct VerifiedArtifactFile {
    path: Utf8PathBuf,
    _directory: Utf8TempDir,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactDownloader {
    downloads_dir: Utf8PathBuf,
}

#[derive(Clone, Copy, Debug)]
pub enum DownloadProgressEvent {
    Started,
    Advanced(u64),
    Finished(u64),
}

impl DownloadProgressEvent {
    pub fn downloaded_bytes(self) -> u64 {
        match self {
            Self::Started => 0,
            Self::Advanced(bytes) | Self::Finished(bytes) => bytes,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ResourceOperation<'artifact> {
    Manifest,
    Download(&'artifact ManifestArtifact),
    Install(&'artifact ManifestArtifact),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceOperationOutcome<'reason> {
    Succeeded,
    Failed,
    Fallback { reason: &'reason str },
}

#[derive(Clone, Copy, Debug)]
pub struct ResourceOperationEvent<'a> {
    pub operation: ResourceOperation<'a>,
    pub elapsed: Duration,
    pub outcome: ResourceOperationOutcome<'a>,
}

impl<'a> ResourceOperation<'a> {
    /// Start timing after notifying the observer. The returned callback closes this operation.
    pub(crate) fn start(
        self,
        progress: &'a (impl DownloadProgress + ?Sized),
    ) -> impl FnOnce(ResourceOperationOutcome<'_>) + 'a {
        progress.operation_started(self);
        let start = clock::now();
        move |outcome| {
            progress.operation_finished(ResourceOperationEvent {
                operation: self,
                elapsed: clock::elapsed(start),
                outcome,
            });
        }
    }
}

pub trait DownloadProgress {
    /// Receives synchronous download updates on the calling thread.
    ///
    /// Cache hits emit no [`DownloadProgressEvent`] through this callback. A download that resumes
    /// keeps counting where it stopped. One that starts over emits a new
    /// [`DownloadProgressEvent::Started`] event.
    fn report(&self, artifact: &ManifestArtifact, event: DownloadProgressEvent);

    /// Receives a synchronous event immediately before each overall manifest, download, or install
    /// operation.
    fn operation_started(&self, _operation: ResourceOperation<'_>) {}

    /// Receives one synchronous completion event for each started operation, including cache hits
    /// and after all download retries.
    fn operation_finished(&self, _event: ResourceOperationEvent<'_>) {}

    /// Reports metadata the manifest reader could not interpret.
    fn manifest_warning(&self, _warning: &str) {}

    /// Reports that this operation continues only after other PV work.
    fn waiting(&self, _reason: &str) {}
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NoDownloadProgress;

impl DownloadProgress for NoDownloadProgress {
    fn report(&self, _artifact: &ManifestArtifact, _event: DownloadProgressEvent) {}
}

impl ArtifactDownloader {
    pub fn new(downloads_dir: impl Into<Utf8PathBuf>) -> Self {
        Self {
            downloads_dir: downloads_dir.into(),
        }
    }

    pub fn download(
        &self,
        artifact: &ManifestArtifact,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &(impl DownloadProgress + ?Sized),
    ) -> Result<ArtifactDownload> {
        self.remove_stale_downloads();
        self.download_artifact(artifact, client, progress)
    }

    fn download_artifact(
        &self,
        artifact: &ManifestArtifact,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &(impl DownloadProgress + ?Sized),
    ) -> Result<ArtifactDownload> {
        let finish = ResourceOperation::Download(artifact).start(progress);
        let result = (|| {
            let path = self.cache_path(artifact)?;
            // A command and a daemon job can need the same archive at once. The second one waits
            // here and finds it in the cache. Each download has its own partial file, so if this
            // lock fails, the archive is only transferred twice.
            let lock_path = Utf8PathBuf::from(format!("{path}.lock"));
            let lock = state::fs::open_private_append_file(&lock_path).ok();
            if let Some(lock) = &lock
                && let Err(TryLockError::WouldBlock) = lock.try_lock()
            {
                progress.waiting("Waiting for another download of the same file.");
                let _unlocked = lock.lock();
            }
            let result = self.cached_or_downloaded(artifact, path, client, progress);
            let _cleanup = pv_fs::remove_file_if_exists(&lock_path);
            result
        })();
        finish(ResourceOperationOutcome::from_succeeded(result.is_ok()));
        result
    }

    fn cached_or_downloaded(
        &self,
        artifact: &ManifestArtifact,
        path: Utf8PathBuf,
        client: &(impl ResourceHttpClient + ?Sized),
        progress: &(impl DownloadProgress + ?Sized),
    ) -> Result<ArtifactDownload> {
        if let Some(cached) = self.cached_download(artifact, &path)? {
            return Ok(cached);
        }

        let verified_file = VerifiedArtifactFile::new_for(&path)?;
        write_download(artifact, client, &verified_file.path, progress)?;
        copy_file_atomically(&verified_file.path, &path)?;

        Ok(ArtifactDownload {
            path,
            verified_file,
        })
    }

    pub(crate) fn download_many_with_progress<'a>(
        &self,
        artifacts: impl Iterator<Item = &'a ManifestArtifact>,
        client: &(impl ResourceHttpClient + Sync + ?Sized),
        progress: &(impl DownloadProgress + Sync + ?Sized),
    ) -> BTreeMap<ArtifactDownloadKey<'a>, Result<ArtifactDownload>> {
        let mut unique = BTreeMap::new();
        for artifact in artifacts {
            unique.entry(artifact.download_key()).or_insert(artifact);
        }
        if unique.is_empty() {
            return BTreeMap::new();
        }
        self.remove_stale_downloads();
        let artifacts: Vec<_> = unique.into_values().collect();
        let next = AtomicUsize::new(0);
        let mut workers = [const { Vec::new() }; MAX_PARALLEL_ARTIFACT_DOWNLOADS];
        thread::scope(|scope| {
            for downloads in workers.iter_mut().take(artifacts.len()) {
                scope.spawn(|| {
                    while let Some(&artifact) = artifacts.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        let result = self.download_artifact(artifact, client, progress);
                        downloads.push((artifact.download_key(), result));
                    }
                });
            }
        });
        workers.into_iter().flatten().collect()
    }

    /// Skips what it cannot delete, so that expiry never holds up a download.
    pub fn remove_stale_downloads(&self) {
        if !matches!(state::fs::path_is_directory(&self.downloads_dir), Ok(true)) {
            return;
        }
        let Ok(entries) = state::fs::read_dir_paths(&self.downloads_dir) else {
            return;
        };
        let now = clock::system_time();
        for path in entries {
            // Only checksum-keyed resource downloads are disposable. The manifest and the
            // application's update and rollback files share this directory.
            if path.file_name().is_some_and(is_cached_download)
                && matches!(state::fs::path_is_file(&path), Ok(true))
                && let Ok(Some(modified)) = state::fs::modified_at(&path)
                && now
                    .duration_since(modified)
                    .is_ok_and(|age| age > DOWNLOAD_RETENTION)
            {
                let _cleanup = pv_fs::remove_file_if_exists(&path);
            }
        }
    }

    fn cached_download(
        &self,
        artifact: &ManifestArtifact,
        path: &Utf8Path,
    ) -> Result<Option<ArtifactDownload>> {
        // Another install can delete the file at any moment. Once open, it stays readable.
        let Some(source) = pv_fs::optional(pv_fs::open_file(path))? else {
            return Ok(None);
        };
        let (verified_file, actual) = VerifiedArtifactFile::copy_and_hash(path, source)?;
        if actual == artifact.sha256().as_str() {
            return Ok(Some(ArtifactDownload {
                path: path.to_owned(),
                verified_file,
            }));
        }

        pv_fs::remove_file_if_exists(path)?;
        Ok(None)
    }

    fn cache_path(&self, artifact: &ManifestArtifact) -> Result<Utf8PathBuf> {
        let file_name = artifact_file_name(artifact.url())?;
        let cached_file_name = format!("{}-{file_name}", artifact.sha256().as_str());

        Ok(self.downloads_dir.join(cached_file_name))
    }
}

fn is_cached_download(name: &str) -> bool {
    name.split_once('-').is_some_and(|(checksum, file_name)| {
        checksum.len() == 64
            && checksum
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && artifact_file_name(file_name).is_ok_and(|name| name == file_name)
    })
}

impl ResourceOperationOutcome<'_> {
    pub fn from_succeeded(succeeded: bool) -> Self {
        if succeeded {
            Self::Succeeded
        } else {
            Self::Failed
        }
    }
}

fn is_retriable_download_error(error: &ResourcesError) -> bool {
    match error {
        ResourcesError::HttpRequestFailed { .. } => true,
        ResourcesError::HttpStatusFailed { status_code, .. } => {
            *status_code == 429 || (500..=599).contains(status_code)
        }
        _error => false,
    }
}

pub(crate) type ArtifactDownloadKey<'a> = (&'a str, &'a str, &'a str);

impl ManifestArtifact {
    pub(crate) fn download_key(&self) -> ArtifactDownloadKey<'_> {
        (
            self.resource_name().as_str(),
            self.artifact_version().as_str(),
            self.sha256().as_str(),
        )
    }
}

impl ArtifactDownload {
    pub fn path(&self) -> &Utf8Path {
        &self.path
    }

    pub(crate) fn install_path(&self) -> &Utf8Path {
        &self.verified_file.path
    }
}

impl VerifiedArtifactFile {
    fn new_for(cache_path: &Utf8Path) -> Result<Self> {
        let directory = Utf8TempDir::new().map_err(|error| ResourcesError::Filesystem {
            path: cache_path.to_string(),
            reason: format!("could not create verified artifact temporary directory: {error}"),
        })?;
        let path = directory.path().join("artifact.tar.gz");

        Ok(Self {
            path,
            _directory: directory,
        })
    }

    fn copy_and_hash(source_path: &Utf8Path, mut source_file: impl Read) -> Result<(Self, String)> {
        let verified_file = Self::new_for(source_path)?;
        let path = &verified_file.path;
        let actual = write_atomically_with(path, |writer| {
            let mut writer = HashingWriter::new(writer, |_| {});
            let mut buffer = [0_u8; 8192];
            loop {
                let read = source_file
                    .read(&mut buffer)
                    .map_err(|source| pv_fs::Error::new(source_path, source))?;
                if read == 0 {
                    return Ok(writer.finish().sha256);
                }
                writer
                    .write_all(&buffer[..read])
                    .map_err(|source| pv_fs::Error::new(path, source))?;
            }
        })?;

        Ok((verified_file, actual))
    }
}

fn copy_file_atomically(source_path: &Utf8Path, destination_path: &Utf8Path) -> Result<()> {
    write_atomically_with(destination_path, |writer| {
        let mut reader = pv_fs::open_file(source_path)?;
        std::io::copy(&mut reader, writer)
            .map_err(|source| pv_fs::Error::new(destination_path, source))?;
        Ok(())
    })
}

fn artifact_file_name(url: &str) -> Result<&str> {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let file_name = without_query.rsplit('/').next().unwrap_or("");

    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name.contains('/')
        || file_name.contains('\\')
    {
        return Err(ResourcesError::InvalidArtifactUrl {
            url: url.to_string(),
        });
    }

    Ok(file_name)
}

fn write_download(
    artifact: &ManifestArtifact,
    client: &(impl ResourceHttpClient + ?Sized),
    path: &Utf8Path,
    progress: &(impl DownloadProgress + ?Sized),
) -> Result<()> {
    let mut attempts = 0;
    let mut empty_attempts = 0;
    let mut restarting = false;
    loop {
        progress.report(artifact, DownloadProgressEvent::Started);
        let mut offset = 0;
        let result = write_atomically_with(path, |writer| {
            let mut writer = HashingWriter::new(writer, |downloaded_bytes| {
                progress.report(artifact, DownloadProgressEvent::Advanced(downloaded_bytes));
            });
            loop {
                offset = writer.size;
                attempts += 1;
                let Err(error) = client.download(artifact.url(), offset, &mut writer) else {
                    break;
                };
                empty_attempts += usize::from(writer.size == offset);
                if restarting
                    || attempts == MAX_DOWNLOAD_ATTEMPTS
                    || empty_attempts == MAX_EMPTY_DOWNLOAD_ATTEMPTS
                    || !is_retriable_download_error(&error)
                {
                    return Err(error);
                }
                clock::sleep_blocking(&DOWNLOAD_RETRY_BACKOFF);
            }
            let stats = writer.finish();
            verify_checksum(artifact, &stats.sha256)?;
            Ok(stats.size)
        });
        // A mismatched Content-Range or a refused range gets one final, full request.
        if let Err(ResourcesError::HttpStatusFailed {
            status_code: 206 | 416,
            ..
        }) = result
            && offset > 0
            && attempts < MAX_DOWNLOAD_ATTEMPTS
            && empty_attempts < MAX_EMPTY_DOWNLOAD_ATTEMPTS
        {
            restarting = true;
            continue;
        }
        progress.report(artifact, DownloadProgressEvent::Finished(result?));
        return Ok(());
    }
}

fn verify_checksum(artifact: &ManifestArtifact, actual: &str) -> Result<()> {
    if actual == artifact.sha256().as_str() {
        return Ok(());
    }

    Err(ResourcesError::ArtifactChecksumMismatch {
        url: artifact.url().to_string(),
        expected: artifact.sha256().as_str().to_string(),
        actual: actual.to_string(),
    })
}

pub struct DownloadStats {
    pub sha256: String,
    pub size: u64,
}

/// Report and hash only bytes actually accepted by the destination, including partial writes.
pub fn download_and_hash(
    client: &(impl ResourceHttpClient + ?Sized),
    url: &str,
    destination: &mut dyn Write,
    report: impl Fn(u64),
) -> Result<DownloadStats> {
    let mut writer = HashingWriter::new(destination, report);
    client.download(url, 0, &mut writer)?;
    Ok(writer.finish())
}

struct HashingWriter<'a, F> {
    inner: &'a mut dyn Write,
    hasher: Sha256,
    size: u64,
    report: F,
}

impl<'a, F: Fn(u64)> HashingWriter<'a, F> {
    fn new(inner: &'a mut dyn Write, report: F) -> Self {
        Self {
            inner,
            report,
            size: 0,
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> DownloadStats {
        DownloadStats {
            sha256: format!("{:x}", self.hasher.finalize()),
            size: self.size,
        }
    }
}

impl<F: Fn(u64)> Write for HashingWriter<'_, F> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buffer)?;
        let count =
            u64::try_from(written).map_err(|_| std::io::Error::other("download size overflow"))?;
        self.size = self
            .size
            .checked_add(count)
            .ok_or_else(|| std::io::Error::other("download size overflow"))?;
        self.hasher.update(&buffer[..written]);
        (self.report)(self.size);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
