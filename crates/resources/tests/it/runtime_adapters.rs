use anyhow::{Result, bail};
use camino_tempfile::tempdir;
use resources::{ResourceAdapter, ResourcesError, TargetPlatform};
use state::fs::write_sensitive_file;

#[test]
fn runtime_adapters_validate_expected_executable_layouts() -> Result<()> {
    let tempdir = tempdir()?;
    for (name, executable) in [
        ("php", "bin/php"),
        ("frankenphp", "bin/frankenphp"),
        ("caddy", "bin/caddy"),
        ("composer", "composer.phar"),
        ("mailpit", "bin/mailpit"),
        ("redis", "bin/redis-server"),
        ("rustfs", "bin/rustfs"),
        ("mysql", "bin/mysqld"),
        ("postgres", "bin/postgres"),
    ] {
        let adapter = ResourceAdapter::for_target(name, TargetPlatform::DarwinArm64)?;
        let release = tempdir.path().join(name);
        fs_err::create_dir(&release)?;
        assert!(matches!(adapter.validate_installation(&release),
            Err(ResourcesError::InvalidArtifactLayout { resource, reason })
                if resource == name && reason == format!("missing executable `{executable}`")));
        let executable_path = release.join(executable);
        assert_eq!(adapter.executable_path(&release), executable_path);
        // Postgres also requires initdb and platform libraries, checked below.
        if name != "postgres" {
            write_sensitive_file(&executable_path, "executable")?;
            adapter.validate_installation(&release)?;
        }
    }

    Ok(())
}

#[test]
fn postgres_adapter_validates_pv2_runtime_layout() -> Result<()> {
    for (target, libraries) in [
        (
            TargetPlatform::DarwinArm64,
            [
                "lib/libcrypto.3.dylib",
                "lib/libssl.3.dylib",
                "lib/postgresql/pg_trgm.dylib",
                "lib/postgresql/pgcrypto.dylib",
                "lib/postgresql/sslinfo.dylib",
            ],
        ),
        (
            TargetPlatform::LinuxAmd64,
            [
                "lib/libcrypto.so.3",
                "lib/libssl.so.3",
                "lib/postgresql/pg_trgm.so",
                "lib/postgresql/pgcrypto.so",
                "lib/postgresql/sslinfo.so",
            ],
        ),
    ] {
        let tempdir = tempdir()?;
        let release = tempdir.path();
        let adapter = ResourceAdapter::for_target("postgres", target)?;
        let executable_path = release.join("bin/postgres");
        write_sensitive_file(&executable_path, "postgres executable")?;
        write_sensitive_file(&release.join("bin/initdb"), "postgres initdb")?;
        write_sensitive_file(&release.join("share/postgres.bki"), "postgres catalog")?;
        for relative_path in libraries.into_iter().chain([
            "share/extension/pg_trgm.control",
            "share/extension/pgcrypto.control",
            "share/extension/sslinfo.control",
        ]) {
            write_sensitive_file(&release.join(relative_path), "postgres pv2 support file")?;
        }

        adapter.validate_installation(release)?;

        assert_eq!(adapter.executable_path(release), executable_path);
    }

    Ok(())
}

#[test]
fn postgres_adapter_rejects_missing_initdb_and_support_files() -> Result<()> {
    let tempdir = tempdir()?;
    let release = tempdir.path();
    let adapter = ResourceAdapter::for_target("postgres", TargetPlatform::DarwinArm64)?;
    write_sensitive_file(&release.join("bin/postgres"), "postgres executable")?;
    let missing_initdb = adapter.validate_installation(release);
    write_sensitive_file(&release.join("bin/initdb"), "postgres initdb")?;
    let missing_support_files = adapter.validate_installation(release);

    for (result, expected_reason) in [
        (missing_initdb, "missing required file `bin/initdb`"),
        (
            missing_support_files,
            "missing required file `share/postgres.bki`",
        ),
    ] {
        let Err(ResourcesError::InvalidArtifactLayout { resource, reason }) = result else {
            bail!("expected InvalidArtifactLayout, got {result:?}");
        };

        assert_eq!(resource, "postgres");
        assert_eq!(reason, expected_reason);
    }

    Ok(())
}
