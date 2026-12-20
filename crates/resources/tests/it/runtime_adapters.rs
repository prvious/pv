use std::iter;

use anyhow::Result;
use camino_tempfile::tempdir;
use resources::testing::postgres_support_files;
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
    for target in [
        TargetPlatform::DarwinArm64,
        TargetPlatform::DarwinAmd64,
        TargetPlatform::LinuxAmd64,
        TargetPlatform::LinuxArm64,
        TargetPlatform::WindowsAmd64,
    ] {
        let tempdir = tempdir()?;
        let release = tempdir.path();
        let adapter = ResourceAdapter::for_target("postgres", target)?;
        let (server, initdb) = if target == TargetPlatform::WindowsAmd64 {
            ("bin/postgres.exe", "bin/initdb.exe")
        } else {
            ("bin/postgres", "bin/initdb")
        };
        let executable_path = release.join(server);
        assert_eq!(adapter.executable_path(release), executable_path);
        write_sensitive_file(&executable_path, "postgres executable")?;

        for relative in iter::once(initdb).chain(postgres_support_files(target)) {
            assert!(
                matches!(adapter.validate_installation(release),
                Err(ResourcesError::InvalidArtifactLayout { resource, reason })
                    if resource == "postgres" && reason == format!("missing required file `{relative}`")),
                "{target:?} should require {relative}"
            );
            write_sensitive_file(&release.join(relative), "postgres support file")?;
        }
        adapter.validate_installation(release)?;
    }
    Ok(())
}
