use camino::Utf8Path;
use state::identity::{HOSTNAME_SUFFIX, HostnameError, slugify, validate_hostname};

use crate::{ConfigError, Result};

pub fn normalize_primary_hostname(input: &str) -> Result<String> {
    let original = input.trim();
    if original.is_empty() {
        return Err(ConfigError::InvalidHostname {
            hostname: input.to_string(),
            reason: "hostname must not be empty",
        });
    }

    let trimmed = original.strip_suffix('.').unwrap_or(original);
    let mut hostname = trimmed.to_ascii_lowercase();
    if !hostname.contains('.') {
        hostname.push_str(HOSTNAME_SUFFIX);
    }

    if hostname.contains('*') {
        return Err(ConfigError::InvalidHostname {
            hostname: input.to_string(),
            reason: "wildcard hostnames are not supported",
        });
    }
    validate_hostname(&hostname).map_err(|error| ConfigError::InvalidHostname {
        hostname: input.to_owned(),
        reason: match error {
            HostnameError::Suffix => "hostname must be a bare label or end in `.test`",
            HostnameError::InvalidLabel => {
                "hostname labels must contain only letters, numbers, or interior hyphens"
            }
            error => error.reason(),
        },
    })?;

    Ok(hostname)
}

pub fn hostname_from_project_path(path: &Utf8Path) -> Result<String> {
    let Some(file_name) = path.file_name() else {
        return Err(ConfigError::InvalidHostname {
            hostname: path.to_string(),
            reason: "Project path has no directory name",
        });
    };
    let slug = slugify(file_name);
    if slug.is_empty() {
        return Err(ConfigError::InvalidHostname {
            hostname: file_name.to_string(),
            reason: "Project directory name cannot produce a DNS label",
        });
    }

    normalize_primary_hostname(&slug)
}
