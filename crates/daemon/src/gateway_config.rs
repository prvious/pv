use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use camino::{Utf8Path, Utf8PathBuf};
use state::{PvPaths, fs};

use crate::{CaddyAdminError, CaddyAdminOperation, DaemonError, Result, structured_log};

static CANDIDATE_CONFIG_COUNTER: AtomicU64 = AtomicU64::new(0);
pub(crate) const GATEWAY_HEALTH_HOSTNAME: &str = "pv.test";
pub(crate) const WORKER_HEALTH_HOSTNAME: &str = "pv-worker.localhost";
pub(crate) const HEALTH_PATH: &str = "/__pv/health";
const LOG_ROLL_KEEP: u8 = 5;
const LOG_ROLL_KEEP_FOR: &str = "720h";
const LOG_ROLL_SIZE: &str = "10MiB";

pub(crate) const GATEWAY_HEALTH_RESPONSE: &str = "pv-gateway-health-v2";
/// Caddy serves the Gateway from the listeners the daemon passes it at these descriptors.
pub(crate) const GATEWAY_HTTP_LISTENER: &str = "fd/3";
pub(crate) const GATEWAY_HTTPS_LISTENER: &str = "fd/4";

pub(crate) fn worker_health_response(port: u16) -> String {
    format!("pv-worker-health-v1:{port}")
}

/// PHP routes use a port on the wire and a worker key when recovering a saved route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GatewayUpstream<Worker = u16> {
    Php(Worker),
    Proxy(u16),
}

const LOCAL_TLS: &str = "    tls {
        issuer internal {
            ca local
        }
    }";

pub fn render_gateway_config(
    paths: &PvPaths,
    storage_path: &Utf8Path,
    projects_dir: Option<&Utf8Path>,
) -> Result<String> {
    let admin = admin_endpoint(&paths.gateway_admin_socket())?;
    let error_log = file_log(&paths.gateway_error_log())?;
    let storage = quoted_caddyfile_token(storage_path.as_str())?;
    let certificate = quoted_caddyfile_token(paths.ca_certificate().as_str())?;
    let intermediate = quoted_caddyfile_token(paths.ca_intermediate_certificate().as_str())?;
    let key = quoted_caddyfile_token(paths.ca_intermediate_key().as_str())?;
    let access_log = file_log(&paths.gateway_access_log())?;
    let health = format!(r#"    respond {HEALTH_PATH} "{GATEWAY_HEALTH_RESPONSE}" 200"#);
    let import = project_import(projects_dir)?;

    // Inherited listeners can't serve HTTP/3, and Caddy adds no automatic HTTPS redirect.
    Ok(format!(
        "{{
    admin {admin}
    persist_config off
    skip_install_trust
{error_log}
    storage file_system {{
        root {storage}
    }}
    servers {{
        protocols h1 h2
    }}
    pki {{
        ca local {{
            root {{
                format pem_file
                cert {certificate}
            }}
            intermediate {{
                format pem_file
                cert {intermediate}
                key {key}
            }}
        }}
    }}
}}

http://{GATEWAY_HEALTH_HOSTNAME} {{
    bind {GATEWAY_HTTP_LISTENER}
{access_log}
{health}
}}

https://{GATEWAY_HEALTH_HOSTNAME} {{
    bind {GATEWAY_HTTPS_LISTENER}
{access_log}
{LOCAL_TLS}
{health}
}}

http:// {{
    bind {GATEWAY_HTTP_LISTENER}
{access_log}
    redir https://{{host}}{{uri}} 308
}}
{import}"
    ))
}

pub fn render_php_worker_config(
    admin_socket: &Utf8Path,
    port: u16,
    projects_dir: Option<&Utf8Path>,
) -> Result<String> {
    let admin = admin_endpoint(admin_socket)?;
    let response = worker_health_response(port);
    let import = project_import(projects_dir)?;
    // Caddy answers this route itself, so readiness proves the worker serves this config's port.
    Ok(format!(
        r#"{{
    admin {admin}
    persist_config off
}}

http://{WORKER_HEALTH_HOSTNAME}:{port} {{
    bind 127.0.0.1
    respond {HEALTH_PATH} "{response}" 200
}}
{import}"#
    ))
}

fn project_import(projects_dir: Option<&Utf8Path>) -> Result<String> {
    let Some(dir) = projects_dir else {
        return Ok(String::new());
    };
    let glob = quoted_caddyfile_token(dir.join("*.Caddyfile").as_str())?;
    Ok(format!("\nimport {glob}\n"))
}

pub fn render_gateway_project_config(
    paths: &PvPaths,
    primary_hostname: &str,
    upstream: GatewayUpstream,
) -> Result<String> {
    let sites = gateway_sites(primary_hostname, upstream)?;
    let log = file_log(&paths.gateway_access_log())?;
    let handler = match upstream {
        // An explicit transport lets Caddy close idle worker connections on reload.
        GatewayUpstream::Php(port) => format!(
            "    reverse_proxy 127.0.0.1:{port} {{
        header_up Host {{host}}
        header_up X-Forwarded-Host {{host}}
        transport http {{
            keepalive 2m
        }}
    }}"
        ),
        GatewayUpstream::Proxy(port) => format!(
            r#"    reverse_proxy 127.0.0.1:{port}
    handle_errors 502 {{
        respond "PV could not reach http://127.0.0.1:{port}. Start your app and check that it listens on this address." 502
    }}"#
        ),
    };
    Ok(format!(
        "{sites} {{\n    bind {GATEWAY_HTTPS_LISTENER}\n{log}\n{LOCAL_TLS}\n{handler}\n}}\n"
    ))
}

pub fn render_php_worker_project_config(
    primary_hostname: &str,
    root: &Utf8Path,
    port: u16,
) -> Result<String> {
    render_worker_site(primary_hostname, root, port, None, None)
}

pub(super) fn render_worker_site(
    primary_hostname: &str,
    root: &Utf8Path,
    port: u16,
    profile_project: Option<&str>,
    paths: Option<&PvPaths>,
) -> Result<String> {
    let sites = worker_sites(primary_hostname, port)?;
    let mut matchers = String::new();
    let mut handlers = String::new();
    // An ancestor of ~/.pv (even the home directory) is a valid document
    // root. Match the cleaned URL case-insensitively, before PHP or static
    // routing. Caddy's file_server hide checks case-sensitive disk paths.
    let root = if let Some(paths) = paths {
        // Use the same path for the check and for Caddy. Cleaning '..'
        // before following a symlink can select a different directory.
        let root = fs::canonicalize(root)?;
        // The profile directory may not exist until the first recording.
        let directory = fs::canonicalize(paths.root())?.join("profiles");
        if root.starts_with(&directory) {
            return Ok(format!(
                "{sites} {{\n    bind 127.0.0.1\n    respond 404\n}}\n"
            ));
        }
        if let Ok(relative) = directory.strip_prefix(&root) {
            let exact = quoted_caddyfile_token(&format!("/{relative}"))?;
            let children = quoted_caddyfile_token(&format!("/{relative}/*"))?;
            matchers.push_str(&format!("    @profile_storage path {exact} {children}\n"));
            handlers.push_str("        respond @profile_storage 404\n");
        }
        root
    } else {
        root.to_owned()
    };

    // Each php_server includes its own file_server. Protect both routes even
    // when idle, without changing the filesystem used for PHP's try_files.
    let handlers = if let Some(project) = profile_project {
        let project = quoted_caddyfile_token(project)?;
        format!(
            r#"{matchers}    @capture pv_profile {project}
    route {{
{handlers}        php_server @capture {{
            env PV_SPX_ID {{pv.profile.id}}
            env PV_SPX_INDEX {{pv.profile.index}}
            env PV_SPX_METRICS {{pv.profile.metrics}}
            env PV_SPX_BUILTINS {{pv.profile.builtins}}
            file_server {{
                fs pv_public
            }}
        }}
        php_server {{
            file_server {{
                fs pv_public
            }}
        }}
    }}"#
        )
    } else if handlers.is_empty() {
        "    php_server\n    file_server".to_owned()
    } else {
        format!("{matchers}    route {{\n{handlers}        php_server\n    }}\n    file_server")
    };
    let root = quoted_caddyfile_token(root.as_str())?;
    Ok(format!(
        "{sites} {{\n    bind 127.0.0.1\n    root * {root}\n{handlers}\n}}\n"
    ))
}

// Corrupt text cannot be used for rollback. Missing fragments after a directory
// listing still signal an I/O error, while an absent root is normal on first use.
pub(super) fn read_active_root(path: &Utf8Path) -> pv_fs::Result<Option<String>> {
    Ok(pv_fs::optional(read_active_fragment(path))?.flatten())
}

pub(super) fn read_active_fragment(path: &Utf8Path) -> pv_fs::Result<Option<String>> {
    match fs::read_to_string(path) {
        Err(error) if error.source.kind() == io::ErrorKind::InvalidData => Ok(None),
        result => result.map(Some),
    }
}

pub(super) async fn promote_validated_config_tree(
    paths: &PvPaths,
    path: &Utf8Path,
    candidate_content: &str,
    active_content: &str,
    active_dir: &Utf8Path,
    candidate_dir: &Utf8Path,
    validate: impl AsyncFnOnce(&Utf8Path) -> Result<()>,
) -> Result<PromotedConfigTree> {
    let candidate_path = temporary_config_path(path, "candidate");
    let candidate = ConfigEntry::Root.guard(paths, &candidate_path);
    let previous_root_content = read_active_root(path)?;
    let result = async {
        // The validator reads a temporary root that imports the candidate fragments.
        // Only the replacement below can become active and needs a durable write.
        fs::remove_file_if_exists(&candidate_path)?;
        let mut file = fs::create_new_file(&candidate_path)?;
        fs::secure_sensitive_file(&candidate_path)?;
        file.write_all(candidate_content.as_bytes())
            .map_err(|source| pv_fs::Error::new(&candidate_path, source))?;
        drop(file);
        validate(&candidate_path).await?;
        fs::write_sensitive_file(&candidate_path, active_content)?;
        PromotedConfig::replace(ConfigEntry::Root, path, &candidate_path)
    }
    .await;
    let root = candidate.finish(result)?;
    let fragments = match PromotedConfig::replace(ConfigEntry::Fragments, active_dir, candidate_dir)
    {
        Ok(fragments) => fragments,
        Err(error) => {
            if let Err(restore_error) = root.rollback() {
                return Err(CaddyAdminError::rollback_failed(
                    CaddyAdminOperation::Load,
                    error,
                    restore_error,
                ));
            }

            return Err(error);
        }
    };

    Ok(PromotedConfigTree {
        root,
        fragments,
        previous_root_content,
    })
}

#[derive(Debug)]
pub(crate) struct PromotedConfigTree {
    root: PromotedConfig,
    fragments: PromotedConfig,
    previous_root_content: Option<String>,
}

impl PromotedConfigTree {
    pub(crate) fn previous_root_content(&self) -> Option<&str> {
        if self.fragments.previous_contents_readable {
            self.previous_root_content.as_deref()
        } else {
            None
        }
    }

    pub(crate) fn cleanup(self) -> std::result::Result<(), String> {
        match (self.fragments.cleanup(), self.root.cleanup()) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => {
                Err(format!("failed to remove config backup {error}"))
            }
            (Err(first), Err(second)) => {
                Err(format!("failed to remove config backups {first}; {second}"))
            }
        }
    }

    pub(crate) fn rollback(self) -> Result<()> {
        match (self.fragments.rollback(), self.root.rollback()) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(error), Err(restore_error)) => Err(CaddyAdminError::rollback_failed(
                CaddyAdminOperation::Load,
                error,
                restore_error,
            )),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ConfigEntry {
    Root,
    Fragments,
}

impl ConfigEntry {
    pub(super) fn guard<'a>(
        self,
        paths: &'a PvPaths,
        path: &'a Utf8Path,
    ) -> CandidateConfigGuard<'a> {
        CandidateConfigGuard {
            paths,
            path,
            entry: self,
            armed: true,
        }
    }

    fn remove(self, path: &Utf8Path) -> Result<()> {
        match self {
            Self::Root => fs::remove_file_if_exists(path),
            Self::Fragments => fs::remove_dir_all_if_exists(path).map(drop),
        }
        .map_err(Into::into)
    }
}

#[derive(Debug)]
struct PromotedConfig {
    kind: ConfigEntry,
    active_path: Utf8PathBuf,
    backup_path: Utf8PathBuf,
    active_existed: bool,
    previous_contents_readable: bool,
}

impl PromotedConfig {
    fn replace(
        kind: ConfigEntry,
        active_path: &Utf8Path,
        candidate_path: &Utf8Path,
    ) -> Result<Self> {
        let backup_path = temporary_config_path(active_path, "previous");
        let active_existed = active_path.exists();
        let mut previous_contents_readable = true;
        if active_existed && matches!(kind, ConfigEntry::Fragments) {
            for path in fs::read_dir_paths(active_path)? {
                if !path.as_str().ends_with(".Caddyfile") {
                    continue;
                }
                previous_contents_readable &= read_active_fragment(&path)?.is_some();
            }
        }
        kind.remove(&backup_path)?;
        if active_existed {
            rename_config(active_path, &backup_path)?;
        }
        if let Err(error) = rename_config(candidate_path, active_path) {
            if active_existed && let Err(restore_error) = rename_config(&backup_path, active_path) {
                return Err(CaddyAdminError::rollback_failed(
                    CaddyAdminOperation::Load,
                    error,
                    restore_error,
                ));
            }
            return Err(error);
        }
        Ok(Self {
            kind,
            active_path: active_path.to_owned(),
            backup_path,
            active_existed,
            previous_contents_readable,
        })
    }

    fn cleanup(self) -> std::result::Result<(), String> {
        if self.active_existed {
            self.kind
                .remove(&self.backup_path)
                .map_err(|error| format!("`{}`: {error}", self.backup_path))?;
        }
        Ok(())
    }

    fn rollback(self) -> Result<()> {
        self.kind.remove(&self.active_path)?;
        if self.active_existed {
            rename_config(&self.backup_path, &self.active_path)?;
        }
        Ok(())
    }
}

pub(crate) fn gateway_project_sites_match(
    fragment: &str,
    primary_hostname: &str,
    upstream: GatewayUpstream,
) -> Result<bool> {
    let sites = gateway_sites(primary_hostname, upstream)?;
    Ok(project_sites_match(fragment, &sites))
}

pub(crate) fn worker_project_sites_match(
    fragment: &str,
    primary_hostname: &str,
    port: u16,
) -> Result<bool> {
    let sites = worker_sites(primary_hostname, port)?;
    Ok(project_sites_match(fragment, &sites))
}

fn project_sites_match(fragment: &str, sites: &str) -> bool {
    // Recognise one PV-formatted site block, with four spaces per level of nesting.
    // Comments and bind values do not affect its addresses.
    let mut lines = fragment.lines().filter(|line| {
        let line = line.trim_start();
        !line.is_empty() && !line.starts_with('#')
    });
    if lines.next() != Some(format!("{sites} {{").as_str()) {
        return false;
    }
    let mut indentation = 4;
    for line in lines.by_ref() {
        let directive = line.trim_start();
        if directive == "}" {
            indentation -= 4;
        }
        if line.len() - directive.len() != indentation {
            return false;
        }
        if indentation == 0 {
            return lines.next().is_none();
        }
        if directive == "}" {
            continue;
        }
        let (directive, opens_block) = directive
            .strip_suffix(" {")
            .map_or((directive, false), |directive| (directive, true));
        if !project_directive_has_rendered_shape(directive) {
            return false;
        }
        if opens_block {
            indentation += 4;
        }
    }
    false
}

fn project_directive_has_rendered_shape(directive: &str) -> bool {
    if directive.starts_with('}') {
        return false;
    }
    // Rendered paths and response strings can contain literal comment and brace characters.
    let mut quoted = false;
    let mut characters = directive.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        match character {
            '\\' if quoted => {
                characters.next();
            }
            '"' => quoted = !quoted,
            '#' if !quoted => return false,
            '{' | '}'
                if !quoted
                    && (index == 0 || directive[..index].ends_with(char::is_whitespace))
                    && characters
                        .peek()
                        .is_none_or(|(_, next)| next.is_whitespace()) =>
            {
                return false;
            }
            _ => {}
        }
    }
    !quoted
}

fn gateway_sites(primary: &str, upstream: GatewayUpstream) -> Result<String> {
    let (primary, wildcard) = project_site_hostnames(primary)?;
    Ok(match upstream {
        GatewayUpstream::Php(_) => format!("{primary}, {wildcard}"),
        GatewayUpstream::Proxy(_) => primary.to_owned(),
    })
}

fn worker_sites(primary: &str, port: u16) -> Result<String> {
    let (primary, wildcard) = project_site_hostnames(primary)?;
    Ok(format!("http://{primary}:{port}, http://{wildcard}:{port}"))
}

fn project_site_hostnames(primary_hostname: &str) -> Result<(&str, String)> {
    if primary_hostname.is_empty() {
        return Err(DaemonError::unexpected(
            "gateway config requires a primary hostname per route",
        ));
    }

    // Caddy orders site blocks with a `*` after exact ones and longest host first, so a
    // Project linked as `<label>.<primary>` always wins over this one-label wildcard.
    Ok((primary_hostname, format!("*.{primary_hostname}")))
}

fn quoted_caddyfile_token(value: &str) -> Result<String> {
    if value.chars().any(char::is_control) {
        return Err(DaemonError::unexpected(format!(
            "Caddyfile token contains a control character: {value:?}"
        )));
    }

    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");

    Ok(format!("\"{escaped}\""))
}

fn file_log(path: &Utf8Path) -> Result<String> {
    let path = quoted_caddyfile_token(path.as_str())?;
    Ok(format!(
        "    log {{
        output file {path} {{
            roll_size {LOG_ROLL_SIZE}
            roll_uncompressed
            roll_keep {LOG_ROLL_KEEP}
            roll_keep_for {LOG_ROLL_KEEP_FOR}
        }}
        format json
    }}"
    ))
}

fn admin_endpoint(path: &Utf8Path) -> Result<String> {
    quoted_caddyfile_token(&format!("unix/{path}|0600"))
}

fn temporary_config_path(path: &Utf8Path, kind: &str) -> Utf8PathBuf {
    let file_name = path.file_name().unwrap_or("config");
    let process_id = std::process::id();
    let counter = CANDIDATE_CONFIG_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!("{file_name}.{kind}.{process_id}.{counter}.tmp"))
}

/// A successful promotion moves the candidate into place. On error remove it now so
/// the caller sees cleanup failures. Drop covers cancellation and retries failed cleanup.
pub(super) struct CandidateConfigGuard<'a> {
    paths: &'a PvPaths,
    path: &'a Utf8Path,
    entry: ConfigEntry,
    armed: bool,
}

impl CandidateConfigGuard<'_> {
    pub(super) fn finish<T>(mut self, result: Result<T>) -> Result<T> {
        if result.is_err()
            && let Err(cleanup) = self.entry.remove(self.path)
        {
            let runtime = match self.entry {
                ConfigEntry::Root => format!("candidate config `{}`", self.path),
                ConfigEntry::Fragments => self.path.to_string(),
            };
            return result.map_err(|source| DaemonError::RuntimeCleanupFailed {
                runtime,
                source: Box::new(source),
                cleanup: Box::new(cleanup),
            });
        }
        self.armed = false;
        result
    }
}

impl Drop for CandidateConfigGuard<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Err(error) = self.entry.remove(self.path)
            && matches!(self.entry, ConfigEntry::Fragments)
        {
            structured_log::runtime_config_cleanup_failed(
                self.paths,
                &format!("candidate config directory `{}`", self.path),
                &error.to_string(),
            );
        }
    }
}

fn rename_config(from: &Utf8Path, to: &Utf8Path) -> Result<()> {
    pv_fs::rename(from, to).map_err(|error| error.source.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    use state::testing::test_home;

    #[tokio::test]
    async fn cleanup_attempts_root_and_fragment_backups_independently()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        for (root_fails, fragments_fail) in [(false, true), (true, false), (true, true)] {
            let (tempdir, paths) = test_home()?;
            let root_config = tempdir.path().join("Caddyfile");
            let active_dir = tempdir.path().join("active-fragments");
            let candidate_dir = tempdir.path().join("candidate-fragments");
            fs_err::create_dir_all(&active_dir)?;
            fs_err::create_dir_all(&candidate_dir)?;
            state::fs::write_sensitive_file(&root_config, "previous\n")?;
            state::fs::write_sensitive_file(&active_dir.join("project.Caddyfile"), "old\n")?;
            state::fs::write_sensitive_file(&candidate_dir.join("project.Caddyfile"), "new\n")?;

            let promoted = promote_validated_config_tree(
                &paths,
                &root_config,
                "candidate\n",
                "candidate\n",
                &active_dir,
                &candidate_dir,
                async |_| Ok(()),
            )
            .await?;
            let root_backup_path = promoted.root.backup_path.clone();
            let fragment_backup_path = promoted.fragments.backup_path.clone();
            if root_fails {
                state::fs::remove_file(&root_backup_path)?;
                fs_err::create_dir(&root_backup_path)?;
            }
            if fragments_fail {
                pv_fs::set_mode(&fragment_backup_path, 0o500)?;
            }

            let cleanup_result = promoted.cleanup();
            if fragments_fail {
                pv_fs::set_mode(&fragment_backup_path, 0o700)?;
            }
            let error = cleanup_result.unwrap_err();
            for (path, failed) in [
                (root_backup_path, root_fails),
                (fragment_backup_path, fragments_fail),
            ] {
                assert_eq!(error.contains(&format!("`{path}`")), failed, "{error}");
                assert_eq!(path.exists(), failed);
            }
            assert_eq!(state::fs::read_to_string(&root_config)?, "candidate\n");
            assert_eq!(
                state::fs::read_to_string(&active_dir.join("project.Caddyfile"))?,
                "new\n"
            );
        }

        Ok(())
    }
}
