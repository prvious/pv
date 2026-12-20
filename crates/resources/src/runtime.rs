use camino::{Utf8Path, Utf8PathBuf};

use crate::{ResourceName, ResourcesError, Result, TargetPlatform, registry};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceAdapter {
    resource_name: ResourceName,
    executable_relative_path: Utf8PathBuf,
    required_file_relative_paths: Vec<Utf8PathBuf>,
}

impl ResourceAdapter {
    pub fn for_target(name: &str, target: TargetPlatform) -> Result<Self> {
        if name == "postgres" {
            postgres_adapter(target)
        } else if name == "mysql" && target == TargetPlatform::WindowsAmd64 {
            Ok(runtime_adapter(name, target)?.required_file("share/timezone_posix.sql"))
        } else {
            runtime_adapter(name, target)
        }
    }

    pub fn executable_path(&self, release: &Utf8Path) -> Utf8PathBuf {
        release.join(&self.executable_relative_path)
    }

    fn required_file(mut self, relative_path: impl Into<Utf8PathBuf>) -> Self {
        self.required_file_relative_paths.push(relative_path.into());
        self
    }

    pub fn resource_name(&self) -> &ResourceName {
        &self.resource_name
    }

    pub fn validate_installation(&self, root: &Utf8Path) -> Result<()> {
        let executable_path = self.executable_path(root);
        if pv_fs::path_is_file(&executable_path)? {
            for required_file in &self.required_file_relative_paths {
                if !pv_fs::path_is_file(&root.join(required_file))? {
                    return Err(ResourcesError::InvalidArtifactLayout {
                        resource: self.resource_name.as_str().to_string(),
                        reason: format!("missing required file `{required_file}`"),
                    });
                }
            }

            return Ok(());
        }

        Err(ResourcesError::InvalidArtifactLayout {
            resource: self.resource_name.as_str().to_string(),
            reason: format!("missing executable `{}`", self.executable_relative_path),
        })
    }
}

pub fn php_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("php", TargetPlatform::current()?)
}

pub fn frankenphp_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("frankenphp", TargetPlatform::current()?)
}

pub fn caddy_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("caddy", TargetPlatform::current()?)
}

pub fn composer_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("composer", TargetPlatform::current()?)
}

fn postgres_adapter(target_platform: TargetPlatform) -> Result<ResourceAdapter> {
    let windows = target_platform == TargetPlatform::WindowsAmd64;
    let openssl_dir = if windows { "bin" } else { "lib" };
    let extensions_dir = if windows { "lib" } else { "lib/postgresql" };
    let mut adapter = runtime_adapter("postgres", target_platform)?
        .required_file(if windows {
            "bin/initdb.exe"
        } else {
            "bin/initdb"
        })
        .required_file("share/postgres.bki");
    for library in target_platform.openssl_library_names() {
        adapter = adapter.required_file(format!("{openssl_dir}/{library}"));
    }
    for library in ["pg_trgm", "pgcrypto", "sslinfo"] {
        adapter = adapter.required_file(format!(
            "{extensions_dir}/{library}{}",
            target_platform.shared_library_suffix()
        ));
    }

    if windows {
        adapter = adapter
            .required_file("bin/pg_ctl.exe")
            .required_file("lib/vector.dll")
            .required_file("share/extension/vector.control");
    }
    Ok(adapter
        .required_file("share/extension/pg_trgm.control")
        .required_file("share/extension/pgcrypto.control")
        .required_file("share/extension/sslinfo.control"))
}

fn runtime_adapter(resource_name: &str, target: TargetPlatform) -> Result<ResourceAdapter> {
    let descriptor = registry::resolve_canonical(resource_name)?;
    let mut executable = Utf8PathBuf::from(descriptor.executable);
    if target == TargetPlatform::WindowsAmd64 && resource_name != "composer" {
        executable.set_extension("exe");
    }
    Ok(ResourceAdapter {
        resource_name: ResourceName::new(descriptor.name)?,
        executable_relative_path: executable,
        required_file_relative_paths: Vec::new(),
    })
}
