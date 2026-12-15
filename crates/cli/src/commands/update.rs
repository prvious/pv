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

use super::{pv_paths, with_resource_http_client};
use crate::args::UpdateArgs;
use crate::environment::{Environment, app_update_manifest_url};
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
        return run_update(environment, streams);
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

        return Ok(ExitCode::SUCCESS);
    }

    check.write(&mut streams.out)?;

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

fn run_update(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let outcome = run_app_update_phase(environment, streams)?;

    match outcome {
        AppUpdateOutcome::Current { paths } => run_managed_resource_update_phase(paths, streams),
        AppUpdateOutcome::Updated { paths } => {
            let active_pv_binary = paths.active_pv_binary();
            // `--no-color` reaches the continuation only as an argument;
            // `NO_COLOR` is inherited with the environment.
            let no_color = [streams.out.surface(), streams.err.surface()]
                .iter()
                .any(|surface| surface.decorated() && !surface.color());

            reexec_managed_resource_update(environment, &active_pv_binary, no_color)
        }
    }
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
    no_color: bool,
) -> Result<ExitCode, ExecuteError> {
    let mut args = vec![MANAGED_RESOURCE_UPDATE_CONTINUATION.to_string()];
    if no_color {
        args.push("--no-color".to_string());
    }
    environment
        .exec(active_pv_binary.as_std_path(), &args)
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
    let active_version =
        layout
            .active_release()
            .map_err(|error| CliError::AppUpdateInvalidActiveRelease {
                message: error.to_string(),
            })?;
    let Some(active_version) = active_version else {
        return Err(CliError::AppUpdateInvalidActiveRelease {
            message: "active PV binary symlink is missing".to_string(),
        }
        .into());
    };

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
        .resolve_target_platform()
        .map_err(|_| AppUpdateManifestError::UnsupportedCurrentPlatform)
}

fn fetch_app_update_manifest(
    environment: &impl Environment,
    stderr: &mut Output<'_>,
) -> Result<AppUpdateManifest, ExecuteError> {
    let url = app_update_manifest_url(environment);
    let json = with_resource_http_client(environment, |client| client.get_text(&url))?;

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
    write_download_cleanup_warning(stderr, remove_file_if_exists(&path).err())?;
    Err(error)
}

fn temporary_app_download_path(paths: &PvPaths, name: &str) -> Utf8PathBuf {
    let process_id = std::process::id();
    let counter = APP_DOWNLOAD_COUNTER.fetch_add(1, Ordering::Relaxed);

    paths
        .downloads()
        .join(format!("pv-{name}-{process_id}-{counter}.tmp"))
}

fn update_state_error(error: StateError) -> ExecuteError {
    match error {
        StateError::CoordinationLockHeld { path } => CliError::CoordinationLockHeld {
            path: path.to_string(),
        }
        .into(),
        error => error.into(),
    }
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

    let _update_lock = state::UpdateLock::acquire(&paths).map_err(update_state_error)?;
    let _jobs_lock = state::JobsLock::acquire(&paths).map_err(update_state_error)?;
    state::fs::ensure_layout(&paths)?;

    let layout = state::AppReleaseLayout::new(paths.clone());
    let current_version = app_update::current_version()?;
    let previous_version = validate_active_release(&layout, &current_version)?;
    let (daemon_registration_path, _rewritten) =
        normalize_daemon_registration(environment, &paths)?;

    let manifest = fetch_app_update_manifest(environment, stderr)?;
    let platform = app_platform(environment)?;
    let asset = manifest.select_platform(platform)?;
    let _helper_lifecycle_lock = state::HelperLifecycleLock::acquire(&paths)?;
    let installed_helper = installed_helper_state(environment.privileged_helper_status())?;
    let helper_plan = helper_update_plan(
        &current_version,
        manifest.version(),
        &installed_helper,
        asset.helper(),
    )?;
    let app_update_required = manifest.version() > &current_version;
    let helper_update_required = matches!(helper_plan, HelperUpdatePlan::Update);

    if !app_update_required && !helper_update_required {
        output.flow_step(
            Mark::Done,
            format!("PV application: current {current_version}"),
        )?;
        match &installed_helper {
            InstalledHelperState::Ready(status) if manifest.version() < &current_version => {
                output.flow_step(Mark::Done, format!(
                    "Privileged helper: retained {} (protocol {}); app manifest {} is older than current PV {}",
                    status.version,
                    status.protocol_version,
                    manifest.version(),
                    current_version
                ))?
            }
            InstalledHelperState::Ready(status) => output.flow_step(
                Mark::Done,
                format!(
                    "Privileged helper: current {} (protocol {})",
                    status.version, status.protocol_version
                ),
            )?,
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

    let helper_rollback = if helper_update_required {
        Some(prepare_helper_rollback(
            &paths,
            &current_version,
            &installed_helper,
        )?)
    } else {
        None
    };
    let progress = DownloadProgressRenderer::new(stderr);
    if app_update_required {
        let downloaded = download_verified_asset(
            environment,
            &paths,
            &format!("app-{}", manifest.version()),
            manifest.version().as_str(),
            &asset.download,
            &progress,
            stderr,
        )?;
        let install = layout.install_release_binary(manifest.version().as_str(), &downloaded);
        let cleanup = remove_file_if_exists(&downloaded);
        if let Err(error) = install {
            write_download_cleanup_warning(stderr, cleanup.err())?;
            return Err(error.into());
        }
        cleanup?;
    }

    let target_release_version = if app_update_required {
        manifest.version().as_str()
    } else {
        current_version.as_str()
    };
    let stage_helper =
        |source: &Utf8Path, metadata: &HelperReleaseMetadata| -> Result<_, ExecuteError> {
            let candidate = layout.install_release_helper(target_release_version, source)?;
            metadata.write(&candidate)?;
            Ok(candidate)
        };
    let mut helper_install_cleanup_warning = None;
    if let Some(rollback) = &helper_rollback {
        let helper = asset.helper();
        let metadata = HelperReleaseMetadata::new(
            helper.version().as_str(),
            helper.protocol_version(),
            helper.download.sha256.as_str(),
        )?;
        let download = download_verified_asset(
            environment,
            &paths,
            &format!("helper-{}", helper.version()),
            &format!("helper {}", helper.version()),
            &helper.download,
            &progress,
            stderr,
        )?;
        // A new release can be staged before registration. A helper-only repair
        // must leave the active release untouched until registration succeeds.
        let candidate = if app_update_required {
            let staged = stage_helper(&download, &metadata);
            let cleanup = remove_file_if_exists(&download);
            match staged {
                Ok(candidate) => {
                    cleanup?;
                    candidate
                }
                Err(error) => {
                    write_download_cleanup_warning(stderr, cleanup.err())?;
                    write_cleanup_warning(
                        stderr,
                        layout.remove_release(target_release_version).err(),
                    )?;
                    return Err(error);
                }
            }
        } else {
            download.clone()
        };
        drop(progress);
        let cleanup_download = || {
            (!app_update_required)
                .then(|| remove_file_if_exists(&download).err())
                .flatten()
        };
        let cleanup_release = || {
            app_update_required
                .then(|| layout.remove_release(target_release_version).err())
                .flatten()
        };
        if let Err(error) = materialize_helper_rollback(rollback) {
            let download_error = cleanup_download();
            let rollback_error = cleanup_helper_rollback(Some(rollback)).err();
            let release_error = cleanup_release();
            write_download_cleanup_warning(stderr, download_error)?;
            write_helper_rollback_cleanup_warning(stderr, rollback_error)?;
            write_cleanup_warning(stderr, release_error)?;
            return Err(error.into());
        }

        super::write_administrator_step(
            stderr,
            output.surface().decorated(),
            format!(
                "Installing privileged helper {} (protocol {})",
                helper.version(),
                helper.protocol_version()
            ),
        );
        let install = environment.install_privileged_helper(
            &candidate,
            &paths.config().join("helper"),
            metadata.sha256(),
            metadata.version(),
            metadata.protocol_version(),
        );
        let outcome = match install {
            Err(error) => Err(HelperFailure::Registration(error)),
            Ok(outcome) if app_update_required => Ok(outcome),
            Ok(outcome) => stage_helper(&download, &metadata)
                .map(|_| outcome)
                .map_err(HelperFailure::Promotion),
        };
        let download_error = cleanup_download();
        match outcome {
            Ok(outcome) => {
                helper_install_cleanup_warning = outcome.cleanup_warning().map(str::to_string);
                let _ = write_download_cleanup_warning(stderr, download_error);
            }
            Err(failure) => {
                return Err(rollback_helper_update(
                    environment,
                    rollback,
                    failure,
                    download_error,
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
            write_cleanup_warning(stderr, layout.remove_release(target_release_version).err())?;
            return Err(error);
        }
        drop(progress);
    }

    if app_update_required {
        let transition_result = layout
            .activate_release(target_release_version)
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
                    failed: target_release_version,
                },
                error,
                output,
                stderr,
            );
        }
    } else {
        let _ = write_helper_rollback_cleanup_warning(
            stderr,
            cleanup_helper_rollback(helper_rollback.as_ref()).err(),
        );
    }

    if helper_update_required {
        output.flow_step(
            Mark::Done,
            format!(
                "Privileged helper: updated to {} (protocol {})",
                asset.helper().version(),
                asset.helper().protocol_version()
            ),
        )?;
        let _ = write_privileged_helper_cleanup_warning(
            stderr,
            helper_install_cleanup_warning.as_deref(),
        );
    } else if let InstalledHelperState::Ready(status) = &installed_helper {
        output.flow_step(
            Mark::Done,
            format!(
                "Privileged helper: current {} (protocol {})",
                status.version, status.protocol_version
            ),
        )?;
    }
    if !app_update_required {
        if manifest.version() < &current_version {
            output.flow_step(
                Mark::Done,
                format!(
                    "PV application: current {current_version}; app manifest {} is older",
                    manifest.version()
                ),
            )?;
        } else {
            output.flow_step(
                Mark::Done,
                format!("PV application: current {current_version}"),
            )?;
        }

        return Ok(AppUpdateOutcome::Current { paths });
    }

    output.flow_step(
        Mark::Done,
        format!(
            "PV application: updated {previous_version} -> {}",
            manifest.version()
        ),
    )?;
    output.flow_step(Mark::Done, "Daemon restarted and healthy")?;
    let _ = write_helper_rollback_cleanup_warning(
        stderr,
        cleanup_helper_rollback(helper_rollback.as_ref()).err(),
    );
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

enum HelperUpdatePlan {
    Current,
    Update,
    UnavailableOlderManifest,
}

fn helper_update_plan(
    current_app: &PvVersion,
    target_app: &PvVersion,
    installed: &InstalledHelperState,
    target: &PrivilegedHelperUpdateAsset,
) -> Result<HelperUpdatePlan, platform::PlatformError> {
    // An older manifest can only upgrade a known helper on the same protocol.
    match installed {
        InstalledHelperState::Ready(status)
            if status.protocol_version == target.protocol_version() =>
        {
            if app_update::parse_version(&status.version)
                .is_ok_and(|version| version >= *target.version())
            {
                return Ok(HelperUpdatePlan::Current);
            }
        }
        InstalledHelperState::Ready(_) if target_app < current_app => {
            return Ok(HelperUpdatePlan::Current);
        }
        _ if target_app < current_app => return Ok(HelperUpdatePlan::UnavailableOlderManifest),
        _ => {}
    }
    if target_app == current_app && target.protocol_version() != platform::HELPER_PROTOCOL_VERSION {
        return Err(platform::PlatformError::PrivilegedHelperInstallation(
            "a privileged-helper protocol change requires a matching PV application update"
                .to_string(),
        ));
    }
    Ok(HelperUpdatePlan::Update)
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
    result: Result<platform::PrivilegedHelperStatus, platform::PlatformError>,
) -> Result<InstalledHelperState, platform::PlatformError> {
    match result {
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
            if status.version != release_metadata.version()
                || status.protocol_version != release_metadata.protocol_version()
            {
                return Err(CliError::PrivilegedHelperRollbackPreflight {
                    reason: format!(
                        "registered helper {} (protocol {}) does not match active release helper {} (protocol {}); run `pv setup` before updating",
                        status.version,
                        status.protocol_version,
                        release_metadata.version(),
                        release_metadata.protocol_version()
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
    if sha256 != release_metadata.sha256() {
        return Err(CliError::InvalidPrivilegedHelperReleaseMetadata {
            path: helper_metadata_path(&source).to_string(),
            reason: format!(
                "helper checksum mismatch: expected {}, got {sha256}",
                release_metadata.sha256()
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

fn materialize_helper_rollback(rollback: &HelperRollbackPlan) -> Result<(), StateError> {
    if let Some(parent) = rollback.release_candidate.parent() {
        state::fs::ensure_user_dir(parent)?;
    }
    state::fs::copy_file_atomically(&rollback.release_path, &rollback.release_candidate)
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
                rollback.release_metadata.sha256(),
                rollback.release_metadata.version(),
                rollback.release_metadata.protocol_version(),
            )
            .map(|outcome| outcome.cleanup_warning().map(str::to_string)),
        RegisteredHelperRollback::Remove => {
            environment.remove_privileged_helper()?;
            Ok(None)
        }
    }
}

fn cleanup_helper_rollback(rollback: Option<&HelperRollbackPlan>) -> Result<(), StateError> {
    if let Some(rollback) = rollback {
        state::fs::remove_file_if_exists(&rollback.release_candidate)?;
    }

    Ok(())
}

enum HelperFailure {
    Registration(platform::PlatformError),
    Promotion(ExecuteError),
}

fn rollback_helper_update(
    environment: &impl Environment,
    rollback: &HelperRollbackPlan,
    failure: HelperFailure,
    download_error: Option<StateError>,
    release_error: Option<StateError>,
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
    let rollback_error = if errors.is_empty() {
        cleanup_helper_rollback(Some(rollback)).err()
    } else {
        errors.push(format!(
            "retained helper rollback candidate at {}",
            rollback.release_candidate
        ));
        None
    };
    let warnings = (|| {
        write_download_cleanup_warning(stderr, download_error)?;
        write_helper_rollback_cleanup_warning(stderr, rollback_error)?;
        write_privileged_helper_cleanup_warning(stderr, cleanup_warning.as_deref())?;
        write_cleanup_warning(stderr, release_error)
    })();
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
        if helper_restore_succeeded
            && let Err(restart_error) = super::daemon::restart_daemon_without_reconciliation(
                environment,
                context.paths,
                context.daemon_registration_path,
                super::daemon::DaemonHealthCheck::RequireCompatibleProtocol,
            )
        {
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
        if let Err(error) = write_privileged_helper_cleanup_warning(
            stderr,
            helper_restore_cleanup_warning.as_deref(),
        ) {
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
    let helper_cleanup_error = cleanup_helper_rollback(context.helper_rollback).err();
    let cleanup_error = context.layout.remove_release(context.failed).err();
    let restart = super::daemon::restart_daemon_without_reconciliation(
        environment,
        context.paths,
        context.daemon_registration_path,
        super::daemon::DaemonHealthCheck::RequireCompatibleProtocol,
    );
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
    if let Err(error) = write_helper_rollback_cleanup_warning(stderr, helper_cleanup_error) {
        report_errors.push_str(&format!(
            "; failed to report privileged-helper cleanup warning: {error}"
        ));
    }
    if let Err(error) =
        write_privileged_helper_cleanup_warning(stderr, helper_restore_cleanup_warning.as_deref())
    {
        report_errors.push_str(&format!(
            "; failed to report privileged-helper cleanup warning: {error}"
        ));
    }
    if let Err(error) = write_cleanup_warning(stderr, cleanup_error) {
        report_errors.push_str(&format!("; failed to report app cleanup warning: {error}"));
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

fn write_cleanup_warning(
    stderr: &mut Output<'_>,
    cleanup_error: Option<StateError>,
) -> Result<(), ExecuteError> {
    if let Some(error) = cleanup_error {
        stderr.warning(&format!("failed to remove failed PV app release: {error}"))?;
    }

    Ok(())
}

fn write_helper_rollback_cleanup_warning(
    stderr: &mut Output<'_>,
    cleanup_error: Option<StateError>,
) -> Result<(), ExecuteError> {
    if let Some(error) = cleanup_error {
        stderr.warning(&format!(
            "failed to remove privileged-helper rollback candidate: {error}"
        ))?;
    }

    Ok(())
}

fn write_privileged_helper_cleanup_warning(
    stderr: &mut Output<'_>,
    cleanup_warning: Option<&str>,
) -> Result<(), ExecuteError> {
    if let Some(warning) = cleanup_warning {
        stderr.warning(warning)?;
    }

    Ok(())
}

fn write_download_cleanup_warning(
    stderr: &mut Output<'_>,
    cleanup_error: Option<StateError>,
) -> Result<(), ExecuteError> {
    if let Some(error) = cleanup_error {
        stderr.warning(&format!(
            "failed to remove temporary PV app download: {error}"
        ))?;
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
        if !output.surface().decorated() {
            return self.write_plain(output);
        }
        output.report_heading("update --check", None)?;
        self.app.write(output)?;
        output.section("Managed Resources")?;
        if self.managed_resources.is_empty() {
            output.note("none installed")?;
        }
        for resource in &self.managed_resources {
            output.status(
                resource_update_mark(resource.status),
                match resource.status {
                    ResourceUpdateStatus::Current => format!(
                        "{} {}  current {}",
                        resource.resource, resource.track, resource.current_artifact_version
                    ),
                    ResourceUpdateStatus::UpdateAvailable => format!(
                        "{} {}  {} → {}",
                        resource.resource,
                        resource.track,
                        resource.current_artifact_version,
                        resource
                            .latest_artifact_version
                            .as_deref()
                            .unwrap_or("unknown")
                    ),
                    _ => managed_resource_line(resource),
                },
            )?;
        }

        let updates = usize::from(matches!(
            self.app.status,
            AppUpdateStatusValue::UpdateAvailable
        )) + self.app.helper.as_ref().map_or(0, |helper| {
            usize::from(matches!(
                helper.status,
                AppUpdateStatusValue::UpdateAvailable
            ))
        }) + self
            .managed_resources
            .iter()
            .filter(|resource| resource.status == ResourceUpdateStatus::UpdateAvailable)
            .count();
        let needs_attention =
            usize::from(matches!(self.app.status, AppUpdateStatusValue::Unavailable))
                + self.app.helper.as_ref().map_or(0, |helper| {
                    usize::from(matches!(helper.status, AppUpdateStatusValue::Unavailable))
                })
                + self
                    .managed_resources
                    .iter()
                    .filter(|resource| {
                        !matches!(
                            resource.status,
                            ResourceUpdateStatus::Current | ResourceUpdateStatus::UpdateAvailable
                        )
                    })
                    .count();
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

    fn write_plain(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        self.app.write(output)?;
        output.line("Managed Resources:")?;
        if self.managed_resources.is_empty() {
            output.line("  none installed")?;
            return Ok(());
        }

        for resource in &self.managed_resources {
            output.line(&format!("  {}", managed_resource_line(resource)))?;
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
    status: AppUpdateStatusValue,
    current_version: String,
    latest_version: Option<String>,
    platform: String,
    asset: Option<AppDownload>,
    helper: Option<PrivilegedHelperUpdateStatus>,
    reason: Option<String>,
}

impl AppUpdateStatus {
    fn write(&self, output: &mut Output<'_>) -> Result<(), ExecuteError> {
        if output.surface().decorated() {
            let line = match self.status {
                AppUpdateStatusValue::Current => {
                    format!("PV application  current {}", self.current_version)
                }
                AppUpdateStatusValue::UpdateAvailable => format!(
                    "PV application  update {} → {} ({})",
                    self.current_version,
                    self.latest_version.as_deref().unwrap_or("unknown"),
                    self.platform,
                ),
                AppUpdateStatusValue::Unavailable => format!(
                    "PV application  unavailable {} ({})",
                    self.current_version,
                    self.reason.as_deref().unwrap_or("unknown reason")
                ),
            };
            output.status(self.status.mark(), line)?;
            if let Some(helper) = &self.helper {
                helper.write(output)?;
            }
            return Ok(());
        }
        let line = match self.status {
            AppUpdateStatusValue::Current => {
                format!("PV application: current {}", self.current_version)
            }
            AppUpdateStatusValue::UpdateAvailable => format!(
                "PV application: update available {} -> {} ({})",
                self.current_version,
                self.latest_version.as_deref().unwrap_or("unknown"),
                self.platform,
            ),
            AppUpdateStatusValue::Unavailable => format!(
                "PV application: unavailable {} ({})",
                self.current_version,
                self.reason.as_deref().unwrap_or("unknown reason"),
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
enum AppUpdateStatusValue {
    Current,
    UpdateAvailable,
    Unavailable,
}

impl AppUpdateStatusValue {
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
    status: AppUpdateStatusValue,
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
        if output.surface().decorated() {
            let line = match self.status {
                AppUpdateStatusValue::Current => format!(
                    "Privileged helper  current {}",
                    self.current_version.as_deref().unwrap_or("unknown")
                ),
                AppUpdateStatusValue::UpdateAvailable => format!(
                    "Privileged helper  update {} → {}",
                    self.current_version.as_deref().unwrap_or("not installed"),
                    self.latest_version
                ),
                AppUpdateStatusValue::Unavailable => format!(
                    "Privileged helper  unavailable ({})",
                    self.reason.as_deref().unwrap_or("unknown reason")
                ),
            };
            output.status(self.status.mark(), line)?;
            let protocol = match self.status {
                AppUpdateStatusValue::Current => Some(
                    self.current_protocol_version
                        .map_or_else(|| "unknown".to_string(), |version| version.to_string()),
                ),
                AppUpdateStatusValue::UpdateAvailable => {
                    Some(self.latest_protocol_version.to_string())
                }
                AppUpdateStatusValue::Unavailable => None,
            };
            if let Some(protocol) = protocol {
                output.detail(format!("protocol {protocol}"))?;
            }
            return Ok(());
        }
        let line = match self.status {
            AppUpdateStatusValue::Current => format!(
                "Privileged helper: current {} (protocol {})",
                self.current_version.as_deref().unwrap_or("unknown"),
                self.current_protocol_version
                    .map_or_else(|| "unknown".to_string(), |version| version.to_string())
            ),
            AppUpdateStatusValue::UpdateAvailable => format!(
                "Privileged helper: update required {} -> {} (protocol {})",
                self.current_version.as_deref().unwrap_or("not installed"),
                self.latest_version,
                self.latest_protocol_version
            ),
            AppUpdateStatusValue::Unavailable => format!(
                "Privileged helper: unavailable ({})",
                self.reason.as_deref().unwrap_or("unknown reason")
            ),
        };
        output.status(self.status.mark(), line)?;

        Ok(())
    }
}

fn app_update_status(
    environment: &impl Environment,
    stderr: &mut Output<'_>,
) -> Result<AppUpdateStatus, ExecuteError> {
    let manifest = fetch_app_update_manifest(environment, stderr)?;
    let current_version = app_update::current_version()?;
    let platform = match app_platform(environment) {
        Ok(platform) => platform,
        Err(error) => {
            return Ok(app_update_status_unavailable(
                &current_version,
                "unsupported".to_string(),
                error.to_string(),
            ));
        }
    };
    let asset = match manifest.select_platform(platform) {
        Ok(asset) => asset,
        Err(error) => {
            return Ok(app_update_status_unavailable(
                &current_version,
                platform.to_string(),
                error.to_string(),
            ));
        }
    };
    let status = if manifest.version() > &current_version {
        AppUpdateStatusValue::UpdateAvailable
    } else {
        AppUpdateStatusValue::Current
    };
    let installed = installed_helper_state(environment.privileged_helper_status());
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
        Ok(HelperUpdatePlan::Update) => (AppUpdateStatusValue::UpdateAvailable, None),
        Ok(HelperUpdatePlan::UnavailableOlderManifest) => (
            AppUpdateStatusValue::Unavailable,
            Some("the older app manifest has no applicable helper repair".to_string()),
        ),
        Ok(HelperUpdatePlan::Current) => (AppUpdateStatusValue::Current, None),
        Err(reason) => (AppUpdateStatusValue::Unavailable, Some(reason)),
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

fn app_update_status_unavailable(
    current_version: &PvVersion,
    platform: String,
    reason: String,
) -> AppUpdateStatus {
    AppUpdateStatus {
        status: AppUpdateStatusValue::Unavailable,
        current_version: current_version.to_string(),
        latest_version: None,
        platform,
        asset: None,
        helper: None,
        reason: Some(reason),
    }
}

fn managed_resource_line(resource: &ManagedResourceUpdateCheckTrack) -> String {
    let mut line = match resource.status {
        ResourceUpdateStatus::Current => format!(
            "{} {}: current {}",
            resource.resource, resource.track, resource.current_artifact_version
        ),
        ResourceUpdateStatus::UpdateAvailable => format!(
            "{} {}: update available {} -> {}",
            resource.resource,
            resource.track,
            resource.current_artifact_version,
            resource
                .latest_artifact_version
                .as_deref()
                .unwrap_or("unknown"),
        ),
        ResourceUpdateStatus::Blocked => {
            let blocked_by = resource
                .blocked_by
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| resource.reason.clone())
                .unwrap_or_else(|| "requires newer PV".to_string());
            format!(
                "{} {}: blocked {} ({})",
                resource.resource, resource.track, resource.current_artifact_version, blocked_by
            )
        }
        ResourceUpdateStatus::Revoked => {
            let current_revocation = resource
                .current_revocation
                .as_ref()
                .map(|revocation| revocation.reason.as_str())
                .unwrap_or("revoked");
            let replacement_detail = resource
                .latest_artifact_version
                .as_ref()
                .map(|version| format!("; replacement {version}"))
                .or_else(|| resource.reason.as_ref().map(|reason| format!("; {reason}")))
                .unwrap_or_default();
            format!(
                "{} {}: revoked {} ({}){}",
                resource.resource,
                resource.track,
                resource.current_artifact_version,
                current_revocation,
                replacement_detail,
            )
        }
        ResourceUpdateStatus::Failed => format!(
            "{} {}: failed {} ({})",
            resource.resource,
            resource.track,
            resource.current_artifact_version,
            resource.reason.as_deref().unwrap_or("unknown reason"),
        ),
        ResourceUpdateStatus::Unavailable => format!(
            "{} {}: unavailable {} ({})",
            resource.resource,
            resource.track,
            resource.current_artifact_version,
            resource.reason.as_deref().unwrap_or("unknown reason"),
        ),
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
