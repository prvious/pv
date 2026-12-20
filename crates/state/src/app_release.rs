#[cfg(windows)]
use std::io;

use camino::{Utf8Path, Utf8PathBuf};

use crate::{PvPaths, Result, StateError, fs};

#[cfg(windows)]
pub const POWERSHELL_ENV: &str = include_str!("app_release/env.ps1");
#[cfg(windows)]
pub const GIT_BASH_ENV: &str = include_str!("app_release/env.sh");

/// Windows keeps a running executable mapped. Move the installed image
/// out of the state tree and let the OS finish cleanup when this CLI exits.
#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "check the same process image self-replace will move"
)]
pub fn detach_running_release(paths: &PvPaths) -> Result<()> {
    let active = paths.active_pv_binary();
    if !fs::path_entry_exists(&active)? {
        return Ok(());
    }
    let executable =
        std::env::current_exe().map_err(|source| StateError::filesystem(&active, source))?;
    let executable = Utf8PathBuf::from_path_buf(executable).map_err(|_| {
        StateError::filesystem(&active, io::Error::other("invalid executable path"))
    })?;
    let image = fs::canonicalize(&executable)?;
    if image == fs::canonicalize(&active)?
        && image.starts_with(fs::canonicalize(&paths.app_releases_dir())?)
    {
        self_replace::self_delete_outside_path(paths.root())
            .map_err(|source| StateError::filesystem(executable, source))?;
    }
    Ok(())
}

pub fn install_binary(paths: &PvPaths, version: &str, source: &Utf8Path) -> Result<()> {
    validate_app_release_version(version)?;
    let binary = paths.app_release_binary(version);
    install_executable(source, &binary)?;
    #[cfg(windows)]
    for name in ["php.exe", "composer.exe"] {
        install_executable(&binary, &binary.with_file_name(name))?;
    }
    #[cfg(windows)]
    install_env_files(paths, version)?;
    Ok(())
}

#[cfg(windows)]
pub fn install_env_files(paths: &PvPaths, version: &str) -> Result<()> {
    validate_app_release_version(version)?;
    let binary = paths.app_release_binary(version);
    for (name, script) in [("env.ps1", POWERSHELL_ENV), ("env.sh", GIT_BASH_ENV)] {
        let path = binary.with_file_name(name);
        let content = script.replace("\r\n", "\n");
        if !fs::sensitive_file_matches(&path, &content) {
            fs::write_sensitive_file(&path, &content)?;
        }
    }
    Ok(())
}

pub fn install_helper(paths: &PvPaths, version: &str, source: &Utf8Path) -> Result<Utf8PathBuf> {
    validate_app_release_version(version)?;
    let helper = paths.app_release_helper(version);
    install_executable(source, &helper)?;
    Ok(helper)
}

pub fn activate(paths: &PvPaths, version: &str) -> Result<()> {
    validate_app_release_version(version)?;
    let release_binary = paths.app_release_binary(version);
    if !fs::path_is_file(&release_binary)? {
        return Err(StateError::AppReleaseMissing {
            version: version.to_string(),
            path: release_binary,
        });
    }

    #[cfg(windows)]
    {
        let current = paths.bin().join("current");
        if active_version(paths)?.as_deref() != Some(version) {
            pv_fs::windows::activate_release(&current, &Utf8Path::new(version).join("bin"))?;
        }
    }
    #[cfg(unix)]
    pv_fs::replace_symlink(
        Utf8Path::new(&format!("releases/{version}/pv")),
        &paths.active_pv_binary(),
    )?;
    Ok(())
}

#[cfg(windows)]
pub fn active_version(paths: &PvPaths) -> Result<Option<String>> {
    let current = paths.bin().join("current");
    if !fs::path_entry_exists(&current)? {
        return Ok(None);
    }
    let target = pv_fs::windows::release_target(&current)?;
    let version = target.parent().map(Utf8Path::as_str).unwrap_or_default();
    if target.file_name() != Some("bin")
        || version_components(version).is_none()
        || !fs::path_is_file(&paths.app_release_binary(version))?
    {
        return Err(invalid_pointer(&current, target.as_str()));
    }
    Ok(Some(version.to_owned()))
}

#[cfg(unix)]
pub fn active_version(paths: &PvPaths) -> Result<Option<String>> {
    let active_path = paths.active_pv_binary();
    if !fs::path_entry_exists(&active_path)? {
        return Ok(None);
    }

    let target = fs::read_link(&active_path)?;
    let target_text = target.as_str();
    let Some(version) = target_text
        .strip_prefix("releases/")
        .and_then(|value| value.strip_suffix("/pv"))
    else {
        return Err(invalid_pointer(&active_path, target_text));
    };
    validate_app_release_version(version)?;

    let release_binary = paths.bin().join(target_text);
    if !fs::path_is_file(&release_binary)? {
        return Err(invalid_pointer(&active_path, target_text));
    }

    Ok(Some(version.to_string()))
}

pub fn prune(paths: &PvPaths, previous_version: &str) -> Result<()> {
    validate_app_release_version(previous_version)?;
    let Some(active_version) = active_version(paths)? else {
        return Ok(());
    };
    for release_path in fs::read_dir_paths(&paths.app_releases_dir())? {
        let Some(version) = release_path.file_name() else {
            continue;
        };
        if version == active_version || version == previous_version {
            continue;
        }

        pv_fs::prune_release(&release_path)?;
    }

    Ok(())
}

pub fn remove(paths: &PvPaths, version: &str) -> Result<()> {
    validate_app_release_version(version)?;
    let release_path = paths.app_releases_dir().join(version);
    fs::remove_dir_all_if_exists(&release_path)?;
    Ok(())
}

fn install_executable(source: &Utf8Path, destination: &Utf8Path) -> Result<()> {
    fs::copy_file_atomically(source, destination)?;
    fs::secure_executable_file(destination)
}

/// The same three numeric components identify a release on disk and in both manifests.
pub fn version_components(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        if part.len() > 1 && part.starts_with('0') {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

fn validate_app_release_version(version: &str) -> Result<()> {
    version_components(version)
        .map(drop)
        .ok_or_else(|| StateError::InvalidAppReleaseVersion {
            version: version.to_owned(),
        })
}

fn invalid_pointer(path: &Utf8Path, target: &str) -> StateError {
    StateError::InvalidAppReleasePointer {
        path: path.to_path_buf(),
        target: target.to_string(),
    }
}
