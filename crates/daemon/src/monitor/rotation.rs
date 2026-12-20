//! Rotates a runtime log the monitor captured.
//!
//! The runtime appends to the same open file the monitor retains, so rotation copies and
//! truncates that file in place rather than renaming it. Output written between the copy and the
//! truncation is lost; that window is accepted.

use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::FileExt as _;
#[cfg(windows)]
use std::os::windows::fs::FileExt as _;

use camino::{Utf8Path, Utf8PathBuf};
use platform::clock;
use state::fs;
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;
use time::{OffsetDateTime, PlainDateTime, SignedDuration};

use tokio::task::JoinHandle;

use super::{MonitorHooks, MonitorPause, pause_blocking};
use crate::Result;

/// How many archives a log keeps.
const KEEP: usize = 5;
pub(crate) const ROTATION_BYTES: u64 = 10 * 1024 * 1024;
const COPY_BUFFER_BYTES: usize = 64 * 1024;
/// `YYYYMMDD-HHMMSS-mmm`.
const STAMP_LENGTH: usize = 19;
const STAMP_FORMAT: &[BorrowedFormatItem<'_>] =
    format_description!("[year][month][day]-[hour][minute][second]-[subsecond digits:3]");

#[expect(
    clippy::disallowed_types,
    reason = "the monitor retains a file handle for rotation"
)]
pub(super) fn start(
    log: &std::fs::File,
    path: &Utf8Path,
    hooks: &MonitorHooks,
) -> Result<JoinHandle<Result<()>>> {
    let log = log.try_clone()?;
    let path = path.to_owned();
    let threshold = hooks.rotation_bytes.unwrap_or(ROTATION_BYTES);
    let hooks = hooks.clone();

    Ok(tokio::task::spawn_blocking(move || {
        rotate_if_needed(&log, &path, threshold, || {
            pause_blocking(&hooks, MonitorPause::RotationCopy);
        })
    }))
}

/// Once `log` reaches `threshold` bytes, archives exactly those bytes as
/// `<stem>-YYYYMMDD-HHMMSS-mmm.log` in UTC, beside `path`, truncates `log`, and keeps the
/// newest archives. A failure leaves the active log untouched. `before_copy` runs once the
/// archive's temporary file exists.
#[expect(
    clippy::disallowed_types,
    reason = "rotation copies from the monitor's retained log descriptor"
)]
pub(super) fn rotate_if_needed(
    log: &std::fs::File,
    path: &Utf8Path,
    threshold: u64,
    before_copy: impl FnOnce(),
) -> Result<()> {
    let size = log.metadata()?.len();
    if size < threshold {
        return Ok(());
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "log path has no file name").into(),
        );
    };
    let stem = name.strip_suffix(".log").unwrap_or(name);
    // A dot file, so `pv logs` never shows a partial archive.
    let temporary = parent.join(format!(".{name}.rotating"));
    fs::remove_file_if_exists(&temporary)?;
    let mut archive = fs::create_new_file(&temporary)?;
    before_copy();
    if let Err(error) = copy_prefix(log, &mut archive, size) {
        let _remove_result = fs::remove_file_if_exists(&temporary);
        return Err(error);
    }
    fs::rename(
        &temporary,
        &archive_path(parent, stem, OffsetDateTime::now_utc())?,
    )?;
    log.set_len(0)?;

    prune(parent, stem)
}

#[expect(
    clippy::disallowed_types,
    reason = "rotation copies from the monitor's retained log descriptor"
)]
fn copy_prefix(log: &std::fs::File, archive: &mut std::fs::File, size: u64) -> Result<()> {
    let mut buffer = vec![0; COPY_BUFFER_BYTES];
    let mut offset = 0;
    while offset < size {
        let wanted =
            usize::try_from(size - offset).map_or(buffer.len(), |left| left.min(buffer.len()));
        #[cfg(unix)]
        let read = log.read_at(&mut buffer[..wanted], offset)?;
        #[cfg(windows)]
        let read = log.seek_read(&mut buffer[..wanted], offset)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the log shrank while it was rotated",
            )
            .into());
        }
        archive.write_all(&buffer[..read])?;
        offset += u64::try_from(read).map_err(io::Error::other)?;
    }
    archive.sync_all()?;

    Ok(())
}

fn archive_path(parent: &Utf8Path, stem: &str, stamp: OffsetDateTime) -> Result<Utf8PathBuf> {
    let stamp = stamp.format(STAMP_FORMAT)?;
    Ok(parent.join(format!("{stem}-{stamp}.log")))
}

/// Chooses the next daemon archive name in log order, even if wall-clock time moves back.
pub(crate) fn next_archive_path(parent: &Utf8Path, stem: &str) -> Result<Utf8PathBuf> {
    let prefix = format!("{stem}-");
    let newest = archives(parent, stem)?.iter().rev().find_map(|path| {
        let stamp = path.file_stem()?.strip_prefix(&prefix)?;
        Some(PlainDateTime::parse(stamp, STAMP_FORMAT).ok()?.assume_utc())
    });
    let mut stamp = OffsetDateTime::from(clock::system_time());
    if let Some(newest) = newest {
        let next = newest
            .checked_add(SignedDuration::milliseconds(1))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "log archive timestamp overflow")
            })?;
        stamp = stamp.max(next);
    }
    archive_path(parent, stem, stamp)
}

pub(crate) fn prune(parent: &Utf8Path, stem: &str) -> Result<()> {
    let archives = archives(parent, stem)?;
    let excess = archives.len().saturating_sub(KEEP);
    for archive in archives.iter().take(excess) {
        fs::remove_file_if_exists(archive)?;
    }

    Ok(())
}

fn archives(parent: &Utf8Path, stem: &str) -> Result<Vec<Utf8PathBuf>> {
    let prefix = format!("{stem}-");
    let mut archives = fs::read_dir_paths(parent)?
        .into_iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| is_archive(name, &prefix))
        })
        .collect::<Vec<Utf8PathBuf>>();
    // Stamps sort in time order.
    archives.sort();
    Ok(archives)
}

fn is_archive(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(".log"))
        .is_some_and(|stamp| {
            stamp.len() == STAMP_LENGTH
                && stamp
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use camino_tempfile::tempdir;
    use platform::clock;

    use super::*;

    #[test]
    fn rotation_keeps_the_newest_archives_and_appends_after_truncation() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let path = tempdir.path().join("php-8.3.log");
        let log = fs::open_private_append_file(&path)?;
        let unrelated = tempdir.path().join("php-8.4-20260101-000000-000.log");
        fs::write_sensitive_file(&unrelated, "another runtime\n")?;

        for round in 0..7 {
            writeln!(&log, "round {round}")?;
            rotate_if_needed(&log, &path, 1, || {})?;
            // Archive names have millisecond stamps.
            clock::poll_blocking(Duration::from_millis(2));
        }
        writeln!(&log, "after rotation")?;
        rotate_if_needed(&log, &path, 1024, || {})?;

        let mut archives = fs::read_dir_paths(tempdir.path())?
            .into_iter()
            .filter(|archive| {
                archive
                    .file_name()
                    .is_some_and(|name| is_archive(name, "php-8.3-"))
            })
            .collect::<Vec<_>>();
        archives.sort();
        let contents = archives
            .iter()
            .map(|archive| fs::read_to_string(archive))
            .collect::<pv_fs::Result<Vec<_>>>()?;

        assert_eq!(
            contents,
            [
                "round 2\n",
                "round 3\n",
                "round 4\n",
                "round 5\n",
                "round 6\n"
            ]
        );
        assert_eq!(fs::read_to_string(&path)?, "after rotation\n");
        assert!(unrelated.exists());

        Ok(())
    }

    #[test]
    fn failed_rotation_keeps_the_active_log() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let path = tempdir.path().join("gateway.log");
        let log = fs::open_private_append_file(&path)?;
        writeln!(&log, "kept")?;
        // A directory where the archive's temporary file must go.
        fs::ensure_user_dir(&tempdir.path().join(".gateway.log.rotating"))?;

        let rotated = rotate_if_needed(&log, &path, 1, || {});

        assert!(rotated.is_err());
        assert_eq!(fs::read_to_string(&path)?, "kept\n");

        Ok(())
    }
}
