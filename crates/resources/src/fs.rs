#[cfg(unix)]
use std::fs::Permissions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use camino::Utf8Path;

use crate::Result;

#[cfg(unix)]
const USER_ONLY_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const CACHE_FILE_MODE: u32 = 0o600;

/// Cache directories belong to PV. Project config writers leave parent permissions alone.
pub(crate) fn write_atomically_with<T>(
    path: &Utf8Path,
    operation: impl FnOnce(&mut dyn Write) -> Result<T>,
) -> Result<T> {
    if let Some(parent) = path.parent() {
        pv_fs::create_dir_all(parent)?;
        #[cfg(windows)]
        pv_fs::windows::make_private(parent)?;
        #[cfg(unix)]
        pv_fs::set_mode(parent, USER_ONLY_DIR_MODE)?;
    }
    pv_fs::replace_atomically(path, |file| {
        #[cfg(unix)]
        file.as_file()
            .set_permissions(Permissions::from_mode(CACHE_FILE_MODE))
            .map_err(|source| pv_fs::Error::new(file.path(), source))?;
        #[cfg(windows)]
        pv_fs::windows::make_private(file.path())?;
        operation(file)
    })
}
