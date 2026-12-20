use camino::Utf8Path;

use crate::discovery::{canonicalize_utf8, parse_for_root};
use crate::{PhpConfig, ProjectConfig, ProjectConfigFile, Result};
use pv_fs::write_project_file;

const PROJECT_CONFIG_FILE_MODE: u32 = 0o644;

pub fn write_project_config(
    project_root: &Utf8Path,
    config: &ProjectConfig,
) -> Result<ProjectConfigFile> {
    let mut config_file = ProjectConfigFile::read_from_root(project_root)?;
    let content = config.to_yaml()?;
    let parsed = parse_for_root(config_file.project_root()?, &content)?;

    let write_path = if config_file.exists {
        canonicalize_utf8(&config_file.path)?
    } else {
        config_file.path.clone()
    };
    write_project_file(&write_path, &content, PROJECT_CONFIG_FILE_MODE)?;

    config_file.exists = true;
    config_file.config = parsed;
    Ok(config_file)
}

pub fn write_project_php_track(project_root: &Utf8Path, track: &str) -> Result<ProjectConfigFile> {
    let mut config = ProjectConfigFile::read_from_root(project_root)?.config;
    let php = config.php.get_or_insert_with(PhpConfig::default);
    php.version = Some(track.to_owned());
    write_project_config(project_root, &config)
}
