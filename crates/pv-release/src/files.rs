use camino::{Utf8Path, Utf8PathBuf};
use data_encoding::HEXLOWER;
use sha2::{Digest, Sha256};
use std::io;

pub(crate) fn filesystem_error(path: &Utf8Path, error: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::Filesystem {
        path: path.to_string(),
        reason: error.to_string(),
    }
}

pub(crate) use pv_fs::{create_dir_all, open_file, read_to_string};

impl From<pv_fs::Error> for crate::ReleaseError {
    fn from(error: pv_fs::Error) -> Self {
        filesystem_error(&error.path, error.source)
    }
}

pub(crate) fn copy_file(source: &Utf8Path, output: &Utf8Path) -> crate::Result<()> {
    if let Some(parent) = output.parent() {
        create_dir_all(parent)?;
    }
    Ok(pv_fs::copy_file(source, output)?)
}

pub(crate) fn write(path: &Utf8Path, content: &str) -> crate::Result<()> {
    Ok(pv_fs::write_creating_parents(path, content)?)
}

pub(crate) fn digest_and_size(path: &Utf8Path) -> crate::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let size = io::copy(&mut open_file(path)?, &mut hasher)
        .map_err(|error| filesystem_error(path, error))?;
    Ok((HEXLOWER.encode(&hasher.finalize()), size))
}

pub(crate) fn matching_files(
    root: &Utf8Path,
    matches: impl Fn(&Utf8Path) -> bool + Copy,
) -> crate::Result<Vec<Utf8PathBuf>> {
    let mut paths = Vec::new();
    for entry in root
        .read_dir_utf8()
        .map_err(|error| filesystem_error(root, error))?
    {
        let entry = entry.map_err(|error| filesystem_error(root, error))?;
        let path = entry.path();
        if path.is_dir() {
            paths.extend(matching_files(path, matches)?);
        } else if matches(path) {
            paths.push(path.to_path_buf());
        }
    }
    Ok(paths)
}

pub(crate) fn json_files(root: &Utf8Path) -> crate::Result<Vec<Utf8PathBuf>> {
    let mut paths = matching_files(root, |path| path.extension() == Some("json"))?;
    paths.sort();
    Ok(paths)
}

pub(crate) fn ensure_immutable_target_absent(key: &str, path: &Utf8Path) -> crate::Result<()> {
    if path.exists() {
        Err(crate::ReleaseError::ImmutablePublicationObjectExists {
            key: key.to_string(),
        })
    } else {
        Ok(())
    }
}
