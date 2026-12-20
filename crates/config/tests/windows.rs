#![cfg(windows)]

use std::process::Command;

use anyhow::Result;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use config::{
    ProjectConfigFile, RenderedProjectEnv, write_project_env_file, write_project_php_track,
};

#[test]
fn project_edits_preserve_access_without_hardening_the_checkout() -> Result<()> {
    let directory = tempdir()?;
    let project = directory.path().join("Client Café");
    fs_err::create_dir_all(&project)?;
    let before = pv_fs::windows::inspect(&project)?;
    let original = ProjectConfigFile::read_from_root(&project)?;
    assert!(!original.exists);
    // Start with an ordinary, inherited DACL rather than a PV-created file.
    fs_err::write(project.join("pv.yml"), "serve: false\n")?;
    let config = write_project_php_track(&project, "8.5")?;
    let changed = write_project_php_track(&project, "8.4")?;
    assert_eq!(config.path, changed.path);
    let inheritance = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference='Stop'; if ([IO.File]::GetAccessControl($env:PV_CONFIG).AreAccessRulesProtected) {exit 1}"])
        .env("PV_CONFIG", project.join("pv.yml"))
        .status()?;
    assert!(inheritance.success());
    assert_eq!(
        ProjectConfigFile::read_from_root(&project)?.config,
        changed.config
    );

    let path = project.join(".env");
    for value in ["first", "second"] {
        write_project_env_file(
            &path,
            &RenderedProjectEnv::from([("SECRET".into(), value.into())]),
        )?;
        assert!(pv_fs::windows::inspect(&path)?.private);
    }
    assert_eq!(pv_fs::windows::inspect(&project)?.private, before.private);
    Ok(())
}

#[test]
fn network_and_wsl_paths_are_excluded_even_in_verbatim_form() {
    for path in [
        r"\\server\share\project",
        r"\\?\UNC\server\share\project",
        r"\\wsl.localhost\Debian\home\project",
    ] {
        assert!(!pv_fs::windows::on_local_drive(Utf8Path::new(path)));
    }
}
