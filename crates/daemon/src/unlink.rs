use camino::Utf8Path;
use config::{ConfigError, ProjectConfigFile, RenderedProjectEnv};
use state::{Database, PvPaths, UnlinkedProject};

/// Unlinks a Project, and with a source also its discovered Projects. Lists them, the chosen one
/// first, each with the error that kept PV from clearing its env file.
pub fn unlink_project(
    paths: &PvPaths,
    database: &mut Database,
    project_id: &str,
) -> state::Result<Vec<(UnlinkedProject, Option<ConfigError>)>> {
    let project = database.require_project(project_id)?;
    for project in database
        .discovered_projects(project_id)?
        .iter()
        .chain([&project])
    {
        state::fs::remove_dir_all_if_exists(&paths.project_tls_dir(&project.id))?;
    }
    let unlinked = database.unlink_project(project_id)?;
    // Clear the env files only now. The daemon never writes one for a Project that isn't linked, so
    // nothing brings the values back.
    Ok(unlinked
        .into_iter()
        .map(|unlinked| {
            let error = clear_managed_env(&unlinked.project.path).err();
            (unlinked, error)
        })
        .collect())
}

/// Empties PV's block in the configured env file and restores the lines PV commented out, as
/// removing the last env mapping does. A Project without a config or an env file has nothing to
/// clear.
fn clear_managed_env(project_path: &Utf8Path) -> Result<(), ConfigError> {
    if !state::fs::path_entry_exists(project_path)? {
        return Ok(());
    }
    let config_file = ProjectConfigFile::read_from_root(project_path)?;
    if config_file.exists {
        let env_file = config::resolve_project_env_file_path(project_path, &config_file.config)?;
        config::write_project_env_file(&env_file, &RenderedProjectEnv::default())?;
    }
    Ok(())
}
