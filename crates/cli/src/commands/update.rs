use std::io;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

use camino::{Utf8Path, Utf8PathBuf};
use daemon::{ProtocolCheck, StartupFailureMarker, block_on};
use platform::{DaemonRegistrationConfig, DaemonRegistrationFileState as Registration};
use protocol::{
    ManagedResourceUpdateCheckTrack, ManagedResourceUpdateStatus as ResourceUpdateStatus,
};
use resources::app_update::{
    self, AppDownload, AppUpdateManifest, AppUpdateManifestError, PrivilegedHelperUpdateAsset,
};
use resources::download::download_and_hash;
use resources::{PvVersion, TargetPlatform};
use serde::Serialize;
use state::fs::remove_file_if_exists;
use state::{PvPaths, ReleaseChannel, app_release};

use super::{acquire_jobs_lock, coordination_lock_error, env, pv_paths, run_system_job};
use crate::args::UpdateArgs;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::helper_release::HelperReleaseMetadata;
use crate::output::{CommandContext, Mark, Output};
use crate::progress::DownloadProgressRenderer;

static APP_DOWNLOAD_COUNTER: AtomicU64 = AtomicU64::new(0);
const MANAGED_RESOURCE_UPDATE_CONTINUATION: &str = "internal:update-managed-resources";
const UPDATE_TITLE: &str = "PV update";

pub(crate) fn run(args: UpdateArgs, context: &mut CommandContext<'_>) -> ExecuteResult<ExitCode> {
    let paths = pv_paths(context.environment)?;
    if !args.check {
        return match run_app_update_phase(&paths, args.channel, context)? {
            UpdateContinuation::InProcess => run_managed_resource_update_phase(&paths, context),
            UpdateContinuation::Reexec => {
                reexec_managed_resource_update(&paths.active_pv_binary(), context)
            }
        };
    }

    let check_error = |error| {
        super::daemon_job_error(
            error,
            "update --check",
            "pv update --check",
            update_daemon_unavailable,
        )
    };
    block_on(daemon::health(&paths)).map_err(check_error)?;
    let app = app_update_status(
        context.environment,
        &paths,
        ReleaseChannel::load(&paths)?,
        &mut context.err,
    )?;
    let managed_resources = block_on(daemon::managed_resource_update_check(&paths))
        .map_err(check_error)?
        .managed_resources;
    let check = UpdateCheckOutput {
        app,
        managed_resources,
    };

    if args.json {
        context.out.json(&check)?;
    } else {
        check.write(&mut context.out)?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn run_managed_resource_continuation(
    context: &mut CommandContext<'_>,
) -> ExecuteResult<ExitCode> {
    let environment = context.environment;

    // This process continues the flow the updating `pv update` opened.
    context.out.flow_resume(UPDATE_TITLE);
    let paths = pv_paths(environment)?;
    {
        // Publish this release's scripts only after the new binary has taken over.
        let _helper_lifecycle_lock = state::HelperLifecycleLock::acquire(&paths)?;
        validate_active_release(&paths)?;
        env::install_files(&paths)?;
    }
    // The previous version normalized the registration against its own template. This version's
    // LaunchAgent declares the Gateway's sockets, which launchd opens only when it loads it.
    let (registration_path, rewritten) = normalize_daemon_registration(&paths)?;
    if rewritten {
        super::daemon::restart_daemon_without_reconciliation(
            environment,
            &paths,
            &registration_path,
            ProtocolCheck::Current,
        )?;
    }

    run_managed_resource_update_phase(&paths, context)
}

fn run_managed_resource_update_phase(
    paths: &PvPaths,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<ExitCode> {
    super::ca::trust(context, super::ca::TrustReason::Update)?;
    let job = run_system_job(paths, "update", &mut context.err).map_err(|error| {
        super::daemon_job_error(
            error,
            "update",
            "pv update Managed Resource phase",
            update_daemon_unavailable,
        )
    })?;
    write_managed_resource_update_summary(&mut context.out, &job.summary)?;

    Ok(ExitCode::SUCCESS)
}

fn reexec_managed_resource_update(
    active_pv_binary: &Utf8Path,
    context: &CommandContext<'_>,
) -> ExecuteResult<ExitCode> {
    let mut args = vec![MANAGED_RESOURCE_UPDATE_CONTINUATION.to_string()];
    // NO_COLOR is inherited. An explicit --no-color has to cross the exec boundary.
    if [context.out.surface, context.err.surface]
        .iter()
        .any(|surface| surface.decorated && !surface.color)
    {
        args.push("--no-color".to_string());
    }
    context
        .environment
        .exec(active_pv_binary.as_std_path(), &args, &[])
        .map_err(|error| CliError::ManagedResourceUpdateContinuationFailed {
            message: error.to_string(),
        })
        .map_err(ExecuteError::from)
}

fn write_managed_resource_update_summary(
    output: &mut Output<'_>,
    summary: &str,
) -> ExecuteResult<()> {
    if let Some((updated, reconciled)) = summary.split_once("; reconciled: ") {
        output.flow_step(Mark::Done, format!("Managed Resources: {updated}"))?;
        output.flow_end(
            Mark::Done,
            format!("Managed Resources reconciled: {reconciled}"),
        )?;

        return Ok(());
    }

    output.flow_end(Mark::Done, format!("Managed Resources: {summary}"))?;

    Ok(())
}

fn validate_active_release(paths: &PvPaths) -> ExecuteResult<PvVersion> {
    let current_version = app_update::current_version()?;
    let active_version = app_release::active_version(paths)
        .map_err(|error| CliError::AppUpdateInvalidActiveRelease {
            message: error.to_string(),
        })?
        .ok_or_else(|| CliError::AppUpdateInvalidActiveRelease {
            message: "active PV binary symlink is missing".to_owned(),
        })?;
    if active_version != current_version.as_str() {
        return Err(CliError::AppUpdateActiveReleaseMismatch {
            active_version,
            current_version: current_version.to_string(),
        }
        .into());
    }

    Ok(current_version)
}

/// Rewrites a stale daemon registration from this version's template. Returns its path and
/// whether it was rewritten.
fn normalize_daemon_registration(paths: &PvPaths) -> ExecuteResult<(Utf8PathBuf, bool)> {
    let expected = DaemonRegistrationConfig::for_paths(paths);
    let path = platform::daemon_registration_path(paths.home());
    let error = match platform::inspect_daemon_registration_file(&path, Some(&expected)) {
        Registration::Current { path, .. } => return Ok((path, false)),
        Registration::Stale { .. } => {
            platform::write_daemon_registration_file(&path, &expected)?;
            return Ok((path, true));
        }
        Registration::Missing { path } => CliError::AppUpdateDaemonRegistrationMissing { path },
        Registration::Conflict { path } => CliError::AppUpdateDaemonRegistrationConflict { path },
        Registration::Unreadable { message, .. } => {
            CliError::AppUpdateDaemonRegistrationUnreadable { message }
        }
    };
    Err(error.into())
}

fn app_platform(environment: &dyn Environment) -> Result<TargetPlatform, AppUpdateManifestError> {
    environment
        .target_platform()
        .map_err(|_| AppUpdateManifestError::UnsupportedCurrentPlatform)
}

fn fetch_app_update_manifest(
    environment: &dyn Environment,
    channel: ReleaseChannel,
    stderr: &mut Output<'_>,
) -> ExecuteResult<AppUpdateManifest> {
    let url = resources::endpoint::app_manifest_url(channel);
    let json = environment.resource_http_client().get_text(url)?;

    let manifest = AppUpdateManifest::parse_for_channel(&json, channel)?;
    for warning in manifest.warnings() {
        let _ = stderr.warning(warning);
    }
    Ok(manifest)
}

fn download_verified_asset(
    environment: &dyn Environment,
    paths: &PvPaths,
    temporary_name: &str,
    progress_label: &str,
    asset: &AppDownload,
    progress: &DownloadProgressRenderer<'_>,
    stderr: &mut Output<'_>,
) -> ExecuteResult<Utf8PathBuf> {
    state::fs::ensure_user_dir(paths.downloads())?;
    let path = temporary_app_download_path(paths, temporary_name);
    let mut file = state::fs::create_new_file(&path)?;
    let report = |size| progress.update_app_progress(progress_label, size, asset.size);
    report(0);
    let result = download_and_hash(
        environment.resource_http_client(),
        &asset.url,
        &mut file,
        report,
    );
    drop(file);
    let error = match result {
        Err(error) => error.into(),
        Ok(stats) => {
            report(stats.size);
            if stats.size != asset.size {
                CliError::AppUpdateSizeMismatch {
                    url: asset.url.clone(),
                    expected: asset.size,
                    actual: stats.size,
                }
                .into()
            } else if stats.sha256 != asset.sha256.as_str() {
                CliError::AppUpdateChecksumMismatch {
                    url: asset.url.clone(),
                    expected: asset.sha256.as_str().to_owned(),
                    actual: stats.sha256,
                }
                .into()
            } else {
                return Ok(path);
            }
        }
    };
    finish_download(Err(error), &path, stderr)
}

// A cleanup failure is fatal after success. Keep verification or staging failures
// primary and report cleanup warnings in the order they happen.
fn finish_download<T>(
    result: ExecuteResult<T>,
    download: &Utf8Path,
    stderr: &mut Output<'_>,
) -> ExecuteResult<T> {
    if let Err(error) = remove_file_if_exists(download) {
        if result.is_ok() {
            return Err(error.into());
        }
        let _ = stderr.warning(&format!(
            "failed to remove temporary PV app download: {error}"
        ));
    }
    result
}

fn temporary_app_download_path(paths: &PvPaths, name: &str) -> Utf8PathBuf {
    let process_id = std::process::id();
    let counter = APP_DOWNLOAD_COUNTER.fetch_add(1, Ordering::Relaxed);

    paths
        .downloads()
        .join(format!("pv-{name}-{process_id}-{counter}.tmp"))
}

enum UpdateContinuation {
    InProcess,
    Reexec,
}

fn run_app_update_phase(
    paths: &PvPaths,
    requested_channel: Option<ReleaseChannel>,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<UpdateContinuation> {
    let environment = context.environment;
    let output = &mut context.out;
    let stderr = &mut context.err;
    output.flow_start("update", UPDATE_TITLE, None)?;

    let _update_lock = state::UpdateLock::acquire(paths).map_err(coordination_lock_error)?;
    let _jobs_lock = acquire_jobs_lock(paths)?;
    state::fs::ensure_layout(paths)?;

    let current_version = validate_active_release(paths)?;
    let previous_version = current_version.as_str();
    let (daemon_registration_path, _) = normalize_daemon_registration(paths)?;

    let channel = requested_channel.map_or_else(|| ReleaseChannel::load(paths), Ok)?;
    let manifest = fetch_app_update_manifest(environment, channel, stderr)?;
    let asset = manifest.select_platform(app_platform(environment)?)?;
    if requested_channel.is_some() {
        channel.save(paths)?;
        output.flow_step(Mark::Done, format!("Release channel: {}", channel.as_str()))?;
    }
    let _helper_lifecycle_lock = state::HelperLifecycleLock::acquire(paths)?;
    let installed = installed_helper(environment)?;
    let latest = manifest.version();
    let helper = asset.helper();
    let plan = helper_update_plan(paths, &current_version, latest, installed.as_ref(), helper);
    if latest <= &current_version {
        env::install_files(paths)?;
        output.flow_step(
            Mark::Done,
            format!("PV application: current {current_version}"),
        )?;
        let (mark, detail) = match (installed, plan) {
            (Some(status), Ok(UpdateStatus::Current)) => (
                Mark::Done,
                format!(
                    "current {} (protocol {})",
                    status.version, status.protocol_version
                ),
            ),
            (_, Err(error)) => (
                Mark::Warning,
                format!("{error}. Reinstall PV to repair the release."),
            ),
            _ => (Mark::Warning, HELPER_REPAIR.to_owned()),
        };
        output.flow_step(mark, format!("Privileged helper: {detail}"))?;
        return Ok(UpdateContinuation::InProcess);
    }

    let changed = matches!(plan?, UpdateStatus::UpdateAvailable);
    let release = latest.as_str();
    let progress = DownloadProgressRenderer::new(stderr);
    let download = download_verified_asset(
        environment,
        paths,
        &format!("app-{latest}"),
        release,
        &asset.download,
        &progress,
        stderr,
    )?;
    let install = app_release::install_binary(paths, release, &download);
    let staged = finish_download(install.map_err(Into::into), &download, stderr).and_then(|()| {
        stage_helper(
            paths,
            previous_version,
            release,
            helper,
            &progress,
            environment,
            stderr,
        )
    });
    drop(progress);

    let prepared = staged.and_then(|metadata| {
        if changed {
            super::write_administrator_step(
                stderr,
                output.surface.decorated,
                format!(
                    "Installing privileged helper {} (protocol {})",
                    metadata.version, metadata.protocol_version
                ),
            );
            let outcome = environment.install_privileged_helper(
                &paths.app_release_helper(release),
                &paths.config().join("helper"),
                &metadata,
            )?;
            if let Some(warning) = outcome.cleanup_warning {
                let _ = stderr.warning(&warning);
            }
        }
        Ok(metadata)
    });
    let metadata = prepared.inspect_err(|_| {
        if let Some(warning) = cleanup_failed_release(paths, release) {
            let _ = stderr.warning(&warning);
        }
    })?;
    activate_app_update(
        paths,
        &daemon_registration_path,
        previous_version,
        release,
        &metadata,
        context,
    )?;
    let action = if changed { "updated to" } else { "current" };
    context.out.flow_step(
        Mark::Done,
        format!(
            "Privileged helper: {action} {} (protocol {})",
            metadata.version, metadata.protocol_version
        ),
    )?;
    context.out.flow_step(
        Mark::Done,
        format!("PV application: updated {previous_version} -> {latest}"),
    )?;
    context
        .out
        .flow_step(Mark::Done, "Daemon restarted and healthy")?;
    if let Err(error) = app_release::prune(paths, previous_version) {
        let _ = context
            .err
            .warning(&format!("failed to prune old PV app releases: {error}"));
    }

    Ok(UpdateContinuation::Reexec)
}

const HELPER_REPAIR: &str =
    "missing or different from the active release. Run `pv setup` to repair it.";

fn installed_helper(
    environment: &dyn Environment,
) -> platform::Result<Option<platform::PrivilegedHelperStatus>> {
    match environment.privileged_helper_status() {
        Ok(status) => Ok(Some(status)),
        Err(platform::PlatformError::PrivilegedHelperUnavailable) => Ok(None),
        Err(error) => Err(error),
    }
}

fn helper_update_plan(
    paths: &PvPaths,
    current_app: &PvVersion,
    target_app: &PvVersion,
    installed: Option<&platform::PrivilegedHelperStatus>,
    target: &PrivilegedHelperUpdateAsset,
) -> ExecuteResult<UpdateStatus> {
    if target_app <= current_app {
        let active = HelperReleaseMetadata::read(&paths.app_release_helper(current_app.as_str()))?;
        return Ok(match installed {
            Some(status) if active.matches_status(status) => UpdateStatus::Current,
            _ => UpdateStatus::Unavailable,
        });
    }
    if let Some(status) = installed {
        if status.version == target.version().as_str()
            && status.protocol_version == target.protocol_version()
        {
            return Ok(UpdateStatus::Current);
        }
        if app_update::parse_version(&status.version)
            .is_ok_and(|version| version > *target.version())
        {
            return Err(platform::PlatformError::PrivilegedHelperInstallation(format!(
                "refusing to downgrade privileged helper {} to {}. Run `pv setup` to restore the active release helper",
                status.version, target.version()
            )).into());
        }
    }
    Ok(UpdateStatus::UpdateAvailable)
}

fn stage_helper(
    paths: &PvPaths,
    previous: &str,
    release: &str,
    helper: &PrivilegedHelperUpdateAsset,
    progress: &DownloadProgressRenderer<'_>,
    environment: &dyn Environment,
    stderr: &mut Output<'_>,
) -> ExecuteResult<HelperReleaseMetadata> {
    let metadata = HelperReleaseMetadata {
        version: helper.version().to_string(),
        protocol_version: helper.protocol_version(),
        sha256: helper.download.sha256.as_str().to_owned(),
    };
    // After an app rollback the registered helper may already match the target,
    // while the active release still contains the older binary.
    let source = paths.app_release_helper(previous);
    let candidate = if metadata.matches_file(&source, helper.download.size) {
        app_release::install_helper(paths, release, &source)?
    } else {
        let download = download_verified_asset(
            environment,
            paths,
            &format!("helper-{}", helper.version()),
            &format!("helper {}", helper.version()),
            &helper.download,
            progress,
            stderr,
        )?;
        let install = app_release::install_helper(paths, release, &download);
        finish_download(install.map_err(Into::into), &download, stderr)?
    };
    metadata.write(&candidate)?;
    Ok(metadata)
}

fn activate_app_update(
    paths: &PvPaths,
    registration: &Utf8Path,
    previous: &str,
    release: &str,
    helper: &HelperReleaseMetadata,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let restart = |protocol| {
        super::daemon::restart_daemon_without_reconciliation(
            context.environment,
            paths,
            registration,
            protocol,
        )
    };
    let Err(error) = env::remove_files(paths)
        .and_then(|()| app_release::activate(paths, release))
        .map_err(ExecuteError::from)
        .and_then(|()| restart(ProtocolCheck::AllowMismatch))
    else {
        return Ok(());
    };

    let mut original_message = app_update_failure_message(paths, &error);
    let mut rollback_errors = Vec::new();
    // Activation can fail syncing the directory after switching the symlink.
    let reactivation_error = match app_release::activate(paths, previous) {
        Ok(()) => None,
        Err(error) => match app_release::active_version(paths) {
            Ok(Some(version)) if version == previous => Some(error),
            active => {
                rollback_errors.push(format!("application: {error}"));
                if let Err(error) = active {
                    rollback_errors.push(format!("application state: {error}"));
                }
                None
            }
        },
    };
    if rollback_errors.is_empty() {
        if let Err(error) = env::install_files(paths) {
            let _ = context
                .err
                .warning(&format!("Could not restore shell settings: {error}"));
        }
        match HelperReleaseMetadata::read(&paths.app_release_helper(previous)) {
            Ok(old) if old != *helper => original_message.push_str(&format!(
                ". Privileged helper {} remains installed and differs from PV {previous}. Run `pv setup` to restore the matching helper.",
                helper.version
            )),
            Ok(_) => {}
            Err(error) => original_message.push_str(&format!(
                ". Could not verify the helper for PV {previous}: {error}. Reinstall PV to repair the release."
            )),
        }
    }
    if let Some(reactivation_error) = reactivation_error {
        rollback_errors.push(format!("application reactivation: {reactivation_error}"));
        rollback_errors.push(format!(
            "retained failed application release at {}",
            paths.app_releases_dir().join(release)
        ));
        if let Err(restart_error) = restart(ProtocolCheck::Current) {
            rollback_errors.push(format!("daemon restart: {restart_error}"));
        }
    }
    let mut report = |outcome: &str, release_warning: Option<String>| {
        let mut errors = String::new();
        if let Err(error) = context.out.flow_end(
            Mark::Failure,
            format!("PV application: update failed; {outcome}"),
        ) {
            errors.push_str(&format!("; failed to report rollback status: {error}"));
        }
        if let Some(warning) = release_warning
            && let Err(error) = context.err.warning(&warning)
        {
            errors.push_str(&format!("; failed to report app cleanup warning: {error}"));
        }
        errors
    };

    if !rollback_errors.is_empty() {
        return Err(CliError::AppUpdateRollbackFailed {
            original: original_message,
            rollback: rollback_errors.join("; ") + &report("rollback failed", None),
        }
        .into());
    }
    let release_warning = cleanup_failed_release(paths, release);
    let restart = restart(ProtocolCheck::Current);
    let outcome = match restart {
        Ok(()) => format!("rolled back to {previous}"),
        Err(_) => format!("restored {previous}"),
    };
    let report_errors = report(&outcome, release_warning);
    Err(match restart {
        Ok(()) => CliError::AppUpdatePostActivationFailed {
            message: original_message + &report_errors,
        },
        Err(error) => CliError::AppUpdateRollbackDaemonFailed {
            original: original_message,
            rollback: format!("{error}{report_errors}"),
        },
    }
    .into())
}

fn cleanup_failed_release(paths: &PvPaths, version: &str) -> Option<String> {
    app_release::remove(paths, version)
        .err()
        .map(|error| format!("failed to remove failed PV app release: {error}"))
}

fn app_update_failure_message(paths: &PvPaths, error: &ExecuteError) -> String {
    match error {
        ExecuteError::Daemon(_error) => daemon_startup_failure_message(paths)
            .unwrap_or_else(|| "daemon did not become healthy after update".to_string()),
        error => error.to_string(),
    }
}

fn daemon_startup_failure_message(paths: &PvPaths) -> Option<String> {
    let content = state::fs::read_to_string(&paths.daemon_startup_error()).ok()?;
    let marker: StartupFailureMarker = serde_json::from_str(&content).ok()?;
    let reason = match marker.kind.as_str() {
        "migration_failed" => "database migration",
        "startup_failed" => "daemon startup",
        _ => return None,
    };
    (!marker.message.is_empty())
        .then(|| format!("{reason} failed after update: {}", marker.message))
}

#[derive(Serialize)]
struct UpdateCheckOutput {
    app: AppUpdateStatus,
    managed_resources: Vec<ManagedResourceUpdateCheckTrack>,
}

impl UpdateCheckOutput {
    fn write(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        let mut updates = 0;
        let mut needs_attention = 0;
        let mut count = |mark| match mark {
            Mark::Success => {}
            Mark::UpdateAvailable => updates += 1,
            _ => needs_attention += 1,
        };

        output.report_heading("update --check", None)?;
        output.status(self.app.status.mark(), self.app.line())?;
        count(self.app.status.mark());
        if let Some(helper) = &self.app.helper {
            helper.write(output)?;
            if !matches!(helper.status, UpdateStatus::UpdateAvailable) {
                count(helper.status.mark());
            }
        }
        output.section("Managed Resources")?;
        if self.managed_resources.is_empty() {
            output.section_row(Mark::Idle, "none installed")?;
        }
        for resource in &self.managed_resources {
            let mark = resource_update_mark(resource.status);
            output.section_row(mark, managed_resource_line(resource))?;
            count(mark);
        }
        output.line("")?;
        if updates == 0 && needs_attention == 0 {
            output.success("Everything is up to date")?;
        } else if updates > 0 {
            let label = if updates == 1 {
                "update available"
            } else {
                "updates available"
            };
            output.status(Mark::UpdateAvailable, format!("{updates} {label}"))?;
            output.hint("run", "pv update")?;
        }
        if needs_attention > 0 {
            let label = if needs_attention == 1 {
                "check needs attention"
            } else {
                "checks need attention"
            };
            output.status(Mark::Warning, format!("{needs_attention} {label}"))?;
        }

        Ok(())
    }
}

fn resource_update_mark(status: ResourceUpdateStatus) -> Mark {
    match status {
        ResourceUpdateStatus::Current => Mark::Success,
        ResourceUpdateStatus::UpdateAvailable => Mark::UpdateAvailable,
        ResourceUpdateStatus::Failed => Mark::Failure,
        ResourceUpdateStatus::Blocked
        | ResourceUpdateStatus::Revoked
        | ResourceUpdateStatus::Unavailable => Mark::Warning,
    }
}

#[derive(Serialize)]
struct AppUpdateStatus {
    status: UpdateStatus,
    current_version: String,
    latest_version: Option<String>,
    platform: String,
    asset: Option<AppDownload>,
    helper: Option<PrivilegedHelperUpdateStatus>,
    reason: Option<String>,
}

impl AppUpdateStatus {
    fn line(&self) -> String {
        let label = "PV application: ";
        let current = &self.current_version;
        match self.status {
            UpdateStatus::Current => format!("{label}current {current}"),
            UpdateStatus::UpdateAvailable => {
                let latest = self.latest_version.as_deref().unwrap_or("unknown");
                let platform = &self.platform;
                format!("{label}update available {current} -> {latest} ({platform})")
            }
            UpdateStatus::Unavailable => format!(
                "{label}unavailable {current} ({})",
                self.reason.as_deref().unwrap_or("unknown reason")
            ),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum UpdateStatus {
    Current,
    UpdateAvailable,
    Unavailable,
}

impl UpdateStatus {
    const fn mark(&self) -> Mark {
        match self {
            Self::Current => Mark::Success,
            Self::UpdateAvailable => Mark::UpdateAvailable,
            Self::Unavailable => Mark::Warning,
        }
    }
}

#[derive(Serialize)]
struct PrivilegedHelperUpdateStatus {
    status: UpdateStatus,
    current_version: Option<String>,
    latest_version: String,
    current_protocol_version: Option<u32>,
    latest_protocol_version: u32,
    #[serde(flatten)]
    download: AppDownload,
    reason: Option<String>,
}

impl PrivilegedHelperUpdateStatus {
    fn write(&self, output: &mut Output<'_>) -> ExecuteResult<()> {
        let current = self.current_version.as_deref();
        let summary = match self.status {
            UpdateStatus::Current => format!(
                "current {} (protocol {})",
                current.unwrap_or("unknown"),
                self.current_protocol_version
                    .unwrap_or(self.latest_protocol_version)
            ),
            UpdateStatus::UpdateAvailable => format!(
                "update required {} -> {} (protocol {})",
                current.unwrap_or("not installed"),
                self.latest_version,
                self.latest_protocol_version
            ),
            UpdateStatus::Unavailable => format!(
                "unavailable ({})",
                self.reason.as_deref().unwrap_or("unknown reason")
            ),
        };
        output.status(self.status.mark(), format!("Privileged helper: {summary}"))?;
        Ok(())
    }
}

fn app_update_status(
    environment: &dyn Environment,
    paths: &PvPaths,
    channel: ReleaseChannel,
    stderr: &mut Output<'_>,
) -> ExecuteResult<AppUpdateStatus> {
    let manifest = fetch_app_update_manifest(environment, channel, stderr)?;
    let current_version = app_update::current_version()?;
    let unavailable = |platform, error: AppUpdateManifestError| AppUpdateStatus {
        status: UpdateStatus::Unavailable,
        current_version: current_version.to_string(),
        latest_version: None,
        platform,
        asset: None,
        helper: None,
        reason: Some(error.to_string()),
    };
    let platform = match app_platform(environment) {
        Ok(platform) => platform,
        Err(error) => return Ok(unavailable("unsupported".to_string(), error)),
    };
    let asset = match manifest.select_platform(platform) {
        Ok(asset) => asset,
        Err(error) => return Ok(unavailable(platform.to_string(), error)),
    };
    let status = if manifest.version() > &current_version {
        UpdateStatus::UpdateAvailable
    } else {
        UpdateStatus::Current
    };
    let target = asset.helper();
    let (current, plan) = match installed_helper(environment) {
        Ok(installed) => {
            let plan = helper_update_plan(
                paths,
                &current_version,
                manifest.version(),
                installed.as_ref(),
                target,
            );
            (installed, plan)
        }
        Err(error) => (None, Err(error.into())),
    };
    let (helper_status, helper_reason) = match plan {
        Ok(UpdateStatus::Unavailable) => {
            (UpdateStatus::Unavailable, Some(HELPER_REPAIR.to_string()))
        }
        Ok(status) => (status, None),
        Err(error) => (UpdateStatus::Unavailable, Some(error.to_string())),
    };
    let helper = PrivilegedHelperUpdateStatus {
        status: helper_status,
        current_protocol_version: current.as_ref().map(|status| status.protocol_version),
        current_version: current.map(|status| status.version),
        latest_version: target.version().to_string(),
        latest_protocol_version: target.protocol_version(),
        download: target.download.clone(),
        reason: helper_reason,
    };

    Ok(AppUpdateStatus {
        status,
        current_version: current_version.to_string(),
        latest_version: Some(manifest.version().to_string()),
        platform: platform.to_string(),
        asset: Some(asset.download.clone()),
        helper: Some(helper),
        reason: None,
    })
}

fn managed_resource_line(resource: &ManagedResourceUpdateCheckTrack) -> String {
    let label = format!("{} {}", resource.resource, resource.track);
    let current = &resource.current_artifact_version;
    let latest = resource
        .latest_artifact_version
        .as_deref()
        .unwrap_or("unknown");
    let reason = resource.reason.as_deref().unwrap_or("unknown reason");
    let mut line = match resource.status {
        ResourceUpdateStatus::Current => format!("{label}: current {current}"),
        ResourceUpdateStatus::UpdateAvailable => {
            format!("{label}: update available {current} -> {latest}")
        }
        ResourceUpdateStatus::Blocked => {
            let blocked_by = resource
                .blocked_by
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| resource.reason.clone())
                .unwrap_or_else(|| "requires newer PV".to_string());
            format!("{label}: blocked {current} ({blocked_by})")
        }
        ResourceUpdateStatus::Revoked => {
            let revocation = resource
                .current_revocation
                .as_ref()
                .map_or("revoked", |revocation| revocation.reason.as_str());
            let replacement = resource
                .latest_artifact_version
                .as_ref()
                .map(|version| format!("; replacement {version}"))
                .or_else(|| resource.reason.as_ref().map(|reason| format!("; {reason}")))
                .unwrap_or_default();
            format!("{label}: revoked {current} ({revocation}){replacement}")
        }
        ResourceUpdateStatus::Failed => format!("{label}: failed {current} ({reason})"),
        ResourceUpdateStatus::Unavailable => format!("{label}: unavailable {current} ({reason})"),
    };

    if let Some(revocation) = &resource.latest_revocation {
        line.push_str(&format!(
            "; newest {} revoked: {}",
            revocation.artifact_version, revocation.reason
        ));
    }

    line
}

fn update_daemon_unavailable(error: &io::Error) -> bool {
    super::daemon_is_unavailable(error)
        || matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::TimedOut
        )
}
