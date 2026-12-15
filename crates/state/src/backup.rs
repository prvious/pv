use std::collections::BTreeMap;

use camino::Utf8PathBuf;
use rusqlite::Connection;

use crate::{PvPaths, StateError, fs};

const MIGRATION_BACKUP_RETENTION: usize = 5;

pub(crate) fn database(paths: &PvPaths, connection: &Connection) -> Result<(), StateError> {
    let path = unique_backup_path(paths)?;
    connection.execute("VACUUM main INTO ?1", [path.as_str()])?;
    fs::secure_sensitive_file(&path)?;

    let backups = migration_backups(paths)?;
    let prune = backups.len().saturating_sub(MIGRATION_BACKUP_RETENTION);
    for name in backups.into_values().take(prune) {
        fs::remove_file(&paths.root().join(name))?;
    }
    Ok(())
}

fn unique_backup_path(paths: &PvPaths) -> Result<Utf8PathBuf, StateError> {
    let format = time::macros::format_description!("[year][month][day]-[hour][minute][second]");
    let timestamp = time::OffsetDateTime::now_utc().format(format)?;
    let next = migration_backups(paths)?
        .into_keys()
        .rev()
        .find(|(time, _)| time == &timestamp)
        .map_or(0, |(_, suffix)| suffix.saturating_add(1));
    for suffix in next..=999 {
        let name = if suffix == 0 {
            format!("pv.db.{timestamp}.bak")
        } else {
            format!("pv.db.{timestamp}-{suffix}.bak")
        };
        let candidate = paths.root().join(name);
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(StateError::BackupNameExhausted {
        path: paths.root().to_path_buf(),
    })
}

/// Only PV backup names participate in retention. Order ties by their numeric suffix.
pub(crate) fn migration_backups(
    paths: &PvPaths,
) -> Result<BTreeMap<(String, usize), String>, StateError> {
    let mut backups = BTreeMap::new();
    for entry in pv_fs::read_dir(paths.root())? {
        if let Ok(name) = entry?.file_name().into_string()
            && let Some((timestamp, suffix)) = migration_backup_parts(&name)
        {
            backups.insert((timestamp.to_owned(), suffix), name);
        }
    }
    Ok(backups)
}

fn migration_backup_parts(name: &str) -> Option<(&str, usize)> {
    let stem = name.strip_prefix("pv.db.")?.strip_suffix(".bak")?;
    let (timestamp, tail) = stem.split_at_checked("20260522-143012".len())?;
    let (date, time) = timestamp.split_once('-')?;
    if date.len() != 8
        || !date
            .bytes()
            .chain(time.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    if tail.is_empty() {
        return Some((timestamp, 0));
    }
    let suffix = tail.strip_prefix('-')?;
    if !matches!(suffix.as_bytes().first(), Some(b'1'..=b'9')) {
        return None;
    }
    Some((timestamp, suffix.parse().ok()?))
}
