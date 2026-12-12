//! Proposed isolated runtime fixtures for the real PV process benchmark.
//! These functions only write into the caller's fresh benchmark home.

use anyhow::{Context, Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use state::{Database, ProjectPhpRuntimeInput, PvPaths, RuntimeLifecycleLock, fs};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

pub fn php_release(paths: &PvPaths, track: &str) -> Utf8PathBuf {
    paths
        .resources()
        .join(format!("php/{track}/releases/{track}.0-pv1"))
}

pub fn composer_release(paths: &PvPaths) -> Utf8PathBuf {
    paths.resources().join("composer/2/releases/2.8.1-pv1")
}

/// Copy a short-lived native target into installed-PHP records without downloads.
/// Run once after the project seed and before any measured invocation.
pub fn seed_shim_fixture(paths: &PvPaths, native_target: &Utf8Path) -> Result<()> {
    ensure!(
        native_target.is_absolute(),
        "native target must be an absolute path"
    );
    ensure!(
        fs::path_is_file(native_target)?,
        "native target is not a regular file"
    );
    let mut database = Database::open(paths)?;
    for track in ["8.4", "8.5"] {
        let release = php_release(paths, track);
        let executable = release.join("bin/php");
        fs::copy_file_atomically(native_target, &executable)?;
        make_executable(&executable)?;
        fs::write_sensitive_file(&release.join("lib/php/extensions/redis.so"), "")?;
        fs::write_sensitive_file(
            &release.join("share/pv/php-extensions.json"),
            r#"[{"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"}]"#,
        )?;
        let version = format!("{track}.0-pv1");
        database.record_managed_resource_track_installed("php", track, &version, &release)?;
        resources::ensure_php_track_defaults(paths, track)?;
        fs::symlink_file(
            &Utf8PathBuf::from(format!("releases/{version}")),
            &paths.resources().join(format!("php/{track}/current")),
        )?;
    }
    let composer = composer_release(paths);
    // The target records the phar argument; it never interprets PHP or executes Composer.
    fs::write_sensitive_file(&composer.join("composer.phar"), "PV benchmark fixture\n")?;
    database.record_managed_resource_track_installed("composer", "2", "2.8.1-pv1", &composer)?;
    database.record_global_php_default_track("8.4")?;
    fs::ensure_user_dir(&paths.composer().join("cache"))?;
    fs::ensure_user_dir(&paths.composer().join("vendor/bin"))?;
    drop(database); // PR #522 performs its checkpoint here, outside measurements.
    drop(RuntimeLifecycleLock::acquire_shared(paths)?);
    Ok(())
}

/// Prepare PR #522's matching-overlay fast path for an already-linked project.
/// The dummy .so is never loaded: this measures PV's overlay resolution only.
pub fn seed_redis_overlay(paths: &PvPaths, project_root: &Utf8Path) -> Result<()> {
    let mut database = Database::open(paths)?;
    let project = database
        .nearest_project_for_path(project_root)?
        .context("extension fixture needs an already-linked project")?;
    ensure!(project.path == project_root, "pass the exact project root");
    fs::write_sensitive_file(
        &project_root.join("pv.yml"),
        "php:\n  version: \"8.4\"\n  extensions: [redis]\n",
    )?;
    let extensions = vec!["redis".to_owned()];
    database.replace_project_php_runtime(
        &project.id,
        Some(&ProjectPhpRuntimeInput {
            track: "8.4".to_owned(),
            requested_extensions: extensions.clone(),
            loaded_extensions: extensions.clone(),
            ignored_extensions: Vec::new(),
        }),
    )?;
    let release = php_release(paths, "8.4");
    let modules = resources::resolve_persisted_php_extension_modules(&release, &extensions)?;
    let runtime_key = state::php_runtime_key("8.4", &extensions)?;
    resources::ensure_php_runtime_overlay(paths, &runtime_key, &release, &modules)?;
    drop(database);
    Ok(())
}

/// Remove only the generated overlay, retaining the persisted requirement that
/// makes the next real shim invocation rebuild it. Run outside measured time.
pub fn reset_redis_overlay(paths: &PvPaths, project_root: &Utf8Path) -> Result<()> {
    let database = crate::open_checked_read_only(paths)?;
    let project = database
        .project_by_path(project_root)?
        .context("overlay reset needs the exact seeded project root")?;
    let runtime = &project.php_runtime;
    ensure!(
        runtime.track.as_deref() == Some("8.4")
            && runtime
                .loaded_extensions
                .iter()
                .map(String::as_str)
                .eq(["redis"]),
        "overlay reset requires persisted PHP 8.4 with loaded extensions [redis]; reseed the overlay after writer scenarios"
    );
    let runtime_key = state::php_runtime_key("8.4", &runtime.loaded_extensions)?;
    let overlay = paths
        .config()
        .join(format!("php-runtimes/{runtime_key}/conf.d"));
    if fs::path_entry_exists(&overlay)? {
        fs::delete_dir_all(&overlay)?;
    }
    Ok(())
}

/// Match setup.rs's actual shell wrappers. PV does not dispatch on argv[0].
/// This does not call `pv setup` or touch host DNS, ports, daemons or certificates.
pub fn install_shell_shims(paths: &PvPaths, pv_executable: &Utf8Path) -> Result<()> {
    ensure!(
        pv_executable.is_absolute(),
        "PV executable must be absolute"
    );
    for name in ["php", "composer"] {
        let destination = paths.bin().join(name);
        let executable = format!("'{}'", pv_executable.as_str().replace('\'', "'\\''"));
        let contents = format!("#!/bin/sh\nexec {executable} shim:{name} \"$@\"\n");
        fs::write_sensitive_file(&destination, &contents)?;
        make_executable(&destination)?;
    }
    Ok(())
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "benchmark fixture owns executable creation; state's executable helper is crate-private"
)]
fn make_executable(path: &Utf8Path) -> Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Utf8Path) -> Result<()> {
    anyhow::bail!("this fixture targets macOS/Linux owner-only PV homes")
}
