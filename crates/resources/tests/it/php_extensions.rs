use std::os::unix::fs::MetadataExt as _;

use anyhow::{Context, Result};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use resources::testing::write_php_extensions;
use resources::{
    PhpExtensionLoadKind, ResourcesError, ensure_php_runtime_overlay, php_runtime_environment,
    php_track_environment, read_php_extension_metadata, resolve_persisted_php_extension_modules,
    resolve_php_extension_catalogs,
};
use sha2::{Digest, Sha256};
use state::fs;
use state::testing::test_home;

#[test]
fn runtime_overlay_loads_only_available_extensions_in_artifact_order() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let artifact = tempdir.path().join("php");
    // gd is built in. pdo_sqlsrv must follow sqlsrv even though it was requested first.
    for (modules, requested, ignored, runtime_key, second_kind, directive) in [
        (
            ["redis", "xdebug"],
            &["xdebug", "missing", "gd", "redis"][..],
            &["missing"][..],
            "8.4+redis+xdebug",
            PhpExtensionLoadKind::ZendExtension,
            "zend_extension",
        ),
        (
            ["sqlsrv", "pdo_sqlsrv"],
            &["pdo_sqlsrv", "sqlsrv"][..],
            &[][..],
            "8.4+pdo_sqlsrv+sqlsrv",
            PhpExtensionLoadKind::Extension,
            "extension",
        ),
    ] {
        write_php_extensions(&artifact, "lib/php/extensions", &modules)?;
        let requested = requested
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>();
        let resolution = resolve_php_extension_catalogs(
            &requested,
            read_php_extension_metadata(&artifact, "php")?,
            None,
        );
        assert_eq!(resolution.requested, requested);
        assert_eq!(resolution.ignored, ignored);
        let [first, second] = resolution.loaded.as_slice() else {
            panic!("{resolution:?}")
        };
        assert_eq!([first.name.as_str(), second.name.as_str()], modules);
        assert_eq!(first.load_kind, PhpExtensionLoadKind::Extension);
        assert_eq!(second.load_kind, second_kind);
        let overlay =
            ensure_php_runtime_overlay(&paths, runtime_key, &artifact, &resolution.loaded)?;
        let directives = format!(
            "extension={artifact}/lib/php/extensions/{}.so\n{directive}={artifact}/lib/php/extensions/{}.so\n",
            modules[0], modules[1]
        );
        let digest = format!("{:x}", Sha256::digest(directives.as_bytes()));
        assert_eq!(
            overlay,
            paths
                .config()
                .join(format!("php-runtimes/{runtime_key}/{digest}/conf.d"))
        );
        let ini = overlay.join("50-pv-extensions.ini");
        assert_eq!(fs::read_to_string(&ini)?, directives);
        assert_eq!(fs::read_dir_paths(&overlay)?, [ini]);
        let env =
            php_runtime_environment(&paths, "8.4", runtime_key, &artifact, &resolution.loaded)?;
        assert_eq!(
            env["PHP_INI_SCAN_DIR"],
            format!(
                "{}:{overlay}",
                php_track_environment(&paths, "8.4")?["PHP_INI_SCAN_DIR"]
            )
        );
    }
    Ok(())
}

#[test]
fn persisted_php_extension_resolution_rejects_missing_metadata_names() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact = tempdir.path().join("php");
    write_php_extensions(&artifact, "lib/php/extensions", &["redis"])?;
    let result =
        resolve_persisted_php_extension_modules(&artifact, &["redis".into(), "xdebug".into()]);

    assert!(matches!(
        result,
        Err(ResourcesError::InvalidArtifactLayout { resource, reason })
            if resource == "php" && reason.contains("persisted PHP extension `xdebug`")
    ));

    Ok(())
}

#[test]
fn runtime_overlays_preserve_each_artifact_configuration() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let php = tempdir.path().join("php");
    let frankenphp = tempdir.path().join("frankenphp");
    for artifact in [&php, &frankenphp] {
        write_php_extensions(artifact, "lib/php/extensions", &["xdebug", "redis"])?;
    }
    let names = ["redis".to_owned(), "xdebug".to_owned()];
    let runtime_key = state::php_runtime_key("8.4", &names)?;
    let prepare = |artifact: &Utf8Path| -> Result<_> {
        let modules = resolve_persisted_php_extension_modules(artifact, &names)?;
        Ok(ensure_php_runtime_overlay(
            &paths,
            &runtime_key,
            artifact,
            &modules,
        )?)
    };
    let php_overlay = prepare(&php)?;
    let php_ini = php_overlay.join("50-pv-extensions.ini");
    let prepared_php = fs::open_read_file(&php_ini)?.context("expected PHP overlay")?;
    let worker_overlay = prepare(&frankenphp)?;
    let worker_ini = worker_overlay.join("50-pv-extensions.ini");
    let prepared_worker =
        fs::open_read_file(&worker_ini)?.context("expected FrankenPHP overlay")?;

    assert_ne!(php_overlay, worker_overlay);
    assert_eq!(prepare(&php)?, php_overlay);
    assert_eq!(prepare(&frankenphp)?, worker_overlay);
    for (artifact, ini, prepared) in [
        (php, php_ini, prepared_php),
        (frankenphp, worker_ini, prepared_worker),
    ] {
        assert_eq!(
            fs::read_to_string(&ini)?,
            format!(
                "zend_extension={artifact}/lib/php/extensions/xdebug.so\nextension={artifact}/lib/php/extensions/redis.so\n"
            )
        );
        assert_eq!(prepared.metadata()?.nlink(), 1);
    }

    Ok(())
}

#[test]
fn php_extension_metadata_rejects_invalid_paths_duplicates_and_missing_modules() -> Result<()> {
    let tempdir = tempdir()?;
    let cases = [
        (
            "empty-path",
            r#"[{"name":"redis","load_kind":"extension","path":""}]"#,
        ),
        (
            "current-dir",
            r#"[{"name":"redis","load_kind":"extension","path":"."}]"#,
        ),
        (
            "duplicate-name",
            r#"[
  {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"},
  {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis-copy.so"}
]"#,
        ),
        (
            "missing-module",
            r#"[{"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"}]"#,
        ),
    ];

    for (name, metadata) in cases {
        let artifact = tempdir.path().join(format!("php-{name}"));
        fs::write_sensitive_file(&artifact.join("share/pv/php-extensions.json"), metadata)?;
        if name == "duplicate-name" {
            fs::write_sensitive_file(&artifact.join("lib/php/extensions/redis.so"), "")?;
            fs::write_sensitive_file(&artifact.join("lib/php/extensions/redis-copy.so"), "")?;
        }

        let result = read_php_extension_metadata(&artifact, "php");

        assert!(
            matches!(result, Err(ResourcesError::InvalidArtifactLayout { ref resource, .. }) if resource == "php"),
            "{name} should be rejected, got {result:?}",
        );
    }

    Ok(())
}
