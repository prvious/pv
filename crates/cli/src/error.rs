use std::io;

use camino::Utf8PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CliError {
    #[error(
        "Project hooks are already queued or running in daemon job {job_id}; wait for that job or pass `--skip-hooks`"
    )]
    ProjectHooksInProgress { job_id: String },

    #[error(
        "PV runs this worktree's hooks automatically after its first successful reconciliation; check `pv jobs` or pass `--skip-hooks`"
    )]
    ProjectFirstReconciliationPending,

    #[error(
        "PV database disappeared while Project hooks were running, possibly after `pv uninstall --prune`; aborting without recreating PV state"
    )]
    LinkDatabaseRemoved,

    #[error(
        "reconciliation {job_id} failed: {message}\nSetup hooks were not run; run `pv link` again once the reconciliation error is fixed"
    )]
    LinkReconciliationFailed { job_id: String, message: String },

    #[error(
        "the outcome of reconciliation {job_id} is unknown\nSetup hooks were not run; run `pv link` again"
    )]
    LinkReconciliationUnknown { job_id: String },

    #[error("prompt cancelled")]
    PromptCancelled,

    #[error("pv init requires an interactive terminal; rerun with --yes or --print.")]
    InitRequiresTerminal,

    #[error(
        "pv setup --non-interactive requires {} authentication to install or replace the privileged helper.\nRun `pv setup` interactively, then rerun with `--non-interactive`.",
        if cfg!(target_os = "linux") { "sudo" } else { "macOS" }
    )]
    SetupHelperRequiresAuthentication,

    #[error("Privileged helper installation requires confirmation; rerun with --yes.")]
    HelperConfirmationRequired,

    #[error(
        "Shell profile integration requires {action}; rerun without --non-interactive or use --no-path: {path}"
    )]
    ShellProfileChangeNonInteractive { action: &'static str, path: String },

    #[error("Shell profile integration requires {action}; rerun with --yes or --no-path: {path}")]
    ShellProfileConfirmationRequired { action: &'static str, path: String },

    #[error(
        "Refusing to prune PV state without an interactive confirmation.\nRerun with `pv uninstall --prune --force` to remove ~/.pv non-interactively."
    )]
    PruneRequiresTerminal,

    #[error(
        "Refusing to prune {display_name} track {track} without an interactive confirmation.\nRerun with `pv {resource_name}:uninstall {track} --prune --force` to prune non-interactively."
    )]
    ResourcePruneRequiresTerminal {
        display_name: &'static str,
        resource_name: &'static str,
        track: String,
    },

    #[error(
        "Refusing to prune {label} track {track} without an interactive confirmation, because linked Projects still use it: {projects}.\nRun the command in a terminal to confirm, or leave out `--prune` to keep the data."
    )]
    ResourcePruneInUseRequiresTerminal {
        label: String,
        track: String,
        projects: String,
    },

    #[error(
        "Refusing to prune Composer data without an interactive confirmation.\nRerun with `pv composer:uninstall --prune --force` to prune non-interactively."
    )]
    ComposerPruneRequiresTerminal,

    #[error(
        "Refusing to delete data without an interactive confirmation.\nRerun with `pv cleanup:run --force` to delete it non-interactively."
    )]
    CleanupRequiresTerminal,

    #[error("could not detect the current shell; pass --shell zsh, --shell bash, or --shell fish")]
    MissingShell,

    #[error(
        "detected unsupported shell `{shell}`; pass --shell zsh, --shell bash, or --shell fish"
    )]
    UnsupportedDetectedShell { shell: String },

    #[error("path is not valid UTF-8: {path:?}")]
    NonUtf8Path { path: std::path::PathBuf },

    #[error(
        "this directory is not inside a linked Project\nPass a Project slug or hostname, or run `pv list` to see linked Projects."
    )]
    ProjectNotResolved,

    #[error(
        "this directory is in a Git checkout with no linked Project: {checkout}\nPV links each Git worktree of a linked Project on its own; `pv jobs` and `pv status` show its setup and any failure. To link this checkout yourself, run `pv link` in it."
    )]
    ProjectNotLinkedInCheckout { checkout: Utf8PathBuf },

    #[error(
        "no linked Project matches `{selector}`\nRun `pv list` to see linked Projects and their hostnames."
    )]
    ProjectSelectorNotFound { selector: String },

    #[error("no linked Project serves HTTP, so there is nothing to open")]
    NoServedProjects,

    #[error(
        "PV must create or update its state in {path} before it can read it, and this process may not write there, as inside a coding agent's sandbox\nRun `pv list` once outside the sandbox, then try again."
    )]
    StateNotWritable { path: Utf8PathBuf },

    #[error(
        "Project selector `{selector}` matches slug `{selector}` and hostname `{hostname}` on different Projects; pass the full `{hostname}` hostname"
    )]
    AmbiguousProjectSelector { selector: String, hostname: String },

    #[error("Project `{project}` is resource-only and cannot be opened")]
    ResourceOnlyProjectCannotOpen { project: String },

    #[error(
        "PHP track `{track}` has {usage_count} active Project/global default selection(s); use --force to remove it anyway"
    )]
    PhpTrackInUse { track: String, usage_count: i64 },

    #[error("PHP track {track} is not installed.\nRun `pv php:install {track}` to install it.")]
    MissingPhpTrack { track: String },

    #[error("Composer track 2 is not installed.\nRun `pv composer:install` to install it.")]
    MissingComposer,

    #[error("log line count must be zero or greater")]
    InvalidLogLineCount,

    #[error("multiple {resource} tracks are installed; pass --track with one of: {tracks}")]
    AmbiguousLogResourceTrack { resource: String, tracks: String },

    #[error("no installed {resource} tracks were found; pass --track explicitly")]
    MissingLogResourceTrack { resource: String },

    #[error("PV self-update/daemon mutation coordination is active; the OS lock is held on {path}")]
    CoordinationLockHeld { path: String },

    #[error("PV application update requires an installed active release: {message}")]
    AppUpdateInvalidActiveRelease { message: String },

    #[error("invalid privileged-helper release metadata at {path}: {reason}")]
    InvalidPrivilegedHelperReleaseMetadata { path: String, reason: String },

    #[error(
        "privileged-helper rollback preflight failed: {reason}; run `pv setup` before updating"
    )]
    PrivilegedHelperRollbackPreflight { reason: String },

    #[error(
        "privileged-helper update could not be promoted into the active release ({message}); restored the previous helper"
    )]
    PrivilegedHelperPromotionFailed { message: String },

    #[error(
        "PV application update requires active release {current_version}, found {active_version}"
    )]
    AppUpdateActiveReleaseMismatch {
        active_version: String,
        current_version: String,
    },

    #[error(
        "PV application update requires the PV {} at {path}; run `pv setup` or `pv daemon:enable`",
        platform::DAEMON_REGISTRATION_NAME
    )]
    AppUpdateDaemonRegistrationMissing { path: Utf8PathBuf },

    #[error(
        "PV {} file is not PV-owned; leaving it unchanged at {path}",
        platform::DAEMON_REGISTRATION_NAME
    )]
    AppUpdateDaemonRegistrationConflict { path: Utf8PathBuf },

    #[error(
        "PV {} file is unreadable; leaving it unchanged: {message}",
        platform::DAEMON_REGISTRATION_NAME
    )]
    AppUpdateDaemonRegistrationUnreadable { message: String },

    #[error("PV app download size mismatch for `{url}`: expected {expected}, got {actual}")]
    AppUpdateSizeMismatch {
        url: String,
        expected: u64,
        actual: u64,
    },

    #[error("PV app download checksum mismatch for `{url}`: expected {expected}, got {actual}")]
    AppUpdateChecksumMismatch {
        url: String,
        expected: String,
        actual: String,
    },

    #[error("{message}")]
    AppUpdatePostActivationFailed { message: String },

    #[error("PV application update failed ({original}); rollback failed: {rollback}")]
    AppUpdateRollbackFailed { original: String, rollback: String },

    #[error(
        "PV application update failed ({original}); previous release was restored, but daemon restart after rollback failed: {rollback}. Run `pv daemon:restart` or `pv setup`."
    )]
    AppUpdateRollbackDaemonFailed { original: String, rollback: String },

    #[error("pv update --check requires the PV daemon; run `pv daemon:restart` or `pv setup`")]
    UpdateCheckDaemonUnavailable,

    #[error("pv update --check failed: {message}")]
    UpdateCheckFailed { message: String },

    #[error(
        "PV application update succeeded, but Managed Resource update continuation failed to start: {message}. Run `pv update` again to update Managed Resources."
    )]
    ManagedResourceUpdateContinuationFailed { message: String },

    #[error(
        "pv update requires the PV daemon for Managed Resource updates; run `pv daemon:restart` or `pv setup`"
    )]
    ManagedResourceUpdateDaemonUnavailable,

    #[error("pv update Managed Resource phase failed: {message}")]
    ManagedResourceUpdateFailed { message: String },

    #[error("pv php:update requires the PV daemon; run `pv daemon:restart` or `pv setup`")]
    PhpUpdateDaemonUnavailable,

    #[error("PHP update failed: {message}")]
    PhpUpdateFailed { message: String },

    #[error("pv {resource}:restart requires the PV daemon; run `pv daemon:restart` or `pv setup`")]
    ResourceRestartDaemonUnavailable { resource: &'static str },

    #[error("{display_name} restart failed: {message}")]
    ResourceRestartFailed {
        display_name: &'static str,
        message: String,
    },
}

#[derive(Debug, Error)]
pub(crate) enum ExecuteError {
    /// The command already wrote its diagnosis. Stop the flow without printing it twice.
    #[error("command failed")]
    Reported,

    #[error("{original}; cannot resume after hooks: {resume}")]
    HookResume {
        original: Box<ExecuteError>,
        #[source]
        resume: Box<ExecuteError>,
    },
    #[error("{original}; could not record hook outcome: {recording}")]
    HookOutcomeRecording {
        original: Box<ExecuteError>,
        #[source]
        recording: state::StateError,
    },
    #[error("{phase}: {source}")]
    ProjectHook {
        phase: &'static str,
        #[source]
        source: platform::hooks::HookError,
    },

    #[error(transparent)]
    User(#[from] CliError),

    #[error(transparent)]
    Io(#[from] io::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Daemon(#[from] daemon::DaemonError),

    #[error(transparent)]
    Config(#[from] config::ConfigError),

    #[error(transparent)]
    State(#[from] state::StateError),

    #[error(transparent)]
    Platform(#[from] platform::PlatformError),

    #[error(transparent)]
    Resources(#[from] resources::ResourcesError),

    #[error(transparent)]
    ManagedResourceCommand(#[from] resources::ManagedResourceCommandError),

    #[error(transparent)]
    SelfUpdate(#[from] resources::app_update::AppUpdateManifestError),

    #[error("file watcher error: {0}")]
    Watch(#[from] notify::Error),
}

impl From<pv_fs::Error> for ExecuteError {
    fn from(error: pv_fs::Error) -> Self {
        Self::State(error.into())
    }
}

pub(crate) type ExecuteResult<T> = std::result::Result<T, ExecuteError>;
