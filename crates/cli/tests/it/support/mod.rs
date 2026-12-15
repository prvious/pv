pub(crate) mod daemon_fixture;
pub(crate) mod diagnostics;
mod environment;
pub(crate) mod linux;
pub(crate) mod php_cli;
pub(crate) mod prompts;
pub(crate) mod resource_cli;
#[cfg(target_os = "macos")]
pub(crate) mod runtime;

use std::process::ExitCode;

use camino::Utf8Path;
use cli::{Environment, run_with_environment};
use config::ProjectConfigFile;
pub(crate) use environment::{ExecCall, TestEnvironment, cli_home};
use insta::Settings;
use platform::{KeychainCertificate, KeychainTrustResult, LocalCaMetadata, PlatformError};
use state::{Database, LinkProjectInput, ProjectRecord, PvPaths};
#[cfg(target_os = "macos")]
use state::{WorktreeDiscoveryIssue, WorktreeDiscoveryIssueKind, WorktreeDiscoveryStatus};

pub(crate) fn register_project(
    home: &Utf8Path,
    project: &Utf8Path,
    serve_as: Option<&str>,
) -> anyhow::Result<ProjectRecord> {
    let config_file = ProjectConfigFile::read_from_root(project)?;
    let mut database = Database::open(&PvPaths::for_home(home))?;
    let result = database.link_project(LinkProjectInput {
        path: config_file.path.parent().unwrap().to_owned(),
        original_path: project.to_path_buf(),
        serve_as: serve_as.map(str::to_owned),
        config_path: config_file.path,
        desired_php_track: None,
    })?;

    Ok(result.project)
}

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
#[derive(Debug, PartialEq)]
pub(crate) struct RunOutput {
    pub(crate) exit_code: ExitCode,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// The daemon's host for a test: two test ports for the Gateway instead of ports 80 and 443.
pub(crate) fn test_host() -> anyhow::Result<daemon::HostIntegration> {
    Ok(daemon::HostIntegration::isolated(pv_fake::ports()?))
}

pub(crate) async fn start_offline_daemon(paths: &PvPaths) -> anyhow::Result<daemon::RunningDaemon> {
    let host = test_host()?;
    pv_fake::seed_dns_port(paths)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    Ok(daemon::RunningDaemon::start_with_catalog(
        paths.clone(),
        host,
        daemon::RuntimeCatalog::without_adapters()?,
    )
    .await?)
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
) -> platform::Result<String> {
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
    directory: &Utf8Path,
    certificate: &Utf8Path,
) -> anyhow::Result<camino::Utf8PathBuf> {
    let hash = platform::openssl_ca_subject_hash(certificate)?;
    let entry = directory.join(format!("{hash}.0"));
    state::fs::write_sensitive_file(&entry, &state::fs::read_to_string(certificate)?)?;
    Ok(entry)
}

#[cfg(target_os = "macos")]
pub(crate) fn check_rotated_ca_cleanup(
    directory: &Utf8Path,
    paths: &PvPaths,
    remove: impl FnOnce() -> anyhow::Result<RunOutput>,
) -> anyhow::Result<()> {
    let current = pv_fake::seed_local_ca(paths)?;
    let old = platform::generate_local_ca()?;
    let foreign = platform::generate_project_certificate(
        "foreign.test",
        &current.certificate_pem,
        &current.private_key_pem,
    )?;
    let collision = seed_openssl_ca(directory, &paths.ca_certificate())?;
    let current_entry = collision.with_extension("1");
    let old_entry = collision.with_extension("3");
    let symlink = collision.with_extension("4");
    state::fs::rename(&collision, &current_entry)?;
    state::fs::write_sensitive_file(&collision, &foreign.certificate_pem)?;
    state::fs::write_sensitive_file(&old_entry, &old.certificate_pem)?;
    state::fs::symlink_file(&paths.ca_certificate(), &symlink)?;

    let output = remove()?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    assert!(!state::fs::path_entry_exists(&current_entry)?);
    assert!(!state::fs::path_entry_exists(&old_entry)?);
    assert_eq!(
        state::fs::read_to_string(&collision)?,
        foreign.certificate_pem
    );
    assert_eq!(state::fs::read_link(&symlink)?, paths.ca_certificate());
    Ok(())
}

pub(crate) fn tempdir_settings(tempdir: &Utf8Path) -> Settings {
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings
}

pub(crate) fn diagnostic_settings(tempdir: &Utf8Path) -> Settings {
    let mut settings = tempdir_settings(tempdir);
    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings
}
