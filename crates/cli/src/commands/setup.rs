#[cfg(unix)]
use std::borrow::Cow;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use daemon::{block_on, run_job};
use resources::{
    ArtifactManifest, ArtifactManifestCache, ArtifactManifestSource, ManifestPolicy, ResourceName,
    TargetPlatform, TrackName, TrackSelector,
};
use state::{Database, PortOwner, PvPaths, app_release};

use super::{ca, daemon as daemon_command, dns, env};
use super::{pv_paths, with_resource_http_client};
use crate::args::{SetupArgs, UninstallArgs};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::helper_release::{HelperReleaseMetadata, metadata_path as helper_metadata_path};
#[cfg(unix)]
use crate::output::Output;
use crate::output::{CommandContext, Line, Mark, Tone};
use crate::progress::{DownloadProgressRenderer, step_spinner};
use crate::prompt;
#[cfg(unix)]
use crate::shell::Shell;
#[cfg(windows)]
pub(super) mod bundle;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
use crate::shell::shell_quote;
#[cfg(windows)]
use windows::edit_shell_integration;

const PV_ENV_START: &str = "# >>> PV ENV";
const PV_ENV_END: &str = "# <<< PV ENV";
#[cfg(unix)]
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

pub(crate) fn setup(args: SetupArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let environment = context.environment;
    let linux = cfg!(target_os = "linux");
    let paths = pv_paths(environment)?;
    state::fs::ensure_layout(&paths)?;
    let authentication = if cfg!(windows) {
        "Windows will ask for administrator approval."
    } else if linux {
        "sudo will ask for your password."
    } else {
        "macOS will ask for your password."
    };

    context
        .out
        .flow_start("setup", "PV setup", Some("system integration"))?;
    context.out.flow_step(
        Mark::Done,
        Line::field("Ensured PV state layout: ", paths.root()),
    )?;
    #[cfg(unix)]
    install_command_shims(environment, &paths)?;
    let plan = refresh_setup_artifact_manifest(&paths, context)?;

    let helper_installation_required = helper_to_install(environment, &paths)?.is_some();
    if args.non_interactive && helper_installation_required {
        return Err(CliError::SetupHelperRequiresAuthentication.into());
    }
    if helper_installation_required
        && !args.yes
        && !prompt::confirm_or(
            context,
            CliError::HelperConfirmationRequired,
            &format!(
                "Allow PV to configure local HTTPS and .test domains?\nInstalls PV's administrator helper. {authentication}"
            ),
            true,
        )?
    {
        return Err(ExecuteError::Reported);
    }

    let _helper_lifecycle_lock = state::HelperLifecycleLock::acquire(&paths)?;
    ensure_privileged_helper(&paths, helper_installation_required, context)?;
    // Setup can have waited for an application switch while asking for confirmation.
    if !args.no_path
        && app_release::active_version(&paths)?
            .is_none_or(|version| version == env!("CARGO_PKG_VERSION"))
    {
        env::install_files(&paths)?;
    }
    let mut replay = Ok(());
    edit_shell_integration(Some(&args), &paths, context)?;
    #[cfg(unix)]
    run_required_step("DNS resolver setup", context, &mut replay, dns::configure)?;
    run_required_step("port setup", context, &mut replay, |context| {
        ensure_low_ports(&paths, context)
    })?;
    run_required_step("CA trust setup", context, &mut replay, ca::trust)?;
    let has_php_default = record_setup_defaults(&paths, &plan)?;
    run_required_step("daemon registration", context, &mut replay, |context| {
        daemon_command::start(context, daemon_command::StartReason::Setup)
    })?;
    // The Windows daemon chooses the NRPT address only after both sockets bind.
    #[cfg(windows)]
    run_required_step("DNS resolver setup", context, &mut replay, dns::configure)?;
    let mut progress = DownloadProgressRenderer::with_output(&mut context.err);
    let completed = block_on(run_job(&paths, "reconcile", "system", &mut progress));
    drop(progress);
    let php_default_after_install = if has_php_default {
        Ok(true)
    } else {
        Database::open(&paths)
            .and_then(|mut database| initialize_installed_php_default(&mut database, &plan))
    };
    let completed = completed?;
    php_default_after_install?;
    let output = &mut context.out;

    if output.surface.decorated {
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
        replay?;

        return Err(ExecuteError::Reported);
    }
    replay?;
    output.flow_end(Mark::Done, "PV setup complete")?;

    Ok(())
}

fn refresh_setup_artifact_manifest(
    paths: &PvPaths,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<SetupPlan> {
    let cache = ArtifactManifestCache::new(paths.downloads());
    let manifest_url = resources::default_artifact_manifest_url();

    let refresh = with_resource_http_client(context.environment, |client| {
        cache.refresh(ManifestPolicy::AllowCached, manifest_url, client)
    })?;

    if let ArtifactManifestSource::Cached { reason } = &refresh.source {
        let _ = context.err.warning(&format!(
            "artifact manifest refresh failed ({reason}); using cached manifest at {:?}",
            cache.path()
        ));
    }

    for warning in refresh.manifest.warnings() {
        let _ = context.err.warning(warning);
    }

    resolve_plan(&refresh.manifest, context.environment.target_platform()?)
}

fn resolve_plan(
    manifest: &ArtifactManifest,
    target_platform: TargetPlatform,
) -> ExecuteResult<SetupPlan> {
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

#[cfg(unix)]
fn install_command_shims(environment: &dyn Environment, paths: &PvPaths) -> ExecuteResult<()> {
    let executable = shell_quote(current_executable(environment)?.as_str());
    for name in ["php", "composer"] {
        let path = paths.bin().join(name);
        pv_fs::write_creating_parents(
            &path,
            &format!("#!/bin/sh\nexec {executable} shim:{name} \"$@\"\n"),
        )
        .map_err(path_io_error)?;
        pv_fs::set_mode(&path, SHIM_FILE_MODE).map_err(path_io_error)?;
    }
    Ok(())
}

pub(crate) fn uninstall(
    args: UninstallArgs,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let environment = context.environment;
    let paths = pv_paths(environment)?;

    if args.prune
        && !args.force
        && !prompt::confirm_or(
            context,
            CliError::PruneRequiresTerminal,
            "Permanently remove all PV-owned state under ~/.pv?",
            false,
        )?
    {
        super::write_prune_cancelled(&mut context.out)?;
        return Ok(());
    }

    let _runtime_lifecycle_lock = state::RuntimeLifecycleLock::acquire_exclusive(&paths)
        .map_err(super::coordination_lock_error)?;
    let subtitle = if args.prune {
        "--prune"
    } else {
        "system integration"
    };
    context
        .out
        .flow_start("uninstall", "PV uninstall", Some(subtitle))?;

    let _helper_lifecycle_lock = state::HelperLifecycleLock::acquire(&paths)?;
    let mut replay = Ok(());
    run_required_step(
        "daemon removal",
        context,
        &mut replay,
        daemon_command::disable,
    )?;
    run_required_step("DNS resolver removal", context, &mut replay, dns::remove)?;
    // The daemon that listened on the DNS port is stopped by now, so the port can go.
    Database::open(&paths)?.release_port(PortOwner::Dns)?;
    // An installation without setup never wrote PV's port setting, and has no helper to ask.
    #[cfg(target_os = "linux")]
    if !matches!(
        environment.inspect_unprivileged_ports(),
        platform::UnprivilegedPortsState::Missing
    ) {
        run_required_step("port setting removal", context, &mut replay, |context| {
            environment.remove_unprivileged_ports()?;
            context.out.success("Removed PV's port setting")?;
            Ok(())
        })?;
    }
    // CA removal also cleans up macOS OpenSSL trust, so keep the helper available for it.
    run_required_step("CA trust removal", context, &mut replay, |context| {
        ca::untrust(context, ca::UntrustReason::Uninstall)
    })?;
    // sudo asks for the password in this terminal, so the step runs live
    // and is titled once it finishes, like the captured steps.
    super::write_administrator_step(
        &mut context.err,
        context.out.surface.decorated,
        "Removing privileged helper".to_string(),
    );
    environment.remove_privileged_helper()?;
    if context.out.surface.decorated {
        context
            .out
            .flow_step(Mark::Done, "privileged helper removal")?;
    }
    context.out.success("Privileged helper removed")?;
    edit_shell_integration(None, &paths, context)?;

    run_required_step("PV state removal", context, &mut replay, |context| {
        #[cfg(windows)]
        {
            ::daemon::require_runtimes_stopped(&paths)?;
            // The final cleanup process inherits this working directory and
            // resolves cmd.exe by name. Never search the invoking project.
            std::env::set_current_dir(platform::windows::system_directory()?)?;
            app_release::detach_running_release(&paths)?;
        }
        if args.prune {
            prune_state(&paths, context)
        } else {
            remove_default_state(&paths, context)
        }
    })?;

    replay?;
    context.out.flow_end(Mark::Done, "PV uninstall complete")?;

    Ok(())
}

/// Makes sure the Gateway can have ports 80 and 443: no other program holds them, and on Linux
/// the kernel lets PV open them.
fn ensure_low_ports(paths: &PvPaths, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let environment = context.environment;
    let output = &mut context.out;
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
                    #[cfg(windows)]
                    output.hint(
                        "find it",
                        &format!(
                            "Get-NetTCPConnection -State Listen -LocalPort {}",
                            port.port
                        ),
                    )?;
                    #[cfg(unix)]
                    output.hint(
                        "find it",
                        &format!("sudo lsof -nP -iTCP:{} -sTCP:LISTEN", port.port),
                    )?;
                }
            }
            output.detail("Stop the conflicting service, then run `pv setup` again.")?;
            return Err(ExecuteError::Reported);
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
                return Err(ExecuteError::Reported);
            }
            platform::UnprivilegedPortsState::Missing => {
                output.failure("PV's port setting is missing after it was written")?;
                return Err(ExecuteError::Reported);
            }
            platform::UnprivilegedPortsState::Unreadable { message } => {
                output.failure(format!("Could not read PV's port setting: {message}"))?;
                return Err(ExecuteError::Reported);
            }
        }
    }
    output.success("Ports 80 and 443 are available to PV")?;

    Ok(())
}

/// Only non-interactive steps can buffer their output until the result is known.
/// A failure to display a successful step is reported after the remaining steps run.
fn run_required_step(
    label: &str,
    context: &mut CommandContext<'_>,
    replay: &mut io::Result<()>,
    command: impl FnOnce(&mut CommandContext<'_>) -> ExecuteResult<()>,
) -> ExecuteResult<()> {
    let (active, done) = match label {
        "DNS resolver setup" => (label, ".test domains configured"),
        "port setup" => ("Getting ports 80 and 443", "Ports 80 and 443 ready"),
        "CA trust setup" => (
            "Trust local HTTPS certificates",
            "Local HTTPS certificates trusted",
        ),
        "daemon registration" => ("Start PV at login", "PV starts at login"),
        _ => (label, label),
    };
    let spinner = step_spinner(&context.err, active);
    let decorated = context.out.surface.decorated;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = if decorated {
        context.capture(&mut out, &mut err, command)
    } else {
        command(context)
    };
    spinner.finish_and_clear();

    let displayed = if decorated {
        let (mark, title) = if result.is_ok() {
            (Mark::Success, done)
        } else {
            (Mark::Failure, label)
        };
        context
            .out
            .flow_step(mark, title)
            .and_then(|()| context.out.writer().write_all(&out))
            .and_then(|()| context.err.writer().write_all(&err))
    } else {
        Ok(())
    };
    if result.is_ok() {
        if replay.is_ok() {
            *replay = displayed;
        }
        return Ok(());
    }

    let message = format!("PV stopped during {label}.");
    let stopped = if decorated {
        context.out.flow_end(Mark::Failure, message)
    } else {
        context.out.line(&message)
    };
    // A command error outranks a failure to replay its rows. A reported failure
    // relies on those rows reaching the user.
    if matches!(result, Err(ExecuteError::Reported)) {
        displayed?;
        stopped?;
    }
    result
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
    paths: &PvPaths,
    installation_authorized: bool,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let environment = context.environment;

    // Check again under the lifecycle lock. A new need for authentication must
    // go back through setup's confirmation and non-interactive checks.
    let (status, label, warning) =
        if let Some((path, metadata)) = helper_to_install(environment, paths)? {
            if !installation_authorized {
                return Err(platform::PlatformError::PrivilegedHelperInstallation(
                    "privileged-helper state changed during setup; rerun `pv setup`".to_string(),
                )
                .into());
            }
            super::write_administrator_step(
                &mut context.err,
                context.out.surface.decorated,
                format!(
                    "Installing administrator helper {} (protocol {})",
                    metadata.version, metadata.protocol_version
                ),
            );
            let outcome = environment.install_privileged_helper(
                &path,
                &paths.config().join("helper"),
                &metadata,
            )?;
            (
                outcome.status,
                "Installed privileged helper",
                outcome.cleanup_warning,
            )
        } else {
            (
                environment.privileged_helper_status()?,
                "Privileged helper: current",
                None,
            )
        };
    let version = format!("{} (protocol {})", status.version, status.protocol_version);
    if context.out.surface.decorated {
        context
            .out
            .flow_step(Mark::Success, "Administrator helper installed")?;
        context.out.detail(version)?;
    } else {
        context
            .out
            .flow_step(Mark::Done, format!("{label} {version}"))?;
    }
    if let Some(warning) = warning {
        let _ = context.err.warning(&warning);
    }
    Ok(())
}

fn helper_to_install(
    environment: &dyn Environment,
    paths: &PvPaths,
) -> ExecuteResult<Option<(Utf8PathBuf, HelperReleaseMetadata)>> {
    let path = if let Some(active_version) = app_release::active_version(paths)? {
        paths.app_release_helper(&active_version)
    } else {
        current_executable(environment)?
            .with_file_name(format!("pv-helper{}", std::env::consts::EXE_SUFFIX))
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

    match environment.privileged_helper_status() {
        Ok(status) if metadata.matches_status(&status) => return Ok(None),
        Ok(_) => {}
        Err(error) if helper_status_error_is_repairable(&error) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(Some((path, metadata)))
}

fn record_setup_defaults(paths: &PvPaths, plan: &SetupPlan) -> state::Result<bool> {
    let mut database = Database::open(paths)?;

    for (name, track) in &plan.tracks {
        database.record_default_managed_resource_track(name, track.as_str())?;
    }

    initialize_installed_php_default(&mut database, plan)
}

fn initialize_installed_php_default(
    database: &mut Database,
    plan: &SetupPlan,
) -> state::Result<bool> {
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

#[cfg(unix)]
fn edit_shell_integration(
    setup: Option<&SetupArgs>,
    paths: &PvPaths,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let output = &mut context.out;

    if setup.is_some_and(|args| args.no_path) {
        output.flow_step(
            Mark::Idle,
            "Shell profile integration skipped by --no-path.",
        )?;
        write_manual_shell_integration(output, None)?;

        return Ok(());
    }

    let shell_path = context.environment.var_os("SHELL");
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
        return Ok(());
    };

    let profile_path = shell_profile_path(paths.home(), shell);
    let existing = pv_fs::read_optional_to_string(&profile_path).map_err(path_io_error)?;
    let Some(clean) = remove_pv_env_block(existing.as_deref().unwrap_or_default()) else {
        output.flow_step(
            Mark::Failure,
            format!(
                "Shell profile has an incomplete PV ENV block; leaving it unchanged: {profile_path}"
            ),
        )?;
        return Err(ExecuteError::Reported);
    };

    let Some(args) = setup else {
        let Cow::Owned(content) = clean else {
            let message = if existing.is_some() {
                "Shell profile has no PV ENV block: "
            } else {
                "Shell profile already absent: "
            };
            output.flow_step(Mark::Idle, Line::field(message, &profile_path))?;
            return Ok(());
        };
        let backup = backup_user_file(&profile_path)?;
        pv_fs::write_creating_parents(&profile_path, &content).map_err(path_io_error)?;
        output.flow_step(Mark::Done, Line::field("Backed up shell profile: ", backup))?;
        output.flow_step(
            Mark::Done,
            Line::field("Removed shell profile integration: ", &profile_path),
        )?;
        return Ok(());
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
        return Ok(());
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
            context,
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
        let output = &mut context.out;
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

        return Ok(());
    }

    if existing.is_some() {
        let backup_path = backup_user_file(&profile_path)?;
        context.out.flow_step(
            Mark::Done,
            Line::field("Backed up shell profile: ", backup_path),
        )?;
    }
    pv_fs::write_creating_parents(&profile_path, &next_content).map_err(path_io_error)?;

    let output = &mut context.out;
    let (mark, message) = if output.surface.decorated {
        (Mark::Success, "Shell profile updated: ")
    } else {
        (Mark::Done, "Updated shell profile integration: ")
    };
    output.flow_step(mark, Line::field(message, &profile_path))?;
    write_manual_shell_integration(output, Some(shell))?;

    Ok(())
}

fn remove_default_state(paths: &PvPaths, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    state::fs::remove_daemon_socket(paths)?;

    let output = &mut context.out;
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

fn prune_state(paths: &PvPaths, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    ::daemon::require_runtimes_stopped(paths)?;
    state::fs::remove_daemon_socket(paths)?;
    let output = &mut context.out;

    if state::fs::remove_dir_all_if_exists(paths.root())? {
        output.success(Line::field("Removed PV state: ", paths.root()))?;
    } else {
        output.note(Line::field("PV state already absent: ", paths.root()))?;
    }

    Ok(())
}

#[cfg(unix)]
fn shell_profile_path(home: &Utf8Path, shell: Shell) -> Utf8PathBuf {
    match shell {
        Shell::Bash if cfg!(target_os = "linux") => home.join(".bashrc"),
        Shell::Zsh if cfg!(target_os = "linux") => home.join(".zshrc"),
        Shell::Bash => home.join(".bash_profile"),
        Shell::Fish => home.join(".config/fish/config.fish"),
        Shell::Zsh => home.join(".zprofile"),
    }
}

#[cfg(unix)]
fn shell_profile_block(shell: Shell) -> String {
    let shell_name = shell.name();
    // Bash 3.2 with errexit can exit on an unreadable file even inside "if ! .".
    // "command" makes the failure catchable if an update removes the file mid-open.
    let source = if shell == Shell::Bash {
        "command ."
    } else {
        "."
    };
    match shell {
        Shell::Bash | Shell::Zsh => format!(
            r#"{PV_ENV_START}
if [ -x "$HOME/.pv/bin/pv" ]; then
  if [ ! -f "$HOME/.pv/bin/env.sh" ] || [ -L "$HOME/.pv/bin/env.sh" ] ||
     ! {source} "$HOME/.pv/bin/env.sh" 2>/dev/null; then
    eval "$("$HOME/.pv/bin/pv" env --shell {shell_name})"
  fi
fi
{PV_ENV_END}
"#,
        ),
        Shell::Fish => format!(
            r#"{PV_ENV_START}
if test -x "$HOME/.pv/bin/pv"
  test -f "$HOME/.pv/bin/env.fish"
  and not test -L "$HOME/.pv/bin/env.fish"
  and source "$HOME/.pv/bin/env.fish" 2>/dev/null
  or eval ("$HOME/.pv/bin/pv" env --shell {shell_name} | string collect)
end
{PV_ENV_END}
"#,
        ),
    }
}

#[cfg(unix)]
fn write_manual_shell_integration(output: &mut Output<'_>, shell: Option<Shell>) -> io::Result<()> {
    if output.surface.decorated {
        let command = |shell| match shell {
            Shell::Bash => r#"eval "$(pv env --shell bash)""#,
            Shell::Zsh => r#"eval "$(pv env --shell zsh)""#,
            Shell::Fish => "pv env --shell fish | source",
        };
        if let Some(shell) = shell {
            return output.hint("Activate now", command(shell));
        }
        output.follow_up("Activate PV manually in this terminal:")?;
        for shell in [Shell::Zsh, Shell::Bash, Shell::Fish] {
            output.hint(shell.name(), command(shell))?;
        }
        return Ok(());
    }
    match shell {
        Some(shell) => output.follow_up(format!(
            "Open a new terminal, or run `pv env --shell {}` for current-session shell integration.",
            shell.name()
        )),
        None => output.follow_up(
            "Run `pv env --shell zsh`, `pv env --shell bash`, or `pv env --shell fish` for manual shell integration.",
        ),
    }
}

// Borrow the original bytes if no block exists. A partial block cannot be edited safely.
#[cfg(unix)]
fn remove_pv_env_block(content: &str) -> Option<Cow<'_, str>> {
    if !content.contains(PV_ENV_START) {
        return Some(Cow::Borrowed(content));
    }

    let mut next = String::with_capacity(content.len());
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

    (!in_block).then_some(if found {
        Cow::Owned(next)
    } else {
        Cow::Borrowed(content)
    })
}

fn current_executable(environment: &dyn Environment) -> ExecuteResult<Utf8PathBuf> {
    Utf8PathBuf::from_path_buf(environment.current_exe()?)
        .map_err(|path| CliError::NonUtf8Path { path }.into())
}

fn backup_user_file(path: &Utf8Path) -> ExecuteResult<Utf8PathBuf> {
    let file_name = path.file_name().unwrap_or("profile");
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let backup = path.with_file_name(format!("{file_name}.{timestamp}.pv.bak"));
    pv_fs::copy_file(path, &backup).map_err(path_io_error)?;
    Ok(backup)
}

fn path_io_error(error: pv_fs::Error) -> io::Error {
    io::Error::new(
        error.source.kind(),
        format!("{}: {}", error.path, error.source),
    )
}
