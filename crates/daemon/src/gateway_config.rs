use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use camino::{Utf8Path, Utf8PathBuf};
use state::{StateError, fs};
use thiserror::Error;

use crate::{CaddyAdminError, CaddyAdminOperation, DaemonError};

static CANDIDATE_CONFIG_COUNTER: AtomicU64 = AtomicU64::new(0);
pub(crate) const GATEWAY_HEALTH_HOSTNAME: &str = "pv-gateway.localhost";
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GatewayConfigInput {
    pub admin_socket_path: Utf8PathBuf,
    pub ca_certificate_path: Utf8PathBuf,
    pub ca_private_key_path: Utf8PathBuf,
    pub storage_path: Utf8PathBuf,
    pub access_log_path: Utf8PathBuf,
    pub error_log_path: Utf8PathBuf,
    pub projects_config_glob: Utf8PathBuf,
    pub import_project_configs: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GatewayProjectRoute {
    pub id: String,
    pub render_config: bool,
    pub primary_hostname: String,
    pub upstream: GatewayUpstream,
    pub access_log_path: Utf8PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GatewayUpstream {
    Php(u16),
    Proxy(u16),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhpWorkerConfigInput {
    pub php_track: String,
    pub port: u16,
    pub admin_socket_path: Utf8PathBuf,
    pub projects_config_glob: Utf8PathBuf,
    pub projects: Vec<PhpWorkerProject>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhpWorkerProject {
    pub primary_hostname: String,
    pub project_root: Utf8PathBuf,
    pub root: Utf8PathBuf,
}

pub fn render_gateway_config(input: &GatewayConfigInput) -> Result<String, DaemonError> {
    let mut output = String::new();
    output.push_str("{\n");
    append_admin_socket(&mut output, &input.admin_socket_path)?;
    output.push_str("    persist_config off\n");
    output.push_str("    skip_install_trust\n");
    append_file_log(&mut output, "    ", input.error_log_path.as_str())?;
    output.push_str("    storage file_system {\n");
    output.push_str(&format!(
        "        root {}\n",
        quoted_caddyfile_token(input.storage_path.as_str())?
    ));
    output.push_str("    }\n");
    // HTTP/3 can't use an inherited listener.
    output.push_str("    servers {\n");
    output.push_str("        protocols h1 h2\n");
    output.push_str("    }\n");
    output.push_str("    pki {\n");
    output.push_str("        ca local {\n");
    output.push_str("            root {\n");
    output.push_str("                format pem_file\n");
    output.push_str(&format!(
        "                cert {}\n",
        quoted_caddyfile_token(input.ca_certificate_path.as_str())?
    ));
    output.push_str(&format!(
        "                key {}\n",
        quoted_caddyfile_token(input.ca_private_key_path.as_str())?
    ));
    output.push_str("            }\n");
    output.push_str("        }\n");
    output.push_str("    }\n");
    output.push_str("}\n");
    output.push_str(&format!(
        "\nhttp://{GATEWAY_HEALTH_HOSTNAME} {{\n    bind {GATEWAY_HTTP_LISTENER}\n"
    ));
    append_file_log(&mut output, "    ", input.access_log_path.as_str())?;
    output.push_str(&format!(
        "    respond {HEALTH_PATH} \"{GATEWAY_HEALTH_RESPONSE}\" 200\n}}\n"
    ));
    output.push_str(&format!(
        "\nhttps://{GATEWAY_HEALTH_HOSTNAME} {{\n    bind {GATEWAY_HTTPS_LISTENER}\n"
    ));
    append_file_log(&mut output, "    ", input.access_log_path.as_str())?;
    output.push_str("    tls {\n");
    output.push_str("        issuer internal {\n");
    output.push_str("            ca local\n");
    output.push_str("        }\n");
    output.push_str("    }\n");
    output.push_str(&format!(
        "    respond {HEALTH_PATH} \"{GATEWAY_HEALTH_RESPONSE}\" 200\n}}\n"
    ));
    // Caddy adds no HTTP-to-HTTPS redirect for inherited listeners, so the Gateway has its own.
    output.push_str(&format!("\nhttp:// {{\n    bind {GATEWAY_HTTP_LISTENER}\n"));
    append_file_log(&mut output, "    ", input.access_log_path.as_str())?;
    output.push_str("    redir https://{host}{uri} 308\n}\n");

    if input.import_project_configs {
        output.push('\n');
        output.push_str(&format!(
            "import {}\n",
            quoted_caddyfile_token(input.projects_config_glob.as_str())?
        ));
    }

    Ok(output)
}

pub fn render_php_worker_config(input: &PhpWorkerConfigInput) -> Result<String, DaemonError> {
    let mut output = String::new();
    output.push_str("{\n");
    append_admin_socket(&mut output, &input.admin_socket_path)?;
    output.push_str("    persist_config off\n");
    output.push_str("}\n");
    // Caddy answers this route itself, so readiness proves the worker serves this config's port.
    output.push_str(&format!(
        "\nhttp://{WORKER_HEALTH_HOSTNAME}:{} {{\n    bind 127.0.0.1\n    respond {HEALTH_PATH} \"{}\" 200\n}}\n",
        input.port,
        worker_health_response(input.port)
    ));
    if !input.projects.is_empty() {
        output.push('\n');
        output.push_str(&format!(
            "import {}\n",
            quoted_caddyfile_token(input.projects_config_glob.as_str())?
        ));
    }

    Ok(output)
}

pub fn render_gateway_project_config(route: &GatewayProjectRoute) -> Result<String, DaemonError> {
    let mut output = String::new();

    let hostnames = comma_separated_gateway_sites(&route.primary_hostname, route.upstream)?;
    let port = match route.upstream {
        GatewayUpstream::Php(port) | GatewayUpstream::Proxy(port) => port,
    };
    output.push_str(&format!("{hostnames} {{\n"));
    output.push_str(&format!("    bind {GATEWAY_HTTPS_LISTENER}\n"));
    append_file_log(&mut output, "    ", route.access_log_path.as_str())?;
    output.push_str("    tls {\n");
    output.push_str("        issuer internal {\n");
    output.push_str("            ca local\n");
    output.push_str("        }\n");
    output.push_str("    }\n");
    match route.upstream {
        GatewayUpstream::Php(_) => {
            output.push_str(&format!("    reverse_proxy 127.0.0.1:{port} {{\n"));
            output.push_str("        header_up Host {host}\n");
            output.push_str("        header_up X-Forwarded-Host {host}\n");
            // An explicit transport lets Caddy close idle worker connections on reload.
            output.push_str("        transport http {\n");
            output.push_str("            keepalive 2m\n");
            output.push_str("        }\n");
            output.push_str("    }\n");
        }
        GatewayUpstream::Proxy(_) => {
            output.push_str(&format!(
                "    reverse_proxy 127.0.0.1:{port}\n    handle_errors 502 {{\n        respond \"PV could not reach http://127.0.0.1:{port}. Start your app and check that it listens on this address.\" 502\n    }}\n"
            ));
        }
    }
    output.push_str("}\n");

    Ok(output)
}

pub fn render_php_worker_project_config(
    project: &PhpWorkerProject,
    port: u16,
) -> Result<String, DaemonError> {
    let mut output = String::new();

    output.push_str(&format!(
        "{} {{\n",
        comma_separated_worker_sites(&project.primary_hostname, port)?
    ));
    output.push_str("    bind 127.0.0.1\n");
    output.push_str(&format!(
        "    root * {}\n",
        quoted_caddyfile_token(project.root.as_str())?
    ));
    output.push_str("    php_server\n");
    output.push_str("    file_server\n");
    output.push_str("}\n");

    Ok(output)
}

pub(crate) async fn promote_validated_config_tree_async<Validate, Validation, Promote>(
    path: &Utf8Path,
    candidate_content: &str,
    active_content: &str,
    validate: Validate,
    promote_fragments: Promote,
) -> Result<PromotedConfigTree, DaemonError>
where
    Validate: FnOnce(Utf8PathBuf) -> Validation,
    Validation: Future<Output = Result<(), DaemonError>>,
    Promote: FnOnce() -> Result<PromotedConfigDir, DaemonError>,
{
    let candidate_path = candidate_path_for(path);
    let mut candidate = CandidateConfigGuard::new(candidate_path.clone());
    let previous_root_content = match fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(StateError::Filesystem { source, .. })
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            None
        }
        Err(error) => return Err(error.into()),
    };
    if let Err(error) = write_candidate_config(&candidate_path, candidate_content) {
        return Err(candidate.preserve_error(error));
    }

    if let Err(error) = validate(candidate_path.clone()).await {
        return Err(candidate.preserve_error(error));
    }

    if let Err(error) = write_candidate_config(&candidate_path, active_content) {
        return Err(candidate.preserve_error(error));
    }
    let root = match promote_config_file(path, &candidate_path) {
        Ok(root) => {
            candidate.disarm();
            root
        }
        Err(error) => return Err(candidate.preserve_error(error)),
    };
    let fragments = match promote_fragments() {
        Ok(fragments) => fragments,
        Err(error) => {
            if let Err(restore_error) = root.rollback() {
                return Err(rollback_failed_error(error, restore_error));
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
    root: PromotedConfigFile,
    fragments: PromotedConfigDir,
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

    pub(crate) fn cleanup(self) -> Result<(), ConfigBackupCleanupError> {
        let fragment_backup_path = self.fragments.backup_dir.clone();
        let root_backup_path = self.root.backup_path.clone();
        let fragment_cleanup = self.fragments.cleanup();
        let root_cleanup = self.root.cleanup();

        match (fragment_cleanup, root_cleanup) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(source), Ok(())) => Err(ConfigBackupCleanupError::Backup {
                path: fragment_backup_path,
                source: Box::new(source),
            }),
            (Ok(()), Err(source)) => Err(ConfigBackupCleanupError::Backup {
                path: root_backup_path,
                source: Box::new(source),
            }),
            (Err(first_error), Err(second_error)) => Err(ConfigBackupCleanupError::Multiple {
                first_path: fragment_backup_path,
                first_error: Box::new(first_error),
                second_path: root_backup_path,
                second_error: Box::new(second_error),
            }),
        }
    }

    pub(crate) fn rollback(self) -> Result<(), DaemonError> {
        let fragments = self.fragments.rollback();
        let root = self.root.rollback();

        match (fragments, root) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(error), Err(restore_error)) => Err(rollback_failed_error(error, restore_error)),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum ConfigBackupCleanupError {
    #[error("failed to remove config backup `{path}`: {source}")]
    Backup {
        path: Utf8PathBuf,
        #[source]
        source: Box<DaemonError>,
    },

    #[error(
        "failed to remove config backups `{first_path}`: {first_error}; `{second_path}`: {second_error}"
    )]
    Multiple {
        first_path: Utf8PathBuf,
        first_error: Box<DaemonError>,
        second_path: Utf8PathBuf,
        second_error: Box<DaemonError>,
    },
}

#[derive(Debug)]
struct PromotedConfigFile {
    active_path: Utf8PathBuf,
    backup_path: Utf8PathBuf,
    active_existed: bool,
}

impl PromotedConfigFile {
    fn cleanup(self) -> Result<(), DaemonError> {
        if self.active_existed {
            delete_optional_config(&self.backup_path)?;
        }

        Ok(())
    }

    fn rollback(self) -> Result<(), DaemonError> {
        delete_optional_config(&self.active_path)?;
        if self.active_existed {
            rename_candidate_config(&self.backup_path, &self.active_path)?;
        }

        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct PromotedConfigDir {
    active_dir: Utf8PathBuf,
    backup_dir: Utf8PathBuf,
    active_existed: bool,
    previous_contents_readable: bool,
}

impl PromotedConfigDir {
    fn cleanup(self) -> Result<(), DaemonError> {
        if self.active_existed {
            delete_optional_dir(&self.backup_dir)?;
        }

        Ok(())
    }

    fn rollback(self) -> Result<(), DaemonError> {
        delete_optional_dir(&self.active_dir)?;
        if self.active_existed {
            rename_config_dir(&self.backup_dir, &self.active_dir)?;
        }

        Ok(())
    }
}

pub(crate) fn promote_validated_config(
    path: &Utf8Path,
    content: &str,
    validate: impl FnOnce(&Utf8Path) -> Result<(), DaemonError>,
) -> Result<(), DaemonError> {
    let candidate_path = candidate_path_for(path);
    let mut candidate = CandidateConfigGuard::new(candidate_path.clone());
    if let Err(error) = write_candidate_config(&candidate_path, content) {
        return Err(candidate.preserve_error(error));
    }

    if let Err(error) = validate(&candidate_path) {
        return Err(candidate.preserve_error(error));
    }

    if let Err(error) = rename_candidate_config(&candidate_path, path) {
        return Err(candidate.preserve_error(error));
    }
    candidate.disarm();

    Ok(())
}

pub(crate) fn gateway_project_sites_match(
    fragment: &str,
    primary_hostname: &str,
    upstream: GatewayUpstream,
) -> Result<bool, DaemonError> {
    let sites = comma_separated_gateway_sites(primary_hostname, upstream)?;
    Ok(project_sites_match(fragment, &sites))
}

pub(crate) fn worker_project_sites_match(
    fragment: &str,
    primary_hostname: &str,
    port: u16,
) -> Result<bool, DaemonError> {
    let sites = comma_separated_worker_sites(primary_hostname, port)?;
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

fn comma_separated_gateway_sites(
    primary_hostname: &str,
    upstream: GatewayUpstream,
) -> Result<String, DaemonError> {
    let [primary, wildcard] = project_site_hostnames(primary_hostname)?;
    Ok(match upstream {
        GatewayUpstream::Php(_) => format!("{primary}, {wildcard}"),
        GatewayUpstream::Proxy(_) => primary,
    })
}

fn comma_separated_worker_sites(primary_hostname: &str, port: u16) -> Result<String, DaemonError> {
    let sites = project_site_hostnames(primary_hostname)?
        .map(|hostname| format!("http://{hostname}:{port}"));

    Ok(sites.join(", "))
}

fn project_site_hostnames(primary_hostname: &str) -> Result<[String; 2], DaemonError> {
    if primary_hostname.is_empty() {
        return Err(DaemonError::UnexpectedProtocolResponse {
            reason: "gateway config requires a primary hostname per route".to_owned(),
        });
    }

    // Caddy orders site blocks with a `*` after exact ones and longest host first, so a
    // Project linked as `<label>.<primary>` always wins over this one-label wildcard.
    Ok([primary_hostname.to_owned(), format!("*.{primary_hostname}")])
}

fn quoted_caddyfile_token(value: &str) -> Result<String, DaemonError> {
    if value.chars().any(char::is_control) {
        return Err(DaemonError::UnexpectedProtocolResponse {
            reason: format!("Caddyfile token contains a control character: {value:?}"),
        });
    }

    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");

    Ok(format!("\"{escaped}\""))
}

fn append_file_log(output: &mut String, indentation: &str, path: &str) -> Result<(), DaemonError> {
    let path = quoted_caddyfile_token(path)?;
    output.push_str(&format!(
        "{indentation}log {{\n{indentation}    output file {path} {{\n{indentation}        roll_size {LOG_ROLL_SIZE}\n{indentation}        roll_uncompressed\n{indentation}        roll_keep {LOG_ROLL_KEEP}\n{indentation}        roll_keep_for {LOG_ROLL_KEEP_FOR}\n{indentation}    }}\n{indentation}    format json\n{indentation}}}\n"
    ));

    Ok(())
}

fn append_admin_socket(output: &mut String, path: &Utf8Path) -> Result<(), DaemonError> {
    let endpoint = format!("unix/{}|0600", path.as_str());
    output.push_str(&format!(
        "    admin {}\n",
        quoted_caddyfile_token(&endpoint)?
    ));

    Ok(())
}

fn candidate_path_for(path: &Utf8Path) -> Utf8PathBuf {
    let file_name = path.file_name().unwrap_or("config");
    let process_id = std::process::id();
    let counter = CANDIDATE_CONFIG_COUNTER.fetch_add(1, Ordering::Relaxed);

    path.with_file_name(format!("{file_name}.candidate.{process_id}.{counter}.tmp"))
}

struct CandidateConfigGuard {
    path: Utf8PathBuf,
    armed: bool,
}

impl CandidateConfigGuard {
    fn new(path: Utf8PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn preserve_error(mut self, error: DaemonError) -> DaemonError {
        match delete_optional_config(&self.path) {
            Ok(()) => {
                self.disarm();
                error
            }
            Err(cleanup) => DaemonError::RuntimeCleanupFailed {
                runtime: format!("candidate config `{}`", self.path),
                source: Box::new(error),
                cleanup: Box::new(cleanup),
            },
        }
    }
}

impl Drop for CandidateConfigGuard {
    fn drop(&mut self) {
        if self.armed {
            let _cleanup_result = delete_optional_config(&self.path);
        }
    }
}

fn backup_path_for(path: &Utf8Path) -> Utf8PathBuf {
    let file_name = path.file_name().unwrap_or("config");
    let process_id = std::process::id();
    let counter = CANDIDATE_CONFIG_COUNTER.fetch_add(1, Ordering::Relaxed);

    path.with_file_name(format!("{file_name}.previous.{process_id}.{counter}.tmp"))
}

fn write_candidate_config(path: &Utf8Path, content: &str) -> Result<(), DaemonError> {
    fs::write_sensitive_file(path, content)?;

    Ok(())
}

fn promote_config_file(
    active_path: &Utf8Path,
    candidate_path: &Utf8Path,
) -> Result<PromotedConfigFile, DaemonError> {
    let backup_path = backup_path_for(active_path);
    let active_existed = active_path.exists();
    delete_optional_config(&backup_path)?;
    if active_existed {
        rename_candidate_config(active_path, &backup_path)?;
    }

    if let Err(error) = rename_candidate_config(candidate_path, active_path) {
        if active_existed
            && let Err(restore_error) = rename_candidate_config(&backup_path, active_path)
        {
            return Err(rollback_failed_error(error, restore_error));
        }

        return Err(error);
    }

    Ok(PromotedConfigFile {
        active_path: active_path.to_path_buf(),
        backup_path,
        active_existed,
    })
}

pub(crate) fn promote_config_dir(
    active_dir: &Utf8Path,
    candidate_dir: &Utf8Path,
) -> Result<PromotedConfigDir, DaemonError> {
    let backup_dir = backup_path_for(active_dir);
    let active_existed = active_dir.exists();
    let mut previous_contents_readable = true;
    if active_existed {
        for path in fs::read_dir_paths(active_dir)? {
            if !path.as_str().ends_with(".Caddyfile") {
                continue;
            }
            match fs::read_to_string(&path) {
                Ok(_content) => {}
                Err(StateError::Filesystem { source, .. })
                    if source.kind() == io::ErrorKind::InvalidData =>
                {
                    previous_contents_readable = false;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    delete_optional_dir(&backup_dir)?;
    if active_existed {
        rename_config_dir(active_dir, &backup_dir)?;
    }

    if let Err(error) = rename_config_dir(candidate_dir, active_dir) {
        if active_existed && let Err(restore_error) = rename_config_dir(&backup_dir, active_dir) {
            return Err(rollback_failed_error(error, restore_error));
        }

        return Err(error);
    }

    Ok(PromotedConfigDir {
        active_dir: active_dir.to_path_buf(),
        backup_dir,
        active_existed,
        previous_contents_readable,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon gateway config promotion owns direct candidate file replacement"
)]
fn rename_candidate_config(from: &Utf8Path, to: &Utf8Path) -> Result<(), DaemonError> {
    std::fs::rename(from, to)?;

    Ok(())
}

fn delete_optional_config(path: &Utf8Path) -> Result<(), DaemonError> {
    match fs::delete_file(path) {
        Ok(()) => Ok(()),
        Err(state::StateError::Filesystem { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon gateway config promotion owns direct candidate directory replacement"
)]
fn rename_config_dir(from: &Utf8Path, to: &Utf8Path) -> Result<(), DaemonError> {
    std::fs::rename(from, to)?;

    Ok(())
}

fn delete_optional_dir(path: &Utf8Path) -> Result<(), DaemonError> {
    match fs::delete_dir_all(path) {
        Ok(()) => Ok(()),
        Err(state::StateError::Filesystem { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn rollback_failed_error(original: DaemonError, rollback: DaemonError) -> DaemonError {
    DaemonError::CaddyAdmin(CaddyAdminError::rollback_failed(
        daemon_error_as_caddy_admin(original, CaddyAdminOperation::Load),
        daemon_error_as_caddy_admin(rollback, CaddyAdminOperation::Rollback),
    ))
}

fn daemon_error_as_caddy_admin(
    error: DaemonError,
    operation: CaddyAdminOperation,
) -> CaddyAdminError {
    match error {
        DaemonError::CaddyAdmin(error) => error,
        error => CaddyAdminError::TaskFailed {
            operation,
            reason: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use camino_tempfile::tempdir;

    #[cfg(unix)]
    #[tokio::test]
    async fn cleanup_attempts_root_and_fragment_backups_independently()
    -> Result<(), Box<dyn std::error::Error>> {
        for root_delete_fails in [false, true] {
            let tempdir = tempdir()?;
            let root_config = tempdir.path().join("Caddyfile");
            let active_dir = tempdir.path().join("active-fragments");
            let candidate_dir = tempdir.path().join("candidate-fragments");
            create_dir_all(&active_dir)?;
            create_dir_all(&candidate_dir)?;
            state::fs::write_sensitive_file(&root_config, "previous\n")?;
            state::fs::write_sensitive_file(&active_dir.join("project.Caddyfile"), "old\n")?;
            state::fs::write_sensitive_file(&candidate_dir.join("project.Caddyfile"), "new\n")?;

            let promoted = promote_validated_config_tree_async(
                &root_config,
                "candidate\n",
                "candidate\n",
                |_candidate_path| async { Ok(()) },
                || promote_config_dir(&active_dir, &candidate_dir),
            )
            .await?;
            let root_backup_path = promoted.root.backup_path.clone();
            let fragment_backup_path = promoted.fragments.backup_dir.clone();
            let (failed_path, cleaned_path) = if root_delete_fails {
                state::fs::delete_file(&root_backup_path)?;
                create_dir(&root_backup_path)?;
                (&root_backup_path, &fragment_backup_path)
            } else {
                rustix::fs::chmod(
                    fragment_backup_path.as_std_path(),
                    rustix::fs::Mode::from_raw_mode(0o500),
                )?;
                (&fragment_backup_path, &root_backup_path)
            };

            let cleanup_result = promoted.cleanup();
            if !root_delete_fails {
                rustix::fs::chmod(
                    fragment_backup_path.as_std_path(),
                    rustix::fs::Mode::from_raw_mode(0o700),
                )?;
            }
            let Err(cleanup_error) = cleanup_result else {
                return Err(format!("cleanup of {failed_path} must fail").into());
            };

            assert!(matches!(
                cleanup_error,
                ConfigBackupCleanupError::Backup { path, .. } if path == *failed_path
            ));
            assert!(failed_path.exists());
            assert!(!cleaned_path.exists());
            assert_eq!(state::fs::read_to_string(&root_config)?, "candidate\n");
            assert_eq!(
                state::fs::read_to_string(&active_dir.join("project.Caddyfile"))?,
                "new\n"
            );
        }

        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture blocks root config rollback by replacing the file with a directory"
    )]
    fn create_dir(path: &Utf8Path) -> Result<(), DaemonError> {
        std::fs::create_dir(path)?;

        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates the candidate fragment tree"
    )]
    fn create_dir_all(path: &Utf8Path) -> Result<(), DaemonError> {
        std::fs::create_dir_all(path)?;

        Ok(())
    }
}
