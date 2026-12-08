use std::borrow::Cow;

use camino::{Utf8Path, Utf8PathBuf};
use serde::Serialize;
use state::WorktreeDiscoveryIssueKind::{
    CheckoutUnreadable, GitdirMissing, GitdirUnreadable, InvalidPvId, RepeatedPvId,
};
use state::{
    Database, StateError, WorktreeDiscoveryIssueKind, WorktreeDiscoveryObservation,
    WorktreeDiscoveryStatus,
};

use crate::shell::shell_quote;

pub(super) const CLEANUP_PAUSED: &str = "Cleanup is paused for this source.";
pub(super) const REPAIR_FIRST: &str = "If the checkout still exists, even at its original path, run the repair command first with its current path.";
pub(super) const PRUNE_ONLY_DELETED: &str =
    "Prune only after confirming every listed checkout was deliberately deleted.";
pub(super) const PRUNE_DATA: &str = "Pruning a registration makes PV delete the worktree's PV-owned databases, Redis keys, and buckets.";

#[derive(Serialize)]
pub(super) struct WorktreeDiscoveryDiagnostic {
    source_project_id: String,
    slug: String,
    checkout: Utf8PathBuf,
    pub(super) status: WorktreeDiscoveryStatus,
    observed_at: String,
    pub(super) issues: Vec<DiscoveryIssue>,
    #[serde(skip)]
    hostname: Option<String>,
}

#[derive(Serialize)]
pub(super) struct DiscoveryIssue {
    pub(super) path: Utf8PathBuf,
    pub(super) reason: WorktreeDiscoveryIssueKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) repair: Option<String>,
    #[serde(skip)]
    pub(super) display_path: Utf8PathBuf,
}

impl WorktreeDiscoveryDiagnostic {
    pub(super) fn read(database: Option<&Database>) -> Result<Vec<Self>, StateError> {
        let Some(database) = database else {
            return Ok(Vec::new());
        };
        Ok(database
            .worktree_discovery_observations()?
            .into_iter()
            .map(Self::from_observation)
            .collect())
    }

    fn from_observation(observation: WorktreeDiscoveryObservation) -> Self {
        let issues = observation
            .issues
            .into_iter()
            .map(|record| {
                let issue = record.issue;
                let (path, display_path) = match (issue.kind, issue.worktree_path) {
                    (CheckoutUnreadable, Some(checkout)) => (checkout.clone(), checkout),
                    _ => {
                        let path = match issue.kind {
                            GitdirMissing | GitdirUnreadable => issue.entry_dir.join("gitdir"),
                            InvalidPvId | RepeatedPvId => issue.entry_dir.join("pv-id"),
                            _ => issue.entry_dir.clone(),
                        };
                        let display_path = issue
                            .entry_dir
                            .strip_prefix(&observation.checkout)
                            .unwrap_or(&issue.entry_dir)
                            .to_owned();
                        (path, display_path)
                    }
                };
                DiscoveryIssue {
                    path,
                    reason: issue.kind,
                    repair: matches!(issue.kind, GitdirMissing | GitdirUnreadable).then(|| {
                        format!(
                            "git -C {} worktree repair '/path/to/checkout'",
                            shell_quote(observation.checkout.as_str())
                        )
                    }),
                    display_path,
                }
            })
            .collect();
        Self {
            source_project_id: observation.source_project_id,
            slug: observation.slug,
            checkout: observation.checkout,
            status: observation.status,
            observed_at: observation.observed_at,
            issues,
            hostname: observation.hostname,
        }
    }

    pub(super) fn display_name(&self) -> &str {
        self.hostname.as_deref().unwrap_or(&self.slug)
    }

    pub(super) fn prune_preview_command(&self) -> String {
        format!(
            "git -C {} worktree prune --dry-run --verbose",
            shell_quote(self.checkout.as_str())
        )
    }

    pub(super) fn last_known(&self) -> String {
        format!("Last known (observed at {}).", self.observed_at)
    }
}

/// Quotes paths that need to be wrapped as one value in a prose line.
pub(super) fn path_in_prose(path: &Utf8Path) -> Cow<'_, str> {
    let value = path.as_str();
    if value.contains(char::is_whitespace) || value.contains('"') {
        Cow::Owned(format!("{value:?}"))
    } else {
        Cow::Borrowed(value)
    }
}
