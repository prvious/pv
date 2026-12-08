pub(crate) mod prompts;
pub(crate) mod resource_cli;
#[cfg(target_os = "macos")]
pub(crate) mod runtime;

use std::process::ExitCode;

use cli::{Environment, run_with_environment};
#[cfg(target_os = "macos")]
use state::{
    Database, ProjectRecord, WorktreeDiscoveryIssue, WorktreeDiscoveryIssueKind,
    WorktreeDiscoveryStatus,
};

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
#[cfg(unix)]
pub(crate) fn test_host() -> anyhow::Result<daemon::HostIntegration> {
    let [http_port, https_port] = pv_fake::ports()?;

    Ok(daemon::HostIntegration {
        gateway_listeners: platform::GatewayListenerSource::Bind {
            http_port,
            https_port,
        },
        dns_repair: daemon::DnsRepair::Off,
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
