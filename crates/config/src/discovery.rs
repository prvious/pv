use std::io;

use camino::{Utf8Path, Utf8PathBuf};

use crate::{ConfigError, ProjectConfig, ProjectConfigFile, Result};
use pv_fs::{metadata, path_entry_exists, read_to_string, symlink_metadata};

impl ProjectConfigFile {
    /// The default filename first, followed by the accepted alternative.
    pub const NAMES: [&'static str; 2] = ["pv.yml", "pv.yaml"];

    /// Canonical directory containing the selected config path, even for a new project.
    pub fn project_root(&self) -> Result<&Utf8Path> {
        self.path
            .parent()
            .ok_or_else(|| ConfigError::ProjectRootNotDirectory {
                path: self.path.clone(),
            })
    }

    pub fn read_from_root(project_root: &Utf8Path) -> Result<Self> {
        let canonical_root = canonicalize_utf8(project_root)?;
        #[cfg(windows)]
        if !pv_fs::windows::on_local_drive(&canonical_root) {
            return Err(ConfigError::NonLocalProject {
                path: canonical_root,
            });
        }
        if !metadata(&canonical_root)?.is_dir() {
            return Err(ConfigError::ProjectRootNotDirectory {
                path: canonical_root,
            });
        }

        let [preferred, alternate] = Self::NAMES.map(|name| canonical_root.join(name));
        let path = match (
            path_entry_exists(&preferred)?,
            path_entry_exists(&alternate)?,
        ) {
            (true, true) => {
                return Err(ConfigError::ConfigFileConflict {
                    preferred,
                    alternate,
                });
            }
            (false, false) => {
                return Ok(Self {
                    path: preferred,
                    exists: false,
                    config: ProjectConfig::default(),
                });
            }
            (true, false) => preferred,
            (false, true) => alternate,
        };
        if !canonicalize_utf8(&path)?.starts_with(&canonical_root) {
            return Err(ConfigError::ConfigPathEscapesRoot { path });
        }
        let config = parse_for_root(&canonical_root, &read_to_string(&path)?)?;
        Ok(Self {
            path,
            exists: true,
            config,
        })
    }
}

pub(crate) fn parse_for_root(project_root: &Utf8Path, content: &str) -> Result<ProjectConfig> {
    let config = ProjectConfig::parse(content)?;
    env_file_in_canonical_root(project_root, &config)?;

    let Some(root) = config.root.as_ref().filter(|_| config.serve) else {
        return Ok(config);
    };
    let absolute_root = project_root.join(root);
    let canonical_root = match canonicalize_utf8(&absolute_root) {
        Ok(path) => path,
        Err(ConfigError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Err(ConfigError::RootNotDirectory { root: root.clone() });
        }
        Err(error) => return Err(error),
    };

    if !canonical_root.starts_with(project_root) {
        return Err(ConfigError::RootEscapesProject { root: root.clone() });
    }

    if !metadata(&canonical_root)?.is_dir() {
        return Err(ConfigError::RootNotDirectory { root: root.clone() });
    }

    Ok(config)
}

pub fn resolve_project_env_file_path(
    project_root: &Utf8Path,
    config: &ProjectConfig,
) -> Result<Utf8PathBuf> {
    env_file_in_canonical_root(&canonicalize_utf8(project_root)?, config)
}

fn env_file_in_canonical_root(
    canonical_root: &Utf8Path,
    config: &ProjectConfig,
) -> Result<Utf8PathBuf> {
    let env_file = &config.env_file;
    let target = canonical_root.join(env_file);

    if path_entry_exists(&target)? {
        let canonical_target = canonicalize_utf8(&target)?;
        if !canonical_target.starts_with(canonical_root) {
            return Err(ConfigError::EnvFileEscapesProject {
                env_file: env_file.clone(),
            });
        }
        if metadata(&canonical_target)?.is_dir() {
            return Err(ConfigError::EnvFileNotFile {
                env_file: env_file.clone(),
            });
        }

        return Ok(canonical_target);
    }

    let Some(parent) = target.parent() else {
        return Err(ConfigError::EnvFileParentNotDirectory {
            env_file: env_file.clone(),
        });
    };
    // A missing .env directly under the Project has no further path to resolve.
    if parent == canonical_root
        && let Some(name) = target.file_name()
        && symlink_metadata(parent).is_ok_and(|entry| entry.is_dir())
    {
        return Ok(canonical_root.join(name));
    }
    let canonical_parent = match canonicalize_utf8(parent) {
        Ok(path) => path,
        Err(ConfigError::Filesystem { source, .. })
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Err(ConfigError::EnvFileParentNotDirectory {
                env_file: env_file.clone(),
            });
        }
        Err(error) => return Err(error),
    };
    if !canonical_parent.starts_with(canonical_root) {
        return Err(ConfigError::EnvFileEscapesProject {
            env_file: env_file.clone(),
        });
    }
    if !metadata(&canonical_parent)?.is_dir() {
        return Err(ConfigError::EnvFileParentNotDirectory {
            env_file: env_file.clone(),
        });
    }

    let Some(file_name) = target.file_name() else {
        return Err(ConfigError::EnvFileNotFile {
            env_file: env_file.clone(),
        });
    };

    Ok(canonical_parent.join(file_name))
}

#[expect(
    clippy::disallowed_methods,
    reason = "Project config parser owns canonical path validation"
)]
pub(crate) fn canonicalize_utf8(path: &Utf8Path) -> Result<Utf8PathBuf> {
    let path = std::fs::canonicalize(path).map_err(|source| ConfigError::Filesystem {
        path: path.to_path_buf(),
        source,
    })?;

    Utf8PathBuf::from_path_buf(path).map_err(|path| ConfigError::NonUtf8Path { path })
}
