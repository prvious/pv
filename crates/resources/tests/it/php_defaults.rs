use std::collections::BTreeMap;

use anyhow::Result;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use resources::{
    PhpTrackDefaults, ResourcesError, ensure_php_track_defaults, php_runtime_environment,
    php_track_defaults,
};
use state::testing::test_home;
use state::{PvPaths, StateError, fs};

#[test]
fn php_track_defaults_reject_unsupported_tracks() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    assert!(matches!(
        ensure_php_track_defaults(&paths, "8.2").unwrap_err(),
        StateError::InvalidProjectTrack { track } if track == "8.2"
    ));
    assert!(matches!(
        php_runtime_environment(&paths, "8.2", "8.2", paths.resources(), &[]).unwrap_err(),
        ResourcesError::InvalidArtifactLayout { resource, .. } if resource == "php"
    ));
    Ok(())
}

#[test]
fn php_track_defaults_reject_blocking_paths() -> Result<()> {
    let mut errors = Vec::new();
    let mut check = |name, block: fn(&PhpTrackDefaults) -> Result<(), StateError>| -> Result<()> {
        let tempdir = tempdir()?;
        let paths = PvPaths::for_home(tempdir.path().join("home"));
        let defaults = php_track_defaults(&paths, "8.5")?;
        fs::ensure_user_dir(&defaults.etc_dir)?;
        block(&defaults)?;
        let error = ensure_php_track_defaults(&paths, "8.5").unwrap_err();
        let StateError::Filesystem { path, source } = error else {
            return Err(error.into());
        };
        errors.push((
            name,
            (
                path.strip_prefix(tempdir.path())?.to_string(),
                source.to_string(),
            ),
        ));
        Ok(())
    };

    check("conf_d_is_a_file", |defaults| {
        fs::write_sensitive_file(&defaults.conf_dir, "not a directory\n")
    })?;
    check("php_ini_is_a_directory", |defaults| {
        fs::ensure_user_dir(&defaults.php_ini)
    })?;
    check("php_ini_is_a_symlink", |defaults| {
        let target = defaults.etc_dir.join("linked-php.ini");
        fs::write_sensitive_file(&target, "memory_limit = 768M\n")?;
        Ok(fs::symlink_file(&target, &defaults.php_ini)?)
    })?;
    assert_debug_snapshot!(errors);
    Ok(())
}

#[test]
fn php_runtime_without_extensions_uses_only_track_defaults() -> Result<()> {
    let (_tempdir, paths) = test_home()?;

    assert_eq!(
        php_runtime_environment(&paths, "8.3", "8.3", paths.resources(), &[])?,
        BTreeMap::from([
            (
                "PHPRC".to_owned(),
                paths.resources().join("php/8.3/etc").to_string(),
            ),
            (
                "PHP_INI_SCAN_DIR".to_owned(),
                paths.resources().join("php/8.3/etc/conf.d").to_string(),
            ),
        ])
    );

    Ok(())
}
