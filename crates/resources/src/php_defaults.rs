use std::collections::BTreeMap;
use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use state::{PvPaths, StateError, fs};

pub const PHP_TRACK_DEFAULT_INI: &str = include_str!("php-defaults.ini");
pub const SUPPORTED_PHP_TRACKS: &[&str] = &["8.3", "8.4", "8.5"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhpTrackDefaults {
    pub etc_dir: Utf8PathBuf,
    pub php_ini: Utf8PathBuf,
    pub conf_dir: Utf8PathBuf,
}

pub fn php_track_defaults(paths: &PvPaths, track: &str) -> Result<PhpTrackDefaults, StateError> {
    if !SUPPORTED_PHP_TRACKS.contains(&track) {
        return Err(StateError::InvalidProjectTrack {
            track: track.to_owned(),
        });
    }
    let etc_dir = paths.resources().join(format!("php/{track}/etc"));
    Ok(PhpTrackDefaults {
        php_ini: etc_dir.join("php.ini"),
        conf_dir: etc_dir.join("conf.d"),
        etc_dir,
    })
}

pub fn ensure_php_track_defaults(paths: &PvPaths, track: &str) -> Result<(), StateError> {
    let defaults = php_track_defaults(paths, track)?;
    ensure_directory_path(&defaults.etc_dir, "etc")?;
    ensure_directory_path(&defaults.conf_dir, "conf.d")?;
    ensure_php_ini_path(&defaults.php_ini)
}

pub fn php_track_environment(
    paths: &PvPaths,
    track: &str,
) -> Result<BTreeMap<String, String>, StateError> {
    let defaults = php_track_defaults(paths, track)?;

    Ok(BTreeMap::from([
        ("PHPRC".to_owned(), defaults.etc_dir.into_string()),
        (
            "PHP_INI_SCAN_DIR".to_owned(),
            defaults.conf_dir.into_string(),
        ),
    ]))
}

fn ensure_directory_path(path: &Utf8Path, name: &'static str) -> Result<(), StateError> {
    if fs::path_entry_exists(path)? && !fs::path_is_directory(path)? {
        return Err(StateError::Filesystem {
            path: path.to_path_buf(),
            source: io::Error::other(format!("PHP track defaults {name} path is not a directory")),
        });
    }

    fs::ensure_user_dir(path)
}

fn ensure_php_ini_path(path: &Utf8Path) -> Result<(), StateError> {
    if !fs::path_entry_exists(path)? {
        return fs::write_sensitive_file(path, PHP_TRACK_DEFAULT_INI);
    }

    if !fs::path_is_file(path)? {
        return Err(StateError::Filesystem {
            path: path.to_path_buf(),
            source: io::Error::other("PHP track defaults php.ini path is not a file"),
        });
    }

    fs::read_to_string(path)?;
    Ok(())
}
