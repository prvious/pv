use std::iter;

use anyhow::Result;
use camino_tempfile::tempdir;
use resources::testing::postgres_support_files;
use resources::{ResourceAdapter, ResourcesError, TargetPlatform};
use state::fs::write_sensitive_file;

#[test]
fn postgres_adapter_validates_pv2_runtime_layout() -> Result<()> {
    for target in [
        TargetPlatform::DarwinArm64,
        TargetPlatform::DarwinAmd64,
        TargetPlatform::LinuxAmd64,
        TargetPlatform::LinuxArm64,
    ] {
        let tempdir = tempdir()?;
        let release = tempdir.path();
        let adapter = ResourceAdapter::for_target("postgres", target)?;
        let executable_path = release.join("bin/postgres");
        assert_eq!(adapter.executable_path(release), executable_path);
        write_sensitive_file(&executable_path, "postgres executable")?;

        for relative in iter::once("bin/initdb").chain(postgres_support_files(target)) {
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
