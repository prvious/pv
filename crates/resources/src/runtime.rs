use camino::{Utf8Path, Utf8PathBuf};

use crate::{ResourceName, ResourcesError, Result, TargetPlatform};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceAdapter {
    resource_name: ResourceName,
    executable_relative_path: &'static str,
    required_file_relative_paths: Vec<Utf8PathBuf>,
}

impl ResourceAdapter {
    pub fn executable_path(&self, release: &Utf8Path) -> Utf8PathBuf {
        release.join(self.executable_relative_path)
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
    runtime_adapter("php", "bin/php")
}

pub fn frankenphp_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("frankenphp", "bin/frankenphp")
}

pub fn caddy_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("caddy", "bin/caddy")
}

pub fn composer_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("composer", "composer.phar")
}

pub fn mailpit_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("mailpit", "bin/mailpit")
}

pub fn redis_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("redis", "bin/redis-server")
}

pub fn rustfs_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("rustfs", "bin/rustfs")
}

pub fn mysql_adapter() -> Result<ResourceAdapter> {
    runtime_adapter("mysql", "bin/mysqld")
}

pub fn postgres_adapter(target_platform: TargetPlatform) -> Result<ResourceAdapter> {
    let mut adapter = runtime_adapter("postgres", "bin/postgres")?
        .required_file("bin/initdb")
        .required_file("share/postgres.bki");
    for library in target_platform.openssl_library_names() {
        adapter = adapter.required_file(format!("lib/{library}"));
    }
    for library in ["pg_trgm", "pgcrypto", "sslinfo"] {
        adapter = adapter.required_file(format!(
            "lib/postgresql/{library}{}",
            target_platform.shared_library_suffix()
        ));
    }

    Ok(adapter
        .required_file("share/extension/pg_trgm.control")
        .required_file("share/extension/pgcrypto.control")
        .required_file("share/extension/sslinfo.control"))
}

fn runtime_adapter(
    resource_name: &str,
    executable_relative_path: &'static str,
) -> Result<ResourceAdapter> {
    Ok(ResourceAdapter {
        resource_name: ResourceName::new(resource_name)?,
        executable_relative_path,
        required_file_relative_paths: Vec::new(),
    })
}
