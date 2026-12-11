#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;

#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
#[cfg(unix)]
use camino::Utf8Path;
use camino_tempfile::tempdir;
use resources::{
    PhpExtensionLoadKind, ResourcesError, ensure_php_runtime_overlay, php_runtime_environment,
    php_track_environment, read_php_extension_metadata, resolve_persisted_php_extension_modules,
    resolve_php_extension_catalogs,
};
use sha2::{Digest, Sha256};
use state::{PvPaths, fs};

#[test]
fn resolves_available_and_ignored_php_extensions_from_artifact_metadata() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact = tempdir.path().join("php");
    fs::write_sensitive_file(
        &artifact.join("share/pv/php-extensions.json"),
        r#"
[
  {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"},
  {"name":"xdebug","load_kind":"zend_extension","path":"lib/php/extensions/xdebug.so"}
]
"#,
    )?;
    fs::write_sensitive_file(&artifact.join("lib/php/extensions/redis.so"), "")?;
    fs::write_sensitive_file(&artifact.join("lib/php/extensions/xdebug.so"), "")?;

    // `gd` is built in, so a Project that lists it already has it.
    let resolution = resolve_php_extension_catalogs(
        &[
            "xdebug".into(),
            "missing".into(),
            "gd".into(),
            "redis".into(),
        ],
        read_php_extension_metadata(&artifact, "php")?,
        None,
    );

    assert_eq!(resolution.requested, ["xdebug", "missing", "gd", "redis"]);
    assert_eq!(
        resolution
            .loaded
            .iter()
            .map(|module| module.name.as_str())
            .collect::<Vec<_>>(),
        ["redis", "xdebug"]
    );
    assert_eq!(
        resolution.loaded[1].load_kind,
        PhpExtensionLoadKind::ZendExtension
    );
    assert_eq!(resolution.ignored, ["missing"]);

    Ok(())
}

#[test]
fn resolves_loaded_php_extensions_in_artifact_metadata_order() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let artifact = tempdir.path().join("php");
    fs::write_sensitive_file(
        &artifact.join("share/pv/php-extensions.json"),
        r#"
[
  {"name":"sqlsrv","load_kind":"extension","path":"lib/php/extensions/sqlsrv.so"},
  {"name":"pdo_sqlsrv","load_kind":"extension","path":"lib/php/extensions/pdo_sqlsrv.so"}
]
"#,
    )?;
    fs::write_sensitive_file(&artifact.join("lib/php/extensions/sqlsrv.so"), "")?;
    fs::write_sensitive_file(&artifact.join("lib/php/extensions/pdo_sqlsrv.so"), "")?;

    let resolution = resolve_php_extension_catalogs(
        &["pdo_sqlsrv".into(), "sqlsrv".into()],
        read_php_extension_metadata(&artifact, "php")?,
        None,
    );
    let overlay = ensure_php_runtime_overlay(
        &paths,
        "8.4+pdo_sqlsrv+sqlsrv",
        &artifact,
        &resolution.loaded,
    )?;

    assert_eq!(
        resolution
            .loaded
            .iter()
            .map(|module| module.name.as_str())
            .collect::<Vec<_>>(),
        ["sqlsrv", "pdo_sqlsrv"]
    );
    assert_eq!(
        fs::read_to_string(&overlay.join("50-pv-extensions.ini"))?,
        format!(
            "extension={artifact}/lib/php/extensions/sqlsrv.so\nextension={artifact}/lib/php/extensions/pdo_sqlsrv.so\n"
        )
    );

    Ok(())
}

#[test]
fn persisted_php_extension_resolution_rejects_missing_metadata_names() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact = tempdir.path().join("php");
    fs::write_sensitive_file(
        &artifact.join("share/pv/php-extensions.json"),
        r#"
[
  {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"}
]
"#,
    )?;
    fs::write_sensitive_file(&artifact.join("lib/php/extensions/redis.so"), "")?;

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
fn writes_runtime_overlay_for_loaded_php_extensions() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let artifact = tempdir.path().join("php");
    fs::write_sensitive_file(
        &artifact.join("share/pv/php-extensions.json"),
        r#"
[
  {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"},
  {"name":"xdebug","load_kind":"zend_extension","path":"lib/php/extensions/xdebug.so"}
]
"#,
    )?;
    fs::write_sensitive_file(&artifact.join("lib/php/extensions/redis.so"), "")?;
    fs::write_sensitive_file(&artifact.join("lib/php/extensions/xdebug.so"), "")?;
    let resolution = resolve_php_extension_catalogs(
        &["redis".into(), "xdebug".into()],
        read_php_extension_metadata(&artifact, "php")?,
        None,
    );

    let runtime_key = "8.4+redis+xdebug";
    let overlay = ensure_php_runtime_overlay(&paths, runtime_key, &artifact, &resolution.loaded)?;
    let directives = format!(
        "extension={artifact}/lib/php/extensions/redis.so\nzend_extension={artifact}/lib/php/extensions/xdebug.so\n"
    );
    let digest = format!("{:x}", Sha256::digest(directives.as_bytes()));
    let env = php_runtime_environment(&paths, "8.4", runtime_key, &artifact, &resolution.loaded)?;

    assert_eq!(
        overlay,
        paths
            .config()
            .join(format!("php-runtimes/{runtime_key}/{digest}/conf.d"))
    );
    let ini = overlay.join("50-pv-extensions.ini");
    assert_eq!(fs::read_to_string(&ini)?, directives);
    assert_eq!(fs::read_dir_paths(&overlay)?, [ini]);
    assert_eq!(
        env["PHP_INI_SCAN_DIR"],
        format!(
            "{}:{overlay}",
            php_track_environment(&paths, "8.4")?["PHP_INI_SCAN_DIR"]
        )
    );

    Ok(())
}

#[cfg(unix)]
#[test]
fn runtime_overlays_preserve_each_artifact_configuration() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("home"));
    let php = tempdir.path().join("php");
    let frankenphp = tempdir.path().join("frankenphp");
    for artifact in [&php, &frankenphp] {
        fs::write_sensitive_file(
            &artifact.join("share/pv/php-extensions.json"),
            r#"
[
  {"name":"xdebug","load_kind":"zend_extension","path":"lib/php/extensions/xdebug.so"},
  {"name":"redis","load_kind":"extension","path":"lib/php/extensions/redis.so"}
]
"#,
        )?;
        fs::write_sensitive_file(&artifact.join("lib/php/extensions/redis.so"), "")?;
        fs::write_sensitive_file(&artifact.join("lib/php/extensions/xdebug.so"), "")?;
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
