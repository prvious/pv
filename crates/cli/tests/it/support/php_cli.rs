//! PHP and Composer launch the same PHP installations and share the same lock contract.
use camino::{Utf8Path, Utf8PathBuf};
use resources::TargetPlatform;
use resources::testing::{
    FixtureArtifact, manifest_with_resources, single_track, write_php_extensions,
};

use super::resource_cli::{prepare_existing_release, record_installed_artifact};

pub(crate) struct PhpPair {
    track: &'static str,
    pub(crate) php: FixtureArtifact,
    pub(crate) frankenphp: FixtureArtifact,
}

pub(crate) fn php83() -> PhpPair {
    PhpPair::new("8.3", "8.3.24-pv1")
}

pub(crate) fn php84() -> PhpPair {
    PhpPair::new("8.4", "8.4.8-pv1")
}

impl PhpPair {
    pub(crate) fn new(track: &'static str, version: &str) -> Self {
        Self::for_target(track, version, TargetPlatform::DarwinArm64)
    }

    pub(crate) fn for_target(track: &'static str, version: &str, target: TargetPlatform) -> Self {
        let artifact = |name: &str| {
            FixtureArtifact::new(name, version, target.as_str(), &format!("bin/{name}"))
        };
        Self {
            track,
            php: artifact("php"),
            frankenphp: artifact("frankenphp"),
        }
    }

    pub(crate) fn manifest(&self) -> String {
        manifest_with_resources(&[
            single_track("php", self.track, &[&self.php]),
            single_track("frankenphp", self.track, &[&self.frankenphp]),
        ])
    }

    pub(crate) fn prepare(&self, home: &Utf8Path) -> anyhow::Result<()> {
        prepare_existing_release(home, self.track, &self.php)?;
        prepare_existing_release(home, self.track, &self.frankenphp)
    }

    pub(crate) fn record_cli_only(&self, home: &Utf8Path) -> anyhow::Result<Utf8PathBuf> {
        record_installed_artifact(home, self.track, &self.php)
    }

    pub(crate) fn record(&self, home: &Utf8Path) -> anyhow::Result<(Utf8PathBuf, Utf8PathBuf)> {
        Ok((
            self.record_cli_only(home)?,
            record_installed_artifact(home, self.track, &self.frankenphp)?,
        ))
    }

    pub(crate) fn record_with_extensions(
        &self,
        home: &Utf8Path,
        extensions: &[&str],
    ) -> anyhow::Result<Utf8PathBuf> {
        let (standalone, serving) = self.record(home)?;
        write_extension_catalog(&standalone, extensions)?;
        write_extension_catalog(&serving, extensions)?;
        Ok(standalone)
    }
}

pub(crate) fn write_extension_catalog(
    release: &Utf8Path,
    extensions: &[&str],
) -> anyhow::Result<()> {
    write_php_extensions(release, "lib/php/extensions", extensions)?;
    Ok(())
}
