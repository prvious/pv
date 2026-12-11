use std::io;

use camino::Utf8PathBuf;
use state::{PvPaths, StateError, fs};

pub fn postgres_user_config(paths: &PvPaths, track: &str) -> Utf8PathBuf {
    paths
        .resources()
        .join(format!("postgres/{track}/etc/postgresql.conf"))
}

pub fn ensure_postgres_user_config(paths: &PvPaths, track: &str) -> Result<(), StateError> {
    let path = postgres_user_config(paths, track);
    if fs::path_entry_exists(&path)? {
        return Ok(());
    }
    if let Some(directory) = path.parent() {
        fs::ensure_user_dir(directory)?;
    }
    let header = format!(
        "# PostgreSQL settings shared by every Project using track {track}.\n\
         # To apply changes, run pv postgres:restart {track}.\n"
    );
    match fs::write_new_file(&path, &header) {
        Err(StateError::Filesystem { source, .. })
            if source.kind() == io::ErrorKind::AlreadyExists =>
        {
            Ok(())
        }
        result => result,
    }
}
