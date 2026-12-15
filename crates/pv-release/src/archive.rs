use crate::files::{create_dir_all, digest_and_size, filesystem_error, open_file, read_to_string};
use camino::Utf8Path;
use camino::Utf8PathBuf;
use camino_tempfile::Utf8TempDir;
use flate2::read::GzDecoder;
use std::collections::BTreeSet;
use std::io::Read;
use tar::{Archive, Entry, EntryType};

#[derive(Debug)]
pub struct ArchiveValidation {
    archive_path: Utf8PathBuf,
    sha256: String,
    size: u64,
    root: String,
    regular_file_entries: BTreeSet<String>,
}

impl ArchiveValidation {
    pub fn archive_path(&self) -> &Utf8Path {
        &self.archive_path
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn has_regular_file(&self, path: &str) -> bool {
        self.regular_file_entries.contains(path)
    }

    pub fn read_regular_file_to_string(&self, path: &str) -> crate::Result<String> {
        let missing =
            || invalid_archive(&self.archive_path, format!("missing regular file `{path}`"));
        if !self.has_regular_file(path) {
            return Err(missing());
        }
        let mut archive = open_archive(&self.archive_path)?;
        for entry in checked_entries(&self.archive_path, &mut archive)? {
            let (entry_path, mut entry) = entry?;
            if entry_path != path {
                continue;
            }

            let mut contents = String::new();
            entry
                .read_to_string(&mut contents)
                .map_err(|error| invalid_archive(&self.archive_path, error))?;
            return Ok(contents);
        }

        Err(missing())
    }
}

fn open_archive(path: &Utf8Path) -> crate::Result<Archive<impl Read>> {
    Ok(Archive::new(GzDecoder::new(open_file(path)?)))
}

fn checked_entries<'a, R: Read>(
    archive_path: &'a Utf8Path,
    archive: &'a mut Archive<R>,
) -> crate::Result<impl Iterator<Item = crate::Result<(String, Entry<'a, R>)>> + 'a> {
    let entries = archive
        .entries()
        .map_err(|error| invalid_archive(archive_path, error))?;
    Ok(entries.map(|entry| {
        let entry = entry.map_err(|error| invalid_archive(archive_path, error))?;
        let entry_type = entry.header().entry_type();
        if !matches!(entry_type, EntryType::Regular | EntryType::Directory) {
            return Err(invalid_archive(
                archive_path,
                format!("unsupported entry type `{entry_type:?}`"),
            ));
        }
        let bytes = entry.path_bytes();
        let path =
            std::str::from_utf8(&bytes).map_err(|error| invalid_archive(archive_path, error))?;
        check_entry_path(archive_path, path)?;
        let normalized = path.trim_end_matches('/');
        if !normalized.contains('/') && !entry_type.is_dir() {
            return Err(invalid_archive(
                archive_path,
                format!("entry `{path}` must be under a top-level directory"),
            ));
        }
        Ok((normalized.to_owned(), entry))
    }))
}

pub fn validate_archive<T: AsRef<str>>(
    archive_path: &Utf8Path,
    license_files: &[T],
    notice_files: &[T],
) -> crate::Result<ArchiveValidation> {
    let (sha256, size) = digest_and_size(archive_path)?;
    let mut archive = open_archive(archive_path)?;
    let mut roots = BTreeSet::new();
    let mut regular_file_entries = BTreeSet::new();
    for entry in checked_entries(archive_path, &mut archive)? {
        let (path, entry) = entry?;
        roots.insert(
            path.split_once('/')
                .map_or(path.as_str(), |(root, _)| root)
                .to_owned(),
        );
        if entry.header().entry_type().is_file() {
            regular_file_entries.insert(path);
        }
    }
    if roots.len() > 1 {
        return Err(invalid_archive(
            archive_path,
            format!(
                "expected exactly one top-level directory, found {}",
                roots.len()
            ),
        ));
    }
    let root = roots
        .pop_first()
        .ok_or_else(|| invalid_archive(archive_path, "archive is empty"))?;

    for required in license_files.iter().chain(notice_files) {
        let required = required.as_ref();
        let expected = format!("{root}/{required}");
        if !regular_file_entries.contains(&expected) {
            return Err(invalid_archive(
                archive_path,
                format!("missing required metadata file `{required}`"),
            ));
        }
    }

    Ok(ArchiveValidation {
        archive_path: archive_path.to_path_buf(),
        sha256,
        size,
        root,
        regular_file_entries,
    })
}

pub fn validate_archive_for_record_file(
    archive: &Utf8Path,
    record: &Utf8Path,
    smoke_hook: Option<&Utf8Path>,
) -> crate::Result<()> {
    let json = read_to_string(record)?;
    let record = crate::record::ReleaseRecord::from_json(record, &json)?;
    let validation = validate_archive(archive, record.license_files(), record.notice_files())?;
    record.verify_archive(&validation)?;
    let Some(smoke_hook) = smoke_hook else {
        return Ok(());
    };
    run_archive_smoke_hook(archive, validation.root(), smoke_hook)
}

fn run_archive_smoke_hook(
    archive_path: &Utf8Path,
    expected_root: &str,
    hook: &Utf8Path,
) -> crate::Result<()> {
    let tempdir = Utf8TempDir::new().map_err(|error| filesystem_error(archive_path, error))?;
    let mut archive = open_archive(archive_path)?;
    for entry in checked_entries(archive_path, &mut archive)? {
        let (path, mut entry) = entry?;
        if !Utf8Path::new(&path).starts_with(expected_root) {
            return Err(invalid_archive(
                archive_path,
                format!("entry `{path}` is outside expected root `{expected_root}`"),
            ));
        }
        let output_path = tempdir.path().join(&path);
        if entry.header().entry_type().is_dir() {
            create_dir_all(&output_path)?;
        } else {
            if let Some(parent) = output_path.parent() {
                create_dir_all(parent)?;
            }
            entry
                .unpack(&output_path)
                .map_err(|error| invalid_archive(archive_path, error))?;
        }
    }

    let root = tempdir.path().join(expected_root);
    if !root.is_dir() {
        return Err(invalid_archive(
            archive_path,
            format!("expected archive root `{expected_root}` was not extracted"),
        ));
    }

    crate::smoke::run_smoke_hook(hook, &root)
}

fn check_entry_path(archive_path: &Utf8Path, path: &str) -> crate::Result<()> {
    if path.is_empty() {
        return Err(invalid_archive(archive_path, "entry path is empty"));
    }
    if path.starts_with('/') {
        return Err(invalid_archive(
            archive_path,
            format!("absolute entry path `{path}`"),
        ));
    }
    if path.contains('\\') {
        return Err(invalid_archive(
            archive_path,
            format!("backslash entry path `{path}`"),
        ));
    }

    let mut components = path.trim_end_matches('/').split('/');
    if components.clone().any(str::is_empty) {
        return Err(invalid_archive(
            archive_path,
            format!("empty path component in `{path}`"),
        ));
    }
    if components.any(|component| matches!(component, "." | "..")) {
        return Err(invalid_archive(
            archive_path,
            format!("unsafe entry path `{path}`"),
        ));
    }

    Ok(())
}

fn invalid_archive(path: &Utf8Path, reason: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::InvalidArchive {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}
