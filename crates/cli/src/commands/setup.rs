use std::borrow::Cow;
use std::io;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use resources::{
    ArtifactManifest, ArtifactManifestCache, ArtifactManifestSource, ResourceName, TargetPlatform,
    TrackName, TrackSelector,
};
use state::{Database, PortOwner, PvPaths, StateError};

use super::{ca, daemon as daemon_command, dns};
use super::{pv_paths, with_resource_http_client};
use crate::args::{SetupArgs, UninstallArgs};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::helper_release::{HelperReleaseMetadata, metadata_path as helper_metadata_path};
use crate::output::{Line, Mark, Output, Streams, Tone};
use crate::progress::{DownloadProgressRenderer, step_spinner};
use crate::prompt;
use crate::shell::{Shell, shell_quote};

const PV_ENV_START: &str = "# >>> PV ENV";
const PV_ENV_END: &str = "# <<< PV ENV";
const SHIM_FILE_MODE: u32 = 0o700;

const DEFAULT_SETUP_RESOURCES: &[&str] = &[
    "caddy",
    "frankenphp",
    "php",
    "mysql",
    "postgres",
    "redis",
    "mailpit",
    "rustfs",
    "composer",
];

struct SetupPlan {
    php_default_track: Option<TrackName>,
    tracks: Vec<(&'static str, TrackName)>,
    failures: Vec<String>,
}

struct PrivilegedHelperCandidate {
    path: Utf8PathBuf,
    metadata: HelperReleaseMetadata,
}

pub(crate) fn setup(
    args: SetupArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let linux = cfg!(target_os = "linux");
    let paths = pv_paths(environment)?;
    state::fs::ensure_layout(&paths)?;
    let authentication = if linux { "sudo" } else { "macOS" };

    streams
        .out
        .flow_start("setup", "PV setup", Some("system integration"))?;
    streams.out.flow_step(
        Mark::Done,
        Line::field("Ensured PV state layout: ", paths.root()),
    )?;
    install_command_shims(environment, &paths)?;
    let plan = refresh_setup_artifact_manifest(environment, &paths, streams)?;

    let helper_candidate = privileged_helper_candidate(environment, &paths)?;
    let helper_installation_required =
        privileged_helper_installation_required(environment, &helper_candidate)?;
    if args.non_interactive && helper_installation_required {
        return Err(CliError::SetupHelperRequiresAuthentication.into());
    }
    if helper_installation_required
        && !args.yes
        && !prompt::confirm_or(
            environment,
            streams,
            CliError::HelperConfirmationRequired,
            &format!(
                "Allow PV to configure local HTTPS and .test domains?\nInstalls PV's administrator helper. {authentication} will ask for your password."
            ),
            true,
        )?
    {
        return Ok(ExitCode::FAILURE);
    }

    let _helper_lifecycle_lock = state::HelperLifecycleLock::acquire(&paths)?;
    if ensure_privileged_helper(environment, &paths, helper_installation_required, streams)?
        != ExitCode::SUCCESS
    {
        return Ok(ExitCode::FAILURE);
    }
    let mut replay_error = None;
    if edit_shell_integration(Some(&args), environment, &paths, streams)? != ExitCode::SUCCESS {
        return Ok(ExitCode::FAILURE);
    }
    if !run_required_step(
        "DNS resolver setup",
        streams,
        &mut replay_error,
        |streams| dns::configure(environment, streams),
    )? {
        return Ok(ExitCode::FAILURE);
    }
    if !run_required_step("port setup", streams, &mut replay_error, |streams| {
        ensure_low_ports(environment, &paths, streams)
    })? {
        return Ok(ExitCode::FAILURE);
    }
    if !run_required_step("CA trust setup", streams, &mut replay_error, |streams| {
        ca::trust(environment, streams)
    })? {
        return Ok(ExitCode::FAILURE);
    }
    let has_php_default = record_setup_defaults(&paths, &plan)?;
    if !run_required_step(
        "daemon registration",
        streams,
        &mut replay_error,
        |streams| daemon_command::start(environment, streams, daemon_command::StartReason::Setup),
    )? {
        return Ok(ExitCode::FAILURE);
    }
    let mut progress = DownloadProgressRenderer::with_output(&mut streams.err);
    let completed =
        ::daemon::run_job_with_events_blocking(paths.clone(), "reconcile", "system", &mut progress);
    drop(progress);
    let php_default_after_install = if has_php_default {
        Ok(true)
    } else {
        Database::open(&paths)
            .and_then(|mut database| initialize_installed_php_default(&mut database, &plan))
    };
    let completed = completed?;
    php_default_after_install?;
    let output = &mut streams.out;

    if output.surface().decorated() {
        output.flow_step(
            Mark::Success,
            "Local HTTPS, .test domains and startup configured",
        )?;
        output.detail("DNS resolver · ports 80 and 443 · CA trust · daemon registration")?;
    }

    let summary = Line::from("System reconciliation completed: ")
        .prose_with_quoted_values(&completed.summary, Tone::Value);
    output.flow_step(Mark::Done, summary)?;
    if !plan.failures.is_empty() {
        output.flow_step(
            Mark::Failure,
            "Default Managed Resource planning failed for some defaults:",
        )?;
        for failure in &plan.failures {
            output.detail(format!("- {failure}"))?;
        }
        output.follow_up("PV setup completed core integrations; rerun `pv setup` after fixing the default Managed Resource manifest.")?;
        output.flow_end(Mark::Failure, "PV setup incomplete")?;
        if let Some(error) = replay_error {
            return Err(error.into());
        }

        return Ok(ExitCode::FAILURE);
    }
    if let Some(error) = replay_error {
        return Err(error.into());
    }
    output.flow_end(Mark::Done, "PV setup complete")?;

    Ok(ExitCode::SUCCESS)
}

fn refresh_setup_artifact_manifest(
    environment: &impl Environment,
    paths: &PvPaths,
    streams: &mut Streams<'_>,
) -> Result<SetupPlan, ExecuteError> {
    let cache = ArtifactManifestCache::new(paths.downloads());
    let manifest_url = resources::default_artifact_manifest_url();

    let refresh =
        with_resource_http_client(environment, |client| cache.refresh(manifest_url, client))?;

    if let ArtifactManifestSource::Cached { reason } = refresh.source() {
        let _ = streams.err.warning(&format!(
            "artifact manifest refresh failed ({reason}); using cached manifest at {:?}",
            cache.path()
        ));
    }

    for warning in refresh.manifest().warnings() {
        let _ = streams.err.warning(warning);
    }

    resolve_plan(refresh.manifest(), environment.target_platform()?)
}

fn resolve_plan(
    manifest: &ArtifactManifest,
    target_platform: TargetPlatform,
) -> Result<SetupPlan, ExecuteError> {
    let php_default = manifest.resolve_track(&ResourceName::new("php")?, TrackSelector::Latest);
    let mut tracks = Vec::new();
    let mut failures = Vec::new();
    for &name in DEFAULT_SETUP_RESOURCES {
        let resource = ResourceName::new(name)?;
        let selector = match name {
            "caddy" | "composer" => TrackSelector::Track(TrackName::new("2")?),
            "frankenphp" => match &php_default {
                Ok(track) => TrackSelector::Track((*track).clone()),
                Err(error) => {
                    failures.push(format!(
                        "could not resolve frankenphp default track from PHP default: {error}"
                    ));
                    continue;
                }
            },
            _ => TrackSelector::Latest,
        };
        let selected = manifest
            .resolve_track(&resource, selector)
            .and_then(|track| {
                manifest.select_latest(&resource, track, target_platform)?;
                Ok(track)
            });
        match selected {
            Ok(track) => tracks.push((name, track.clone())),
            Err(error) => failures.push(error.to_string()),
        }
    }

    Ok(SetupPlan {
        php_default_track: php_default.ok().cloned(),
        tracks,
        failures,
    })
}

fn install_command_shims(
    environment: &impl Environment,
    paths: &PvPaths,
) -> Result<(), ExecuteError> {
    let executable = shell_quote(current_executable(environment)?.as_str());
    for name in ["php", "composer"] {
        let path = paths.bin().join(name);
        write_user_file(
            &path,
            &format!("#!/bin/sh\nexec {executable} shim:{name} \"$@\"\n"),
        )?;
        set_command_shim_permissions(&path)?;
    }
    Ok(())
}

pub(crate) fn uninstall(
    args: UninstallArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;

    if args.prune
        && !args.force
        && !prompt::confirm_or(
            environment,
            streams,
            CliError::PruneRequiresTerminal,
            "Permanently remove all PV-owned state under ~/.pv?",
            false,
        )?
    {
        super::write_prune_cancelled(&mut streams.out)?;
        return Ok(ExitCode::SUCCESS);
    }

    let _runtime_lifecycle_lock = state::RuntimeLifecycleLock::acquire_exclusive(&paths)
        .map_err(super::coordination_lock_error)?;
    let subtitle = if args.prune {
        "--prune"
    } else {
        "system integration"
    };
    streams
        .out
        .flow_start("uninstall", "PV uninstall", Some(subtitle))?;

    let _helper_lifecycle_lock = state::HelperLifecycleLock::acquire(&paths)?;
    let mut replay_error = None;
    if !run_required_step("daemon removal", streams, &mut replay_error, |streams| {
        daemon_command::disable(environment, streams)
    })? {
        return Ok(ExitCode::FAILURE);
    }
    if !run_required_step(
        "DNS resolver removal",
        streams,
        &mut replay_error,
        |streams| dns::remove(environment, streams),
    )? {
        return Ok(ExitCode::FAILURE);
    }
    // The daemon that listened on the DNS port is stopped by now, so the port can go.
    Database::open(&paths)?.release_port(PortOwner::Dns)?;
    // An installation without setup never wrote PV's port setting, and has no helper to ask.
    #[cfg(target_os = "linux")]
    if !matches!(
        environment.inspect_unprivileged_ports(),
        platform::UnprivilegedPortsState::Missing
    ) && !run_required_step(
        "port setting removal",
        streams,
        &mut replay_error,
        |streams| {
            environment.remove_unprivileged_ports()?;
            streams.out.success("Removed PV's port setting")?;
            Ok(ExitCode::SUCCESS)
        },
    )? {
        return Ok(ExitCode::FAILURE);
    }
    // CA removal also cleans up macOS OpenSSL trust, so keep the helper available for it.
    if !run_required_step("CA trust removal", streams, &mut replay_error, |streams| {
        ca::untrust_for_uninstall(environment, streams)
    })? {
        return Ok(ExitCode::FAILURE);
    }
    // sudo asks for the password in this terminal, so the step runs live
    // and is titled once it finishes, like the captured steps.
    super::write_administrator_step(
        &mut streams.err,
        streams.out.surface().decorated(),
        "Removing privileged helper".to_string(),
    );
    environment.remove_privileged_helper()?;
    if streams.out.surface().decorated() {
        streams
            .out
            .flow_step(Mark::Done, "privileged helper removal")?;
    }
    streams.out.success("Privileged helper removed")?;
    if edit_shell_integration(None, environment, &paths, streams)? != ExitCode::SUCCESS {
        return Ok(ExitCode::FAILURE);
    }

    run_required_step("PV state removal", streams, &mut replay_error, |streams| {
        if args.prune {
            prune_state(&paths, streams)?;
        } else {
            remove_default_state(&paths, streams)?;
        }

        Ok(ExitCode::SUCCESS)
    })?;

    if let Some(error) = replay_error {
        return Err(error.into());
    }
    streams.out.flow_end(Mark::Done, "PV uninstall complete")?;

    Ok(ExitCode::SUCCESS)
}

/// Runs one required setup or uninstall step. A terminal stderr shows a
/// spinner while it runs. Decorated stdout then places its rows under a title
/// marked with the outcome and closes a failed flow with the stop line. Plain
/// stdout streams rows as they happen and writes the stop line for a failing
/// exit code. A step that needs sudo or a prompt must not run here.
/// Makes sure the Gateway can have ports 80 and 443: no other program holds them, and on Linux
/// the kernel lets PV open them.
fn ensure_low_ports(
    environment: &impl Environment,
    paths: &PvPaths,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let output = &mut streams.out;
    let registration = platform::inspect_daemon_registration_file(
        &daemon_command::daemon_registration_path(environment)?,
        Some(&platform::DaemonRegistrationConfig::for_paths(paths)),
    );
    // PV's own registered daemon may hold the ports. A conflict then shows on the Gateway and in
    // `pv doctor` instead.
    if !matches!(
        registration,
        platform::DaemonRegistrationFileState::Current { .. }
    ) {
        let inspection = environment.inspect_low_ports()?;
        if inspection.ports.iter().any(|port| !port.available) {
            output.failure("Ports 80 and 443 are not free")?;
            for port in inspection.ports.iter().filter(|port| !port.available) {
                output.detail(port.conflict_message())?;
                if port.owners.is_empty() {
                    output.hint(
                        "find it",
                        &format!("sudo lsof -nP -iTCP:{} -sTCP:LISTEN", port.port),
                    )?;
                }
            }
            output.detail("Stop the conflicting service, then run `pv setup` again.")?;
            return Ok(ExitCode::FAILURE);
        }
    }
    #[cfg(target_os = "linux")]
    if environment.inspect_unprivileged_ports() != platform::UnprivilegedPortsState::Current {
        environment.apply_unprivileged_ports()?;
        match environment.inspect_unprivileged_ports() {
            platform::UnprivilegedPortsState::Current => {
                output.success("Let PV open ports 80 and 443")?;
            }
            platform::UnprivilegedPortsState::Overridden { value, files } => {
                output.failure(format!(
                    "The kernel still keeps ports below {value} from PV"
                ))?;
                for file in files {
                    output.detail(format!("set by {file}"))?;
                }
                output.detail("Remove or change those files, then run `pv setup` again.")?;
                return Ok(ExitCode::FAILURE);
            }
            platform::UnprivilegedPortsState::Missing => {
                output.failure("PV's port setting is missing after it was written")?;
                return Ok(ExitCode::FAILURE);
            }
            platform::UnprivilegedPortsState::Unreadable { message } => {
                output.failure(format!("Could not read PV's port setting: {message}"))?;
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    output.success("Ports 80 and 443 are available to PV")?;

    Ok(ExitCode::SUCCESS)
}

fn run_required_step(
    label: &str,
    streams: &mut Streams<'_>,
    replay_error: &mut Option<io::Error>,
    command: impl FnOnce(&mut Streams<'_>) -> Result<ExitCode, ExecuteError>,
) -> Result<bool, ExecuteError> {
    let active_label = match label {
        "port setup" => "Getting ports 80 and 443",
        "CA trust setup" => "Trust local HTTPS certificates",
        "daemon registration" => "Start PV at login",
        _ => label,
    };
    let spinner = step_spinner(&streams.err, active_label);
    if !streams.out.surface().decorated() {
        let result = command(streams);
        spinner.finish_and_clear();
        if matches!(&result, Ok(exit_code) if *exit_code == ExitCode::SUCCESS) {
            return Ok(true);
        }
        let stopped = streams.out.line(&format!("PV stopped during {label}."));
        let _exit_code = result?;
        stopped?;

        return Ok(false);
    }

    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = streams.capture(&mut out, &mut err, command);
    spinner.finish_and_clear();
    let succeeded = matches!(result, Ok(exit_code) if exit_code == ExitCode::SUCCESS);
    let mark = if succeeded {
        Mark::Success
    } else {
        Mark::Failure
    };
    let displayed_label = if succeeded {
        match label {
            "DNS resolver setup" => ".test domains configured",
            "port setup" => "Ports 80 and 443 ready",
            "CA trust setup" => "Local HTTPS certificates trusted",
            "daemon registration" => "PV starts at login",
            _ => label,
        }
    } else {
        label
    };
    // The step's own error outranks a failure to replay its rows.
    let replayed = streams
        .out
        .flow_step(mark, displayed_label)
        .and_then(|()| streams.out.writer().write_all(&out))
        .and_then(|()| streams.err.writer().write_all(&err));
    if succeeded {
        // A display failure cannot undo the completed step or skip later work.
        if let Err(error) = replayed {
            replay_error.get_or_insert(error);
        }
        return Ok(true);
    }
    let stopped = streams
        .out
        .flow_end(Mark::Failure, format!("PV stopped during {label}."));
    let _exit_code = result?;
    replayed?;
    stopped?;

    Ok(false)
}

fn privileged_helper_installation_required(
    environment: &impl Environment,
    candidate: &PrivilegedHelperCandidate,
) -> Result<bool, ExecuteError> {
    match environment.privileged_helper_status() {
        Ok(status) => Ok(status.version != candidate.metadata.version()
            || status.protocol_version != candidate.metadata.protocol_version()),
        Err(error) if helper_status_error_is_repairable(&error) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn helper_status_error_is_repairable(error: &platform::PlatformError) -> bool {
    matches!(
        error,
        platform::PlatformError::PrivilegedHelperUnavailable
            | platform::PlatformError::PrivilegedHelperProtocolMismatch { .. }
            | platform::PlatformError::PrivilegedHelperRejected { .. }
            | platform::PlatformError::PrivilegedHelperRemote { .. }
            | platform::PlatformError::PrivilegedHelperIo(_)
            | platform::PlatformError::PrivilegedHelperProtocol(_)
            | platform::PlatformError::SystemIntegration(_)
    )
}

fn ensure_privileged_helper(
    environment: &impl Environment,
    paths: &PvPaths,
    installation_required: bool,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let candidate = privileged_helper_candidate(environment, paths)?;
    let current_installation_required =
        privileged_helper_installation_required(environment, &candidate)?;
    if !current_installation_required {
        let status = environment.privileged_helper_status()?;
        if streams.out.surface().decorated() {
            streams
                .out
                .flow_step(Mark::Success, "Administrator helper installed")?;
            streams.out.detail(format!(
                "{} (protocol {})",
                status.version, status.protocol_version
            ))?;
        } else {
            streams.out.flow_step(
                Mark::Done,
                format!(
                    "Privileged helper: current {} (protocol {})",
                    status.version, status.protocol_version
                ),
            )?;
        }

        return Ok(ExitCode::SUCCESS);
    }
    if !installation_required {
        return Err(platform::PlatformError::PrivilegedHelperInstallation(
            "privileged-helper state changed during setup; rerun `pv setup`".to_string(),
        )
        .into());
    }
    super::write_administrator_step(
        &mut streams.err,
        streams.out.surface().decorated(),
        format!(
            "Installing administrator helper {} (protocol {})",
            candidate.metadata.version(),
            candidate.metadata.protocol_version()
        ),
    );
    let prepared_directory = paths.config().join("helper");
    let install_outcome = environment.install_privileged_helper(
        &candidate.path,
        &prepared_directory,
        candidate.metadata.sha256(),
        candidate.metadata.version(),
        candidate.metadata.protocol_version(),
    )?;
    let status = install_outcome.status();
    if streams.out.surface().decorated() {
        streams
            .out
            .flow_step(Mark::Success, "Administrator helper installed")?;
        streams.out.detail(format!(
            "{} (protocol {})",
            status.version, status.protocol_version
        ))?;
    } else {
        streams.out.flow_step(
            Mark::Done,
            format!(
                "Installed privileged helper {} (protocol {})",
                status.version, status.protocol_version,
            ),
        )?;
    }
    if let Some(warning) = install_outcome.cleanup_warning() {
        let _ = streams.err.warning(warning);
    }

    Ok(ExitCode::SUCCESS)
}

fn privileged_helper_candidate(
    environment: &impl Environment,
    paths: &PvPaths,
) -> Result<PrivilegedHelperCandidate, ExecuteError> {
    let layout = state::AppReleaseLayout::new(paths.clone());
    let path = if let Some(active_version) = layout.active_release()? {
        paths.app_release_helper(&active_version)
    } else {
        current_executable(environment)?.with_file_name("pv-helper")
    };
    let metadata_path = helper_metadata_path(&path);
    if !state::fs::path_entry_exists(&metadata_path)? {
        return Err(CliError::InvalidPrivilegedHelperReleaseMetadata {
            path: metadata_path.to_string(),
            reason: "release metadata is missing; reinstall PV before running `pv setup`"
                .to_string(),
        }
        .into());
    }
    let metadata = HelperReleaseMetadata::read(&path)?;

    Ok(PrivilegedHelperCandidate { path, metadata })
}

fn record_setup_defaults(paths: &PvPaths, plan: &SetupPlan) -> Result<bool, StateError> {
    let mut database = Database::open(paths)?;

    for (name, track) in &plan.tracks {
        database.record_default_managed_resource_track(name, track.as_str())?;
    }

    initialize_installed_php_default(&mut database, plan)
}

fn initialize_installed_php_default(
    database: &mut Database,
    plan: &SetupPlan,
) -> Result<bool, StateError> {
    if database.global_php_default_track()?.is_some() {
        return Ok(true);
    }
    let tracks = database.managed_resource_tracks()?;
    let manifest_default = plan.php_default_track.as_ref().map(TrackName::as_str);
    let installed = tracks.iter().filter(|track| track.is_installed());
    let selected = installed
        .clone()
        .filter(|track| track.resource_name == "php")
        .filter(|php| {
            installed
                .clone()
                .any(|worker| worker.resource_name == "frankenphp" && worker.track == php.track)
        })
        .map(|track| track.track.as_str())
        .max_by_key(|track| {
            let version = track.split_once('.').and_then(|(major, minor)| {
                Some((major.parse::<u64>().ok()?, minor.parse::<u64>().ok()?))
            });
            (Some(*track) == manifest_default, version, *track)
        });
    if let Some(track) = selected {
        database.initialize_global_php_default_track(track)?;
    }

    Ok(selected.is_some())
}

fn edit_shell_integration(
    setup: Option<&SetupArgs>,
    environment: &impl Environment,
    paths: &PvPaths,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let output = &mut streams.out;

    if setup.is_some_and(|args| args.no_path) {
        output.flow_step(
            Mark::Idle,
            "Shell profile integration skipped by --no-path.",
        )?;
        write_manual_shell_integration(output, None)?;

        return Ok(ExitCode::SUCCESS);
    }

    let shell_path = environment.var_os("SHELL");
    let Some(shell) = shell_path.as_deref().and_then(Shell::detect) else {
        let action = if setup.is_some() {
            "skipped"
        } else {
            "not inspected"
        };
        let reason = match shell_path {
            None => "because $SHELL is not set.".to_string(),
            Some(path) => format!("for unsupported shell: {}", path.to_string_lossy()),
        };
        output.flow_step(
            Mark::Idle,
            format!("Shell profile integration {action} {reason}"),
        )?;
        if setup.is_some() {
            write_manual_shell_integration(output, None)?;
        }
        return Ok(ExitCode::SUCCESS);
    };

    let profile_path = shell_profile_path(paths.home(), shell);
    let existing = read_user_file(&profile_path)?;
    let Some(clean) = remove_pv_env_block(existing.as_deref().unwrap_or_default()) else {
        output.flow_step(
            Mark::Failure,
            format!(
                "Shell profile has an incomplete PV ENV block; leaving it unchanged: {profile_path}"
            ),
        )?;
        return Ok(ExitCode::FAILURE);
    };

    let Some(args) = setup else {
        let Cow::Owned(content) = clean else {
            let message = if existing.is_some() {
                "Shell profile has no PV ENV block: "
            } else {
                "Shell profile already absent: "
            };
            output.flow_step(Mark::Idle, Line::field(message, &profile_path))?;
            return Ok(ExitCode::SUCCESS);
        };
        let backup = backup_user_file(&profile_path)?;
        write_user_file(&profile_path, &content)?;
        output.flow_step(Mark::Done, Line::field("Backed up shell profile: ", backup))?;
        output.flow_step(
            Mark::Done,
            Line::field("Removed shell profile integration: ", &profile_path),
        )?;
        return Ok(ExitCode::SUCCESS);
    };

    let block = shell_profile_block(shell);
    let next_content = if clean.trim().is_empty() {
        block.clone()
    } else {
        format!("{}\n\n{block}", clean.trim_end_matches('\n'))
    };
    if existing.as_ref() == Some(&next_content) {
        output.flow_step(
            Mark::Done,
            Line::field("Shell profile integration already current: ", &profile_path),
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let action = match clean {
        Cow::Owned(_) => "repair",
        Cow::Borrowed(_) if existing.is_some() => "update",
        Cow::Borrowed(_) => "create",
    };

    if args.non_interactive {
        return Err(CliError::ShellProfileChangeNonInteractive {
            action,
            path: profile_path.to_string(),
        }
        .into());
    }

    if !args.yes
        && !prompt::confirm_or(
            environment,
            streams,
            CliError::ShellProfileConfirmationRequired {
                action,
                path: profile_path.to_string(),
            },
            &format!(
                "Add PV to your shell profile ({action})?\nUpdates {profile_path} so PHP and Composer work in new terminals."
            ),
            true,
        )?
    {
        let output = &mut streams.out;
        output.flow_step(Mark::Idle, "Shell profile edit declined.")?;
        let instruction = if action == "repair" {
            "Remove the old PV ENV block, then add this one at the end of "
        } else {
            "Add this block at the end of "
        };
        output.follow_up(
            Line::field(instruction, &profile_path)
                .text(" after a blank line if there is other content."),
        )?;
        for line in block.lines() {
            output.line(line)?;
        }

        return Ok(ExitCode::SUCCESS);
    }

    if existing.is_some() {
        let backup_path = backup_user_file(&profile_path)?;
        streams.out.flow_step(
            Mark::Done,
            Line::field("Backed up shell profile: ", backup_path),
        )?;
    }
    write_user_file(&profile_path, &next_content)?;

    let output = &mut streams.out;
    output.flow_step(
        if output.surface().decorated() {
            Mark::Success
        } else {
            Mark::Done
        },
        Line::field(
            if output.surface().decorated() {
                "Shell profile updated: "
            } else {
                "Updated shell profile integration: "
            },
            &profile_path,
        ),
    )?;
    write_manual_shell_integration(output, Some(shell))?;

    Ok(ExitCode::SUCCESS)
}

fn remove_default_state(paths: &PvPaths, streams: &mut Streams<'_>) -> Result<(), ExecuteError> {
    state::fs::remove_daemon_socket(paths)?;

    let output = &mut streams.out;
    for (label, path) in [
        ("PV app binaries and shims", paths.bin()),
        ("runtime metadata", paths.run()),
        ("generated configs", paths.config()),
        ("download cache", paths.downloads()),
    ] {
        if state::fs::remove_dir_all_if_exists(path)? {
            output.success(Line::field(&format!("Removed {label}: "), path))?;
        } else {
            output.note(Line::field(&format!("{label} already absent: "), path))?;
        }
    }
    output.note("Preserved logs, pv.db, certificates, Composer home/cache, and resources data.")?;

    Ok(())
}

fn prune_state(paths: &PvPaths, streams: &mut Streams<'_>) -> Result<(), ExecuteError> {
    ::daemon::require_runtimes_stopped(paths)?;
    state::fs::remove_daemon_socket(paths)?;
    let output = &mut streams.out;

    if state::fs::remove_dir_all_if_exists(paths.root())? {
        output.success(Line::field("Removed PV state: ", paths.root()))?;
    } else {
        output.note(Line::field("PV state already absent: ", paths.root()))?;
    }

    Ok(())
}

fn shell_profile_path(home: &Utf8Path, shell: Shell) -> Utf8PathBuf {
    match shell {
        Shell::Bash if cfg!(target_os = "linux") => home.join(".bashrc"),
        Shell::Zsh if cfg!(target_os = "linux") => home.join(".zshrc"),
        Shell::Bash => home.join(".bash_profile"),
        Shell::Fish => home.join(".config/fish/config.fish"),
        Shell::Zsh => home.join(".zprofile"),
    }
}

fn shell_profile_block(shell: Shell) -> String {
    match shell {
        Shell::Bash | Shell::Zsh => format!(
            r#"{PV_ENV_START}
if [ -x "$HOME/.pv/bin/pv" ]; then
  eval "$("$HOME/.pv/bin/pv" env --shell {shell_name})"
fi
{PV_ENV_END}
"#,
            shell_name = shell_name(shell),
        ),
        Shell::Fish => format!(
            r#"{PV_ENV_START}
if test -x "$HOME/.pv/bin/pv"
  eval ("$HOME/.pv/bin/pv" env --shell {shell_name} | string collect)
end
{PV_ENV_END}
"#,
            shell_name = shell_name(shell),
        ),
    }
}

fn write_manual_shell_integration(output: &mut Output<'_>, shell: Option<Shell>) -> io::Result<()> {
    if output.surface().decorated() {
        return match shell {
            Some(Shell::Zsh) => output.hint("Activate now", "eval \"$(pv env --shell zsh)\""),
            Some(Shell::Bash) => output.hint("Activate now", "eval \"$(pv env --shell bash)\""),
            Some(Shell::Fish) => output.hint("Activate now", "pv env --shell fish | source"),
            None => {
                output.follow_up("Activate PV manually in this terminal:")?;
                output.hint("zsh", "eval \"$(pv env --shell zsh)\"")?;
                output.hint("bash", "eval \"$(pv env --shell bash)\"")?;
                output.hint("fish", "pv env --shell fish | source")
            }
        };
    }
    match shell {
        Some(shell) => output.follow_up(format!(
            "Open a new terminal, or run `pv env --shell {}` for current-session shell integration.",
            shell_name(shell)
        )),
        None => output.follow_up(
            "Run `pv env --shell zsh`, `pv env --shell bash`, or `pv env --shell fish` for manual shell integration.",
        ),
    }
}

// Borrow the original bytes if no block exists. A partial block cannot be edited safely.
fn remove_pv_env_block(content: &str) -> Option<Cow<'_, str>> {
    let mut next = String::new();
    let mut found = false;
    let mut in_block = false;
    for line in content.lines() {
        match (line.trim(), in_block) {
            (PV_ENV_START, false) => {
                found = true;
                in_block = true;
            }
            (PV_ENV_START, true) => return None,
            (PV_ENV_END, true) => in_block = false,
            (_, true) => {}
            (_, false) => {
                next.push_str(line);
                next.push('\n');
            }
        }
    }

    if in_block {
        None
    } else if found {
        Some(Cow::Owned(next))
    } else {
        Some(Cow::Borrowed(content))
    }
}

fn shell_name(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => "bash",
        Shell::Fish => "fish",
        Shell::Zsh => "zsh",
    }
}

fn current_executable(environment: &impl Environment) -> Result<Utf8PathBuf, ExecuteError> {
    Utf8PathBuf::from_path_buf(environment.current_exe()?)
        .map_err(|path| CliError::NonUtf8Path { path }.into())
}

fn backup_user_file(path: &Utf8Path) -> Result<Utf8PathBuf, ExecuteError> {
    let backup_path = backup_path(path);

    copy_user_file(path, &backup_path)?;

    Ok(backup_path)
}

fn backup_path(path: &Utf8Path) -> Utf8PathBuf {
    let file_name = path.file_name().unwrap_or("profile");
    let timestamp = timestamp_suffix();

    path.with_file_name(format!("{file_name}.{timestamp}.pv.bak"))
}

fn timestamp_suffix() -> String {
    let timestamp = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs(),
        Err(_error) => 0,
    };

    timestamp.to_string()
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI shell integration helper owns user profile reads"
)]
fn read_user_file(path: &Utf8Path) -> Result<Option<String>, ExecuteError> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(path_io_error(path, error).into()),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI setup owns user profile and command shim writes"
)]
fn write_user_file(path: &Utf8Path, content: &str) -> Result<(), ExecuteError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| path_io_error(parent, source))?;
    }
    std::fs::write(path, content).map_err(|source| path_io_error(path, source).into())
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI setup helper owns PV command shim permission updates"
)]
fn set_command_shim_permissions(path: &Utf8Path) -> Result<(), ExecuteError> {
    use std::os::unix::fs::PermissionsExt as _;

    let permissions = std::fs::Permissions::from_mode(SHIM_FILE_MODE);
    std::fs::set_permissions(path, permissions).map_err(|source| path_io_error(path, source).into())
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI shell integration helper owns user profile backups"
)]
fn copy_user_file(source: &Utf8Path, destination: &Utf8Path) -> Result<(), ExecuteError> {
    std::fs::copy(source, destination)
        .map(|_bytes| ())
        .map_err(|error| path_io_error(destination, error).into())
}

fn path_io_error(path: &Utf8Path, source: io::Error) -> io::Error {
    io::Error::new(source.kind(), format!("{path}: {source}"))
}
