use std::io;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

use camino::{Utf8Path, Utf8PathBuf};
use platform::{DaemonRegistrationConfig, DaemonRegistrationFileState};
use protocol::{
    ManagedResourceUpdateCheckTrack, ManagedResourceUpdateStatus as ResourceUpdateStatus,
};
use resources::app_update::{
    self, AppDownload, AppUpdateManifest, AppUpdateManifestError, PrivilegedHelperUpdateAsset,
};
use resources::download::download_and_hash;
use resources::{PvVersion, TargetPlatform};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use state::fs::remove_file_if_exists;
use state::{PvPaths, StateError};

use super::{acquire_jobs_lock, coordination_lock_error, pv_paths, with_resource_http_client};
use crate::args::UpdateArgs;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::helper_release::{HelperReleaseMetadata, metadata_path as helper_metadata_path};
use crate::output::{Mark, Output, Streams};
use crate::progress::DownloadProgressRenderer;

static APP_DOWNLOAD_COUNTER: AtomicU64 = AtomicU64::new(0);
const MANAGED_RESOURCE_UPDATE_CONTINUATION: &str = "internal:update-managed-resources";
const UPDATE_TITLE: &str = "PV update";

pub(crate) fn run(
    args: UpdateArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    if !args.check {
        return match run_app_update_phase(environment, streams)? {
            AppUpdateOutcome::Current { paths } => {
                run_managed_resource_update_phase(paths, streams)
            }
            AppUpdateOutcome::Updated { paths } => {
                reexec_managed_resource_update(environment, &paths.active_pv_binary(), streams)
            }
        };
    }

    let paths = pv_paths(environment)?;
    daemon::health_blocking(paths.clone()).map_err(update_check_daemon_error)?;
    let app = app_update_status(environment, &mut streams.err)?;
    let managed_resources = daemon::managed_resource_update_check_blocking(paths)
        .map_err(update_check_daemon_error)?
        .managed_resources;
    let check = UpdateCheckOutput {
        app,
        managed_resources,
    };

    if args.json {
        streams.out.json(&check)?;
    } else {
        check.write(&mut streams.out)?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn run_managed_resource_continuation(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    // This process continues the flow the updating `pv update` opened.
    streams.out.flow_resume(UPDATE_TITLE);
    let paths = pv_paths(environment)?;
    let layout = state::AppReleaseLayout::new(paths.clone());
    let current_version = app_update::current_version()?;
    validate_active_release(&layout, &current_version)?;
    // The previous version normalized the registration against its own template. This version's
    // LaunchAgent declares the Gateway's sockets, which launchd opens only when it loads it.
    let (registration_path, rewritten) = normalize_daemon_registration(environment, &paths)?;
    if rewritten {
        super::daemon::restart_daemon_without_reconciliation(
            environment,
            &paths,
            &registration_path,
            super::daemon::DaemonHealthCheck::RequireCompatibleProtocol,
        )?;
    }

    run_managed_resource_update_phase(paths, streams)
}

fn run_managed_resource_update_phase(
    paths: PvPaths,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let mut progress = DownloadProgressRenderer::with_output(&mut streams.err);
    let job = daemon::run_job_with_events_blocking(paths, "update", "system", &mut progress)
        .map_err(managed_resource_update_daemon_error)?;
    drop(progress);
    write_managed_resource_update_summary(&mut streams.out, &job.summary)?;

    Ok(ExitCode::SUCCESS)
}

fn reexec_managed_resource_update(
    environment: &impl Environment,
    active_pv_binary: &Utf8Path,
    streams: &Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let mut args = vec![MANAGED_RESOURCE_UPDATE_CONTINUATION.to_string()];
    // NO_COLOR is inherited. An explicit --no-color has to cross the exec boundary.
    if [streams.out.surface, streams.err.surface]
        .iter()
        .any(|surface| surface.decorated && !surface.color)
    {
        args.push("--no-color".to_string());
    }
    environment
        .exec(active_pv_binary.as_std_path(), &args, &[])
        .map_err(|error| CliError::ManagedResourceUpdateContinuationFailed {
            message: error.to_string(),
        })
        .map_err(ExecuteError::from)
}

fn write_managed_resource_update_summary(
    output: &mut Output<'_>,
    summary: &str,
) -> Result<(), ExecuteError> {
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

fn validate_active_release(
    layout: &state::AppReleaseLayout,
    current_version: &PvVersion,
) -> Result<String, ExecuteError> {
    let active_version = layout
        .active_release()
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

    Ok(active_version)
}

/// Rewrites a stale daemon registration from this version's template. Returns its path and
/// whether it was rewritten.
fn normalize_daemon_registration(
    environment: &impl Environment,
    paths: &PvPaths,
) -> Result<(Utf8PathBuf, bool), ExecuteError> {
    let expected = DaemonRegistrationConfig::for_paths(paths);
    let path = super::daemon::daemon_registration_path(environment)?;
    let normalized = match platform::inspect_daemon_registration_file(&path, Some(&expected)) {
        DaemonRegistrationFileState::Current { path, .. } => (path, false),
        DaemonRegistrationFileState::Stale { .. } => {
            platform::write_daemon_registration_file(&path, &expected)?;

            (path, true)
        }
        DaemonRegistrationFileState::Missing { path } => {
            return Err(CliError::AppUpdateDaemonRegistrationMissing {
                path: path.to_string(),
            }
            .into());
        }
        DaemonRegistrationFileState::Conflict { path } => {
            return Err(CliError::AppUpdateDaemonRegistrationConflict {
                path: path.to_string(),
            }
            .into());
        }
        DaemonRegistrationFileState::Unreadable { message, .. } => {
            return Err(CliError::AppUpdateDaemonRegistrationUnreadable { message }.into());
        }
    };
    Ok(normalized)
}

fn app_platform(environment: &impl Environment) -> Result<TargetPlatform, AppUpdateManifestError> {
    environment
        .target_platform()
        .map_err(|_| AppUpdateManifestError::UnsupportedCurrentPlatform)
}

fn fetch_app_update_manifest(
    environment: &impl Environment,
    stderr: &mut Output<'_>,
) -> Result<AppUpdateManifest, ExecuteError> {
    let url = app_update::default_app_update_manifest_url();
    let json = with_resource_http_client(environment, |client| client.get_text(url))?;

    let manifest = AppUpdateManifest::parse(&json)?;
    for warning in manifest.warnings() {
        let _ = stderr.warning(warning);
    }
    Ok(manifest)
}

fn download_verified_asset(
    environment: &impl Environment,
    paths: &PvPaths,
    temporary_name: &str,
    progress_label: &str,
    asset: &AppDownload,
    progress: &DownloadProgressRenderer<'_>,
    stderr: &mut Output<'_>,
) -> Result<Utf8PathBuf, ExecuteError> {
    state::fs::ensure_user_dir(paths.downloads())?;
    let path = temporary_app_download_path(paths, temporary_name);
    let mut file = state::fs::create_new_file(&path)?;
    let report = |size| progress.update_app_progress(progress_label, size, asset.size);
    report(0);
    let result = with_resource_http_client(environment, |client| {
        download_and_hash(client, &asset.url, &mut file, report)
    });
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
    finish_download(Err(error), &path, stderr, || None)
}

// A cleanup failure is fatal after success. Keep verification or staging failures
// primary and report cleanup warnings in the order they happen.
fn finish_download<T>(
    result: Result<T, ExecuteError>,
    download: &Utf8Path,
    stderr: &mut Output<'_>,
    cleanup_release: impl FnOnce() -> Option<String>,
) -> Result<T, ExecuteError> {
    let cleanup = remove_file_if_exists(download);
    if result.is_err() {
        write_warnings(stderr, [cleanup.err().map(download_warning)])?;
        write_warnings(stderr, [cleanup_release()])?;
    } else {
        cleanup?;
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

enum AppUpdateOutcome {
    Current { paths: PvPaths },
    Updated { paths: PvPaths },
}

fn run_app_update_phase(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<AppUpdateOutcome, ExecuteError> {
    let paths = pv_paths(environment)?;
    let Streams {
        out: output,
        err: stderr,
        ..
    } = streams;
    output.flow_start("update", UPDATE_TITLE, None)?;

    let _update_lock = state::UpdateLock::acquire(&paths).map_err(coordination_lock_error)?;
    let _jobs_lock = acquire_jobs_lock(&paths)?;
    state::fs::ensure_layout(&paths)?;

    let layout = state::AppReleaseLayout::new(paths.clone());
    let current_version = app_update::current_version()?;
    let previous_version = validate_active_release(&layout, &current_version)?;
    let (daemon_registration_path, _rewritten) =
        normalize_daemon_registration(environment, &paths)?;

    let manifest = fetch_app_update_manifest(environment, stderr)?;
    let asset = manifest.select_platform(app_platform(environment)?)?;
    let _helper_lifecycle_lock = state::HelperLifecycleLock::acquire(&paths)?;
    let installed_helper = installed_helper_state(environment)?;
    let latest = manifest.version();
    let helper = asset.helper();
    let helper_plan = helper_update_plan(&current_version, latest, &installed_helper, helper)?;
    let app_update_required = latest > &current_version;
    let older_manifest = latest < &current_version;
    let helper_update_required = matches!(helper_plan, UpdateStatus::UpdateAvailable);

    let current_app = format!("PV application: current {current_version}");
    let current_helper = |status: &platform::PrivilegedHelperStatus| {
        format!(
            "Privileged helper: current {} (protocol {})",
            status.version, status.protocol_version
        )
    };
    if !app_update_required && !helper_update_required {
        output.flow_step(Mark::Done, current_app)?;
        match &installed_helper {
            InstalledHelperState::Ready(status) if older_manifest => {
                output.flow_step(Mark::Done, format!(
                    "Privileged helper: retained {} (protocol {}); app manifest {} is older than current PV {}",
                    status.version, status.protocol_version, latest, current_version
                ))?
            }
            InstalledHelperState::Ready(status) => output.flow_step(Mark::Done, current_helper(status))?,
            InstalledHelperState::Missing => output.flow_step(
                Mark::Warning,
                "Privileged helper: unavailable; the older app manifest has no applicable repair",
            )?,
            InstalledHelperState::ProtocolMismatch => output.flow_step(
                Mark::Warning,
                "Privileged helper: protocol mismatch; the older app manifest has no applicable repair",
            )?,
        }
        return Ok(AppUpdateOutcome::Current { paths });
    }

    let helper_rollback = helper_update_required
        .then(|| prepare_helper_rollback(&paths, &current_version, &installed_helper))
        .transpose()?;
    let progress = DownloadProgressRenderer::new(stderr);
    if app_update_required {
        let download = download_verified_asset(
            environment,
            &paths,
            &format!("app-{latest}"),
            latest.as_str(),
            &asset.download,
            &progress,
            stderr,
        )?;
        let install = layout.install_release_binary(latest.as_str(), &download);
        finish_download(install.map_err(Into::into), &download, stderr, || None)?;
    }

    let release_version = latest.max(&current_version).as_str();
    let cleanup_release = || {
        if app_update_required {
            cleanup_failed_release(&layout, release_version)
        } else {
            None
        }
    };
    let stage_helper =
        |source: &Utf8Path, metadata: &HelperReleaseMetadata| -> Result<_, ExecuteError> {
            let candidate = layout.install_release_helper(release_version, source)?;
            metadata.write(&candidate)?;
            Ok(candidate)
        };
    let helper_version = helper.version();
    let protocol = helper.protocol_version();
    let helper_install_cleanup_warning = if let Some(rollback) = &helper_rollback {
        let metadata = HelperReleaseMetadata {
            version: helper_version.to_string(),
            protocol_version: protocol,
            sha256: helper.download.sha256.as_str().to_owned(),
        };
        let download = download_verified_asset(
            environment,
            &paths,
            &format!("helper-{helper_version}"),
            &format!("helper {helper_version}"),
            &helper.download,
            &progress,
            stderr,
        )?;
        // A new release can be staged before registration. A helper-only repair
        // must leave the active release untouched until registration succeeds.
        let candidate = if app_update_required {
            finish_download(
                stage_helper(&download, &metadata),
                &download,
                stderr,
                cleanup_release,
            )?
        } else {
            download
        };
        drop(progress);
        let cleanup_download = || {
            if app_update_required {
                return None;
            }
            remove_file_if_exists(&candidate)
                .err()
                .map(download_warning)
        };
        if let Err(error) =
            state::fs::copy_file_atomically(&rollback.release_path, &rollback.release_candidate)
        {
            write_warnings(
                stderr,
                [
                    cleanup_download(),
                    cleanup_helper_rollback(Some(rollback)),
                    cleanup_release(),
                ],
            )?;
            return Err(error.into());
        }

        super::write_administrator_step(
            stderr,
            output.surface.decorated,
            format!("Installing privileged helper {helper_version} (protocol {protocol})"),
        );
        let install = environment.install_privileged_helper(
            &candidate,
            &paths.config().join("helper"),
            &metadata,
        );
        let outcome = match install {
            Err(error) => Err(HelperFailure::Registration(error)),
            Ok(outcome) if app_update_required => Ok(outcome),
            Ok(outcome) => stage_helper(&candidate, &metadata)
                .map(|_| outcome)
                .map_err(HelperFailure::Promotion),
        };
        let download_warning = cleanup_download();
        match outcome {
            Ok(outcome) => {
                let _ = write_warnings(stderr, [download_warning]);
                outcome.cleanup_warning
            }
            Err(failure) => {
                return Err(rollback_helper_update(
                    environment,
                    rollback,
                    failure,
                    download_warning,
                    cleanup_release(),
                    stderr,
                ));
            }
        }
    } else {
        let source = paths.app_release_helper(current_version.as_str());
        if let Err(error) = HelperReleaseMetadata::read(&source)
            .and_then(|metadata| stage_helper(&source, &metadata))
        {
            write_warnings(stderr, [cleanup_release()])?;
            return Err(error);
        }
        drop(progress);
        None
    };

    if app_update_required {
        let transition_result = layout
            .activate_release(release_version)
            .map_err(ExecuteError::from)
            .and_then(|()| {
                super::daemon::restart_daemon_without_reconciliation(
                    environment,
                    &paths,
                    &daemon_registration_path,
                    super::daemon::DaemonHealthCheck::AcceptProtocolMismatch,
                )
            });
        if let Err(error) = transition_result {
            return rollback_app_update(
                environment,
                RollbackContext {
                    paths: &paths,
                    layout: &layout,
                    daemon_registration_path: &daemon_registration_path,
                    helper_rollback: helper_rollback.as_ref(),
                    previous: &previous_version,
                    failed: release_version,
                },
                error,
                output,
                stderr,
            );
        }
    } else {
        let _ = write_warnings(stderr, [cleanup_helper_rollback(helper_rollback.as_ref())]);
    }

    if helper_update_required {
        output.flow_step(
            Mark::Done,
            format!("Privileged helper: updated to {helper_version} (protocol {protocol})"),
        )?;
        let _ = write_warnings(stderr, [helper_install_cleanup_warning]);
    } else if let InstalledHelperState::Ready(status) = &installed_helper {
        output.flow_step(Mark::Done, current_helper(status))?;
    }
    if !app_update_required {
        let summary = if older_manifest {
            format!("{current_app}; app manifest {latest} is older")
        } else {
            current_app
        };
        output.flow_step(Mark::Done, summary)?;
        return Ok(AppUpdateOutcome::Current { paths });
    }

    output.flow_step(
        Mark::Done,
        format!("PV application: updated {previous_version} -> {latest}"),
    )?;
    output.flow_step(Mark::Done, "Daemon restarted and healthy")?;
    let _ = write_warnings(stderr, [cleanup_helper_rollback(helper_rollback.as_ref())]);
    if let Err(error) = layout.prune_releases(&previous_version) {
        let _ = stderr.warning(&format!("failed to prune old PV app releases: {error}"));
    }

    Ok(AppUpdateOutcome::Updated { paths })
}

struct RollbackContext<'a> {
    previous: &'a str,
    failed: &'a str,
    paths: &'a PvPaths,
    layout: &'a state::AppReleaseLayout,
    daemon_registration_path: &'a Utf8Path,
    helper_rollback: Option<&'a HelperRollbackPlan>,
}

enum InstalledHelperState {
    Ready(platform::PrivilegedHelperStatus),
    Missing,
    ProtocolMismatch,
}

fn helper_update_plan(
    current_app: &PvVersion,
    target_app: &PvVersion,
    installed: &InstalledHelperState,
    target: &PrivilegedHelperUpdateAsset,
) -> Result<UpdateStatus, platform::PlatformError> {
    // An older manifest can only upgrade a known helper on the same protocol.
    match installed {
        InstalledHelperState::Ready(status)
            if status.protocol_version == target.protocol_version() =>
        {
            if app_update::parse_version(&status.version)
                .is_ok_and(|version| version >= *target.version())
            {
                return Ok(UpdateStatus::Current);
            }
        }
        InstalledHelperState::Ready(_) if target_app < current_app => {
            return Ok(UpdateStatus::Current);
        }
        _ if target_app < current_app => return Ok(UpdateStatus::Unavailable),
        _ => {}
    }
    if target_app == current_app && target.protocol_version() != platform::HELPER_PROTOCOL_VERSION {
        return Err(platform::PlatformError::PrivilegedHelperInstallation(
            "a privileged-helper protocol change requires a matching PV application update"
                .to_string(),
        ));
    }
    Ok(UpdateStatus::UpdateAvailable)
}

enum RegisteredHelperRollback {
    Restore,
    Remove,
}

struct HelperRollbackPlan {
    registered: RegisteredHelperRollback,
    release_path: Utf8PathBuf,
    release_candidate: Utf8PathBuf,
    release_metadata: HelperReleaseMetadata,
}

fn installed_helper_state(
    environment: &impl Environment,
) -> Result<InstalledHelperState, platform::PlatformError> {
    match environment.privileged_helper_status() {
        Ok(status) => Ok(InstalledHelperState::Ready(status)),
        Err(platform::PlatformError::PrivilegedHelperUnavailable) => {
            Ok(InstalledHelperState::Missing)
        }
        Err(platform::PlatformError::PrivilegedHelperProtocolMismatch { .. }) => {
            Ok(InstalledHelperState::ProtocolMismatch)
        }
        Err(error) => Err(error),
    }
}

fn prepare_helper_rollback(
    paths: &PvPaths,
    current_version: &PvVersion,
    installed: &InstalledHelperState,
) -> Result<HelperRollbackPlan, ExecuteError> {
    let source = paths.app_release_helper(current_version.as_str());
    let release_metadata = HelperReleaseMetadata::read(&source)?;
    let registered = match installed {
        InstalledHelperState::Ready(status) => {
            if !release_metadata.matches_status(status) {
                return Err(CliError::PrivilegedHelperRollbackPreflight {
                    reason: format!(
                        "registered helper {} (protocol {}) does not match active release helper {} (protocol {}); run `pv setup` before updating",
                        status.version,
                        status.protocol_version,
                        release_metadata.version,
                        release_metadata.protocol_version
                    ),
                }
                .into());
            }
            RegisteredHelperRollback::Restore
        }
        InstalledHelperState::ProtocolMismatch => {
            return Err(CliError::PrivilegedHelperRollbackPreflight {
                reason: "the registered helper protocol cannot be restored exactly; run `pv setup` before updating"
                    .to_string(),
            }
            .into());
        }
        InstalledHelperState::Missing => RegisteredHelperRollback::Remove,
    };
    let sha256 = sha256_file(&source)?;
    if sha256 != release_metadata.sha256 {
        return Err(CliError::InvalidPrivilegedHelperReleaseMetadata {
            path: helper_metadata_path(&source).to_string(),
            reason: format!(
                "helper checksum mismatch: expected {}, got {sha256}",
                release_metadata.sha256
            ),
        }
        .into());
    }

    Ok(HelperRollbackPlan {
        registered,
        release_path: source,
        release_candidate: temporary_app_download_path(paths, "helper-rollback"),
        release_metadata,
    })
}

fn restore_helper(
    environment: &impl Environment,
    rollback: &HelperRollbackPlan,
) -> Result<Option<String>, platform::PlatformError> {
    match &rollback.registered {
        RegisteredHelperRollback::Restore => environment
            .install_privileged_helper(
                &rollback.release_candidate,
                rollback
                    .release_candidate
                    .parent()
                    .unwrap_or(Utf8Path::new(".")),
                &rollback.release_metadata,
            )
            .map(|outcome| outcome.cleanup_warning),
        RegisteredHelperRollback::Remove => {
            environment.remove_privileged_helper()?;
            Ok(None)
        }
    }
}

fn cleanup_helper_rollback(rollback: Option<&HelperRollbackPlan>) -> Option<String> {
    remove_file_if_exists(&rollback?.release_candidate)
        .err()
        .map(|error| format!("failed to remove privileged-helper rollback candidate: {error}"))
}

enum HelperFailure {
    Registration(platform::PlatformError),
    Promotion(ExecuteError),
}

fn rollback_helper_update(
    environment: &impl Environment,
    rollback: &HelperRollbackPlan,
    failure: HelperFailure,
    download_warning: Option<String>,
    release_warning: Option<String>,
    stderr: &mut Output<'_>,
) -> ExecuteError {
    let (error, restore_release) = match failure {
        HelperFailure::Registration(error) => (ExecuteError::from(error), false),
        HelperFailure::Promotion(error) => (error, true),
    };
    let mut errors = Vec::new();
    let mut cleanup_warning = None;
    match restore_helper(environment, rollback) {
        Ok(warning) => cleanup_warning = warning,
        Err(error) if restore_release => errors.push(format!("registered helper: {error}")),
        Err(error) => errors.push(error.to_string()),
    }
    if restore_release && let Err(error) = restore_helper_release(rollback) {
        errors.push(format!("release helper: {error}"));
    }
    let rollback_warning = if errors.is_empty() {
        cleanup_helper_rollback(Some(rollback))
    } else {
        errors.push(format!(
            "retained helper rollback candidate at {}",
            rollback.release_candidate
        ));
        None
    };
    let warnings = write_warnings(
        stderr,
        [
            download_warning,
            rollback_warning,
            cleanup_warning,
            release_warning,
        ],
    );
    if !errors.is_empty() {
        if let Err(error) = warnings {
            let prefix = if restore_release { "" } else { "additionally " };
            errors.push(format!(
                "{prefix}failed to report cleanup warnings: {error}"
            ));
        }
        return CliError::AppUpdateRollbackFailed {
            original: error.to_string(),
            rollback: errors.join("; "),
        }
        .into();
    }
    if !restore_release {
        return warnings.err().unwrap_or(error);
    }
    let mut message = error.to_string();
    if let Err(error) = warnings {
        message.push_str(&format!(
            "; additionally failed to report cleanup warnings: {error}"
        ));
    }
    CliError::PrivilegedHelperPromotionFailed { message }.into()
}

fn restore_helper_release(rollback: &HelperRollbackPlan) -> Result<(), ExecuteError> {
    state::fs::copy_file_atomically(&rollback.release_candidate, &rollback.release_path)?;
    rollback.release_metadata.write(&rollback.release_path)?;

    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "app updater hashes the active release helper during rollback preflight"
)]
fn sha256_file(path: &Utf8Path) -> Result<String, ExecuteError> {
    let bytes = std::fs::read(path)?;

    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn rollback_app_update(
    environment: &impl Environment,
    context: RollbackContext<'_>,
    original_error: ExecuteError,
    output: &mut Output<'_>,
    stderr: &mut Output<'_>,
) -> Result<AppUpdateOutcome, ExecuteError> {
    let restart_daemon = || {
        super::daemon::restart_daemon_without_reconciliation(
            environment,
            context.paths,
            context.daemon_registration_path,
            super::daemon::DaemonHealthCheck::RequireCompatibleProtocol,
        )
    };
    let original_message = app_update_failure_message(context.paths, &original_error);
    let mut rollback_errors = Vec::new();
    let mut helper_restore_cleanup_warning = None;
    let mut reactivation_error = None;
    let previous_release_is_active = match context.layout.activate_release(context.previous) {
        Ok(()) => true,
        Err(restore_error) => match context.layout.active_release() {
            Ok(Some(active_version)) if active_version == context.previous => {
                reactivation_error = Some(restore_error);
                true
            }
            Ok(_) => {
                rollback_errors.push(format!("application: {restore_error}"));
                false
            }
            Err(active_release_error) => {
                rollback_errors.push(format!("application: {restore_error}"));
                rollback_errors.push(format!("application state: {active_release_error}"));
                false
            }
        },
    };
    if previous_release_is_active && let Some(helper_rollback) = context.helper_rollback {
        match restore_helper(environment, helper_rollback) {
            Ok(cleanup_warning) => helper_restore_cleanup_warning = cleanup_warning,
            Err(restore_error) => {
                rollback_errors.push(format!("privileged helper: {restore_error}"));
            }
        }
    }
    if let Some(reactivation_error) = reactivation_error {
        let helper_restore_succeeded = rollback_errors.is_empty();
        rollback_errors.push(format!("application reactivation: {reactivation_error}"));
        rollback_errors.push(format!(
            "retained failed application release at {}",
            context.paths.app_releases_dir().join(context.failed)
        ));
        if helper_restore_succeeded && let Err(restart_error) = restart_daemon() {
            rollback_errors.push(format!("daemon restart: {restart_error}"));
        }
    }
    if !rollback_errors.is_empty() {
        if let Some(helper_rollback) = context.helper_rollback {
            rollback_errors.push(format!(
                "retained helper rollback candidate at {}",
                helper_rollback.release_candidate
            ));
        }
        if let Err(error) = output.flow_end(
            Mark::Failure,
            "PV application: update failed; rollback failed",
        ) {
            rollback_errors.push(format!("failed to report rollback status: {error}"));
        }
        if let Err(error) = write_warnings(stderr, [helper_restore_cleanup_warning]) {
            rollback_errors.push(format!(
                "failed to report privileged-helper cleanup warning: {error}"
            ));
        }

        return Err(CliError::AppUpdateRollbackFailed {
            original: original_message,
            rollback: rollback_errors.join("; "),
        }
        .into());
    }
    let helper_warning = cleanup_helper_rollback(context.helper_rollback);
    let release_warning = cleanup_failed_release(context.layout, context.failed);
    let restart = restart_daemon();
    let action = if restart.is_ok() {
        "rolled back to"
    } else {
        "restored"
    };
    let mut report_errors = String::new();
    if let Err(error) = output.flow_end(
        Mark::Failure,
        format!(
            "PV application: update failed; {action} {}",
            context.previous
        ),
    ) {
        report_errors.push_str(&format!("; failed to report rollback status: {error}"));
    }
    for (target, warning) in [
        ("privileged-helper", helper_warning),
        ("privileged-helper", helper_restore_cleanup_warning),
        ("app", release_warning),
    ] {
        if let Err(error) = write_warnings(stderr, [warning]) {
            report_errors.push_str(&format!(
                "; failed to report {target} cleanup warning: {error}"
            ));
        }
    }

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

fn download_warning(error: StateError) -> String {
    format!("failed to remove temporary PV app download: {error}")
}

fn cleanup_failed_release(layout: &state::AppReleaseLayout, version: &str) -> Option<String> {
    layout
        .remove_release(version)
        .err()
        .map(|error| format!("failed to remove failed PV app release: {error}"))
}

fn write_warnings(
    stderr: &mut Output<'_>,
    warnings: impl IntoIterator<Item = Option<String>>,
) -> Result<(), ExecuteError> {
    for warning in warnings.into_iter().flatten() {
        stderr.warning(&warning)?;
    }
    Ok(())
}

fn app_update_failure_message(paths: &PvPaths, error: &ExecuteError) -> String {
    match error {
        ExecuteError::Daemon(_error) => daemon_startup_failure_message(paths)
            .unwrap_or_else(|| "daemon did not become healthy after update".to_string()),
        error => error.to_string(),
    }
}

fn daemon_startup_failure_message(paths: &PvPaths) -> Option<String> {
    let marker = read_daemon_startup_failure(paths)?;
    match marker.kind.as_str() {
        "migration_failed" => Some(format!(
            "database migration failed after update: {}",
            marker.message
        )),
        "startup_failed" => Some(format!(
            "daemon startup failed after update: {}",
            marker.message
        )),
        _ => None,
    }
}

fn read_daemon_startup_failure(paths: &PvPaths) -> Option<DaemonStartupFailureMarker> {
    let content = state::fs::read_to_string(&paths.daemon_startup_error()).ok()?;
    let marker = serde_json::from_str::<DaemonStartupFailureMarker>(&content).ok()?;
    if marker.kind.is_empty() || marker.message.is_empty() {
        return None;
    }

    Some(marker)
}

#[derive(Deserialize)]
struct DaemonStartupFailureMarker {
    kind: String,
    message: String,
}

#[derive(Serialize)]
struct UpdateCheckOutput {
    app: AppUpdateStatus,
    managed_resources: Vec<ManagedResourceUpdateCheckTrack>,
}

impl UpdateCheckOutput {
    fn write(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        let decorated = output.surface.decorated;
        output.report_heading("update --check", None)?;
        self.app.write(output)?;
        output.section("Managed Resources")?;
        if self.managed_resources.is_empty() {
            output.section_row(Mark::Idle, "none installed")?;
        }
        for resource in &self.managed_resources {
            let line = managed_resource_line(resource, decorated);
            output.section_row(resource_update_mark(resource.status), line)?;
        }
        if !decorated {
            return Ok(());
        }

        let mut updates = 0;
        let mut needs_attention = 0;
        let marks = std::iter::once(self.app.status.mark())
            .chain(self.app.helper.iter().map(|helper| helper.status.mark()))
            .chain(
                self.managed_resources
                    .iter()
                    .map(|resource| resource_update_mark(resource.status)),
            );
        for mark in marks {
            match mark {
                Mark::Success => {}
                Mark::UpdateAvailable => updates += 1,
                _ => needs_attention += 1,
            }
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
    fn write(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        let decorated = output.surface.decorated;
        let label = if decorated {
            "PV application  "
        } else {
            "PV application: "
        };
        let current = &self.current_version;
        let line = match self.status {
            UpdateStatus::Current => format!("{label}current {current}"),
            UpdateStatus::UpdateAvailable => {
                let latest = self.latest_version.as_deref().unwrap_or("unknown");
                let platform = &self.platform;
                if decorated {
                    format!("{label}update {current} → {latest} ({platform})")
                } else {
                    format!("{label}update available {current} -> {latest} ({platform})")
                }
            }
            UpdateStatus::Unavailable => format!(
                "{label}unavailable {current} ({})",
                self.reason.as_deref().unwrap_or("unknown reason")
            ),
        };
        output.status(self.status.mark(), line)?;

        if let Some(helper) = &self.helper {
            helper.write(output)?;
        }

        Ok(())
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
    fn write(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        let decorated = output.surface.decorated;
        let current = self.current_version.as_deref();
        let (summary, protocol) = match self.status {
            UpdateStatus::Current => (
                format!("current {}", current.unwrap_or("unknown")),
                Some(
                    self.current_protocol_version
                        .map_or_else(|| "unknown".to_string(), |version| version.to_string()),
                ),
            ),
            UpdateStatus::UpdateAvailable => {
                let current = current.unwrap_or("not installed");
                let latest = &self.latest_version;
                let summary = if decorated {
                    format!("update {current} → {latest}")
                } else {
                    format!("update required {current} -> {latest}")
                };
                (summary, Some(self.latest_protocol_version.to_string()))
            }
            UpdateStatus::Unavailable => (
                format!(
                    "unavailable ({})",
                    self.reason.as_deref().unwrap_or("unknown reason")
                ),
                None,
            ),
        };
        if decorated {
            output.status(self.status.mark(), format!("Privileged helper  {summary}"))?;
            if let Some(protocol) = protocol {
                output.detail(format!("protocol {protocol}"))?;
            }
        } else {
            let suffix = protocol
                .map(|version| format!(" (protocol {version})"))
                .unwrap_or_default();
            output.status(
                self.status.mark(),
                format!("Privileged helper: {summary}{suffix}"),
            )?;
        }
        Ok(())
    }
}

fn app_update_status(
    environment: &impl Environment,
    stderr: &mut Output<'_>,
) -> Result<AppUpdateStatus, ExecuteError> {
    let manifest = fetch_app_update_manifest(environment, stderr)?;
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
    let installed = installed_helper_state(environment);
    let current = match &installed {
        Ok(InstalledHelperState::Ready(status)) => Some(status),
        _ => None,
    };
    let plan = installed
        .as_ref()
        .map_err(ToString::to_string)
        .and_then(|installed| {
            helper_update_plan(
                &current_version,
                manifest.version(),
                installed,
                asset.helper(),
            )
            .map_err(|error| error.to_string())
        });
    let (helper_status, helper_reason) = match plan {
        Ok(UpdateStatus::Unavailable) => (
            UpdateStatus::Unavailable,
            Some("the older app manifest has no applicable helper repair".to_string()),
        ),
        Ok(status) => (status, None),
        Err(reason) => (UpdateStatus::Unavailable, Some(reason)),
    };
    let helper = PrivilegedHelperUpdateStatus {
        status: helper_status,
        current_version: current.map(|status| status.version.clone()),
        latest_version: asset.helper().version().to_string(),
        current_protocol_version: current.map(|status| status.protocol_version),
        latest_protocol_version: asset.helper().protocol_version(),
        download: asset.helper().download.clone(),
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

fn managed_resource_line(resource: &ManagedResourceUpdateCheckTrack, decorated: bool) -> String {
    let label = format!("{} {}", resource.resource, resource.track);
    let current = &resource.current_artifact_version;
    let latest = resource
        .latest_artifact_version
        .as_deref()
        .unwrap_or("unknown");
    let reason = resource.reason.as_deref().unwrap_or("unknown reason");
    let mut line = match resource.status {
        ResourceUpdateStatus::Current if decorated => return format!("{label}  current {current}"),
        ResourceUpdateStatus::UpdateAvailable if decorated => {
            return format!("{label}  {current} → {latest}");
        }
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

fn update_check_daemon_error(error: daemon::DaemonError) -> ExecuteError {
    match error {
        daemon::DaemonError::Io(source) if update_daemon_unavailable(&source) => {
            CliError::UpdateCheckDaemonUnavailable.into()
        }
        daemon::DaemonError::DaemonRejected { message } => {
            CliError::UpdateCheckFailed { message }.into()
        }
        error => error.into(),
    }
}

fn managed_resource_update_daemon_error(error: daemon::DaemonError) -> ExecuteError {
    match error {
        daemon::DaemonError::Io(source) if update_daemon_unavailable(&source) => {
            CliError::ManagedResourceUpdateDaemonUnavailable.into()
        }
        daemon::DaemonError::DaemonRejected { message } => {
            CliError::ManagedResourceUpdateFailed { message }.into()
        }
        error => error.into(),
    }
}
