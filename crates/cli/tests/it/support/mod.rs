pub(crate) mod daemon_fixture;
#[cfg(target_os = "macos")]
pub(crate) mod diagnostics;
mod environment;
pub(crate) mod php_cli;
pub(crate) mod prompts;
pub(crate) mod resource_cli;
#[cfg(target_os = "macos")]
pub(crate) mod runtime;

use std::process::ExitCode;

use camino::Utf8Path;
use cli::{Environment, run_with_environment};
pub(crate) use environment::{TestEnvironment, cli_home};
use insta::Settings;
use platform::{KeychainCertificate, KeychainTrustResult, LocalCaMetadata, PlatformError};
#[cfg(target_os = "macos")]
use state::{
    Database, ProjectRecord, WorktreeDiscoveryIssue, WorktreeDiscoveryIssueKind,
    WorktreeDiscoveryStatus,
};

#[cfg(target_os = "macos")]
#[expect(
    clippy::disallowed_types,
    reason = "CLI integration tests execute installed shims and spawn unrelated processes for stop checks"
)]
pub(crate) type TestCommand = std::process::Command;

#[cfg(target_os = "macos")]
pub(crate) fn seed_worktree_discovery(
    database: &mut Database,
    project: &ProjectRecord,
    status: WorktreeDiscoveryStatus,
) -> anyhow::Result<()> {
    let registrations = project.path.join(".git/worktrees");
    let entries = match status {
        WorktreeDiscoveryStatus::Partial => vec![
            (
                registrations.join("old-a"),
                WorktreeDiscoveryIssueKind::GitdirMissing,
                None,
            ),
            (
                registrations.join("old-b"),
                WorktreeDiscoveryIssueKind::InvalidPvId,
                None,
            ),
            (
                registrations.join("old-c"),
                WorktreeDiscoveryIssueKind::CheckoutUnreadable,
                Some(project.path.join("worktrees/unreadable-checkout")),
            ),
            (
                registrations.join("old-d"),
                WorktreeDiscoveryIssueKind::GitdirUnreadable,
                None,
            ),
        ],
        WorktreeDiscoveryStatus::Blocked => {
            vec![(
                registrations,
                WorktreeDiscoveryIssueKind::RegistrationDirectoryUnreadable,
                None,
            )]
        }
    };
    let recorded = database.record_worktree_discovery(
        &project.id,
        &project.path,
        status,
        entries
            .into_iter()
            .map(|(entry_dir, kind, worktree_path)| WorktreeDiscoveryIssue {
                kind,
                entry_dir,
                worktree_path,
                worktree_id: None,
            })
            .collect(),
    )?;
    anyhow::ensure!(recorded);
    Ok(())
}

/// What `pv` printed and returned. The app version reads `<version>`, so
/// snapshots don't change with every release.
#[derive(Debug)]
pub(crate) struct RunOutput {
    pub(crate) exit_code: ExitCode,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// The daemon's host for a test: two test ports for the Gateway instead of ports 80 and 443.
pub(crate) fn test_host() -> anyhow::Result<daemon::HostIntegration> {
    let [http_port, https_port] = pv_fake::ports()?;

    Ok(daemon::HostIntegration {
        gateway_listeners: platform::GatewayListenerSource::Bind {
            http_port,
            https_port,
        },
        dns_repair: daemon::DnsRepair::Off,
        #[cfg(target_os = "macos")]
        openssl_ca: None,
    })
}

pub(crate) fn run_pv(args: &[&str], environment: &impl Environment) -> anyhow::Result<RunOutput> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let args = std::iter::once("pv").chain(args.iter().copied());
    let exit_code = run_with_environment(args, environment, &mut stdout, &mut stderr)?;

    Ok(RunOutput {
        exit_code,
        stdout: without_app_version(&String::from_utf8(stdout)?),
        stderr: without_app_version(&String::from_utf8(stderr)?),
    })
}

/// Report headings pad `v<version>` to the right edge, so the padding goes
/// with the version.
fn without_app_version(output: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let heading_version = format!("v{version}");
    let mut normalized = String::new();
    let mut rest = output;
    while let Some((before, after)) = rest.split_once(&heading_version) {
        normalized.push_str(before.trim_end_matches(' '));
        normalized.push_str(" v<version>");
        rest = after;
    }
    normalized.push_str(rest);

    normalized.replace(version, "<version>")
}

pub(crate) fn trust_certificate(
    certificates: &mut Vec<KeychainCertificate>,
    path: &Utf8Path,
) -> Result<String, PlatformError> {
    let pem = state::fs::read_to_string(path)
        .map_err(|error| PlatformError::SystemIntegration(error.to_string()))?;
    let metadata = LocalCaMetadata::from_certificate_pem(&pem)?;
    let operation = format!("trust {}", metadata.fingerprint);
    certificates.retain(|certificate| certificate.metadata.fingerprint != metadata.fingerprint);
    certificates.push(KeychainCertificate {
        metadata,
        trust: KeychainTrustResult::TrustRoot,
    });
    Ok(operation)
}

#[cfg(target_os = "macos")]
pub(crate) fn seed_openssl_ca(
    directory: &camino::Utf8Path,
    certificate: &camino::Utf8Path,
) -> anyhow::Result<camino::Utf8PathBuf> {
    let hash = platform::openssl_ca_subject_hash(certificate)?;
    let entry = directory.join(format!("{hash}.0"));
    state::fs::write_sensitive_file(&entry, &state::fs::read_to_string(certificate)?)?;
    Ok(entry)
}

#[cfg(target_os = "macos")]
pub(crate) fn seed_rotated_openssl_ca(
    directory: &camino::Utf8Path,
    paths: &state::PvPaths,
) -> anyhow::Result<[camino::Utf8PathBuf; 4]> {
    let current = platform::generate_local_ca()?;
    let old = platform::generate_local_ca()?;
    let foreign = platform::generate_project_certificate(
        "foreign.test",
        &current.certificate_pem,
        &current.private_key_pem,
    )?;
    state::fs::write_sensitive_file(&paths.ca_certificate(), &current.certificate_pem)?;
    state::fs::write_sensitive_file(&paths.ca_private_key(), &current.private_key_pem)?;
    let collision = seed_openssl_ca(directory, &paths.ca_certificate())?;
    let current_entry = collision.with_extension("1");
    let old_entry = collision.with_extension("3");
    let symlink = collision.with_extension("4");
    state::fs::rename(&collision, &current_entry)?;
    state::fs::write_sensitive_file(&collision, &foreign.certificate_pem)?;
    state::fs::write_sensitive_file(&old_entry, &old.certificate_pem)?;
    state::fs::symlink_file(&paths.ca_certificate(), &symlink)?;
    Ok([current_entry, old_entry, collision, symlink])
}

pub(crate) fn tempdir_settings(tempdir: &Utf8Path) -> Settings {
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings
}
