use std::io;
use std::process::ExitCode;
use std::time::Duration;

use ::daemon::DaemonError;
use camino::{Utf8Path, Utf8PathBuf};
use resources::{
    ArtifactManifestCache, ManagedResourceCommands, ManagedResourceInstall, PhpPairInstall,
    ResourceHttpClient, ResourceName, TrackSelector, UreqResourceHttpClient,
};
use state::{Database, PvPaths, RuntimeObservedStatus, RuntimeSubject, StateError};

use crate::args::{Cli, Command};
use crate::environment::{Environment, artifact_manifest_url};
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Mark, Output, Streams};
use crate::progress::DownloadProgressRenderer;

mod ca;
mod completions;
mod composer;
mod daemon;
mod dns;
mod doctor;
mod env;
mod init;
mod jobs;
mod linux_distribution;
mod logs;
mod php;
mod project;
mod project_hooks;
mod service;
mod setup;
mod status;
mod update;
mod worktree_discovery;

pub(crate) fn execute(
    cli: Cli,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    #[cfg(target_os = "linux")]
    if matches!(cli.command, Command::Setup(_)) {
        environment.check_linux_setup_host()?;
    }
    let runtime_lifecycle_lock = acquire_runtime_lifecycle(&cli.command, environment)?;
    require_no_update_in_progress(&cli.command, environment)?;

    match cli.command {
        Command::Env(args) => env::run(args, environment, streams),
        Command::Completions(args) => Ok(completions::run(args, streams)),
        Command::Setup(args) => setup::setup(args, environment, streams),
        Command::Uninstall(args) => setup::uninstall(args, environment, streams),
        Command::DaemonEnable => daemon::start(environment, streams, daemon::StartReason::Enable),
        Command::DaemonDisable => daemon::disable(environment, streams),
        Command::DaemonRestart => daemon::start(environment, streams, daemon::StartReason::Restart),
        Command::DaemonRun => daemon::run(),
        Command::MonitorRun => daemon::run_monitor(),
        Command::MonitorGate => daemon::run_monitor_gate(),
        Command::ShimPhp(args) => php::shim(args, environment, runtime_lifecycle_lock),
        Command::ShimComposer(args) => composer::shim(args, environment, runtime_lifecycle_lock),
        Command::DnsStatus => dns::status(environment, streams),
        Command::CaStatus => ca::status(environment, streams),
        Command::CaTrust => ca::trust(environment, streams),
        Command::CaUntrust => ca::untrust(environment, streams),
        Command::Link(args) => project::link(args, environment, streams, runtime_lifecycle_lock),
        Command::HooksTrust => project::trust_hooks(environment, streams),
        Command::Init(args) => init::run(args, environment, streams),
        Command::Unlink(args) => project::unlink(args, environment, streams),
        Command::Open(args) => project::open(args, environment, streams),
        Command::ProjectEnv(args) => project::env(args, environment, streams),
        Command::Status(args) => status::run(args, environment, streams),
        Command::Logs(args) => logs::run(args, environment, streams),
        Command::Doctor(args) => doctor::run(args, environment, streams),
        Command::Jobs(args) => jobs::run(args, environment, streams),
        Command::Update(args) => update::run(args, environment, streams),
        Command::InternalUpdateManagedResources => {
            update::run_managed_resource_continuation(environment, streams)
        }
        Command::List(args) => project::list(args, environment, streams),
        Command::PhpUse(args) => php::use_track(args, environment, streams),
        Command::PhpInstall(args) => php::install(args, environment, streams),
        Command::PhpUpdate => php::update(environment, streams),
        Command::PhpRestart(args) => {
            service::restart("php", "PHP worker", args.track, environment, streams)
        }
        Command::PhpUninstall(args) => php::uninstall(args, environment, streams),
        Command::PhpList(args) => php::list(args, environment, streams),
        Command::ComposerInstall => composer::install(environment, streams),
        Command::ComposerUpdate => composer::update(environment, streams),
        Command::ComposerUninstall(args) => composer::uninstall(args, environment, streams),
        Command::Mailpit(args) => service::MAILPIT.run(args.into(), environment, streams),
        Command::Mail(args) => service::MAILPIT.run(args.into(), environment, streams),
        Command::Redis(args) => service::REDIS.run(args.into(), environment, streams),
        Command::Rustfs(args) => service::RUSTFS.run(args.into(), environment, streams),
        Command::S3(args) => service::RUSTFS.run(args.into(), environment, streams),
        Command::Mysql(args) => service::MYSQL.run(args.into(), environment, streams),
        Command::Postgres(args) => service::POSTGRES.run(args.into(), environment, streams),
        Command::Pg(args) => service::POSTGRES.run(args.into(), environment, streams),
        Command::MailpitOpen | Command::MailOpen => service::open_mailpit(environment, streams),
        Command::RustfsOpen | Command::S3Open => service::open_rustfs(environment, streams),
    }
}

fn acquire_runtime_lifecycle(
    command: &Command,
    environment: &impl Environment,
) -> Result<Option<state::RuntimeLifecycleLock>, ExecuteError> {
    // A monitor and its runtime outlive any command, so holding admission for their whole life
    // would block `daemon:disable`; their controller holds it while starting them.
    if matches!(
        command,
        Command::DaemonRun
            | Command::MonitorRun
            | Command::MonitorGate
            | Command::Uninstall(_)
            | Command::Env(_)
            | Command::Completions(_)
            | Command::Init(_)
            | Command::Logs(_)
            | Command::Status(_)
            | Command::Doctor(_)
            | Command::Jobs(_)
            | Command::DnsStatus
            | Command::CaStatus
    ) {
        return Ok(None);
    }
    let paths = pv_paths(environment)?;
    let guard = if matches!(command, Command::DaemonDisable) {
        state::RuntimeLifecycleLock::acquire_exclusive(&paths)
    } else {
        state::RuntimeLifecycleLock::acquire_shared(&paths)
    };
    guard.map(Some).map_err(coordination_lock_error)
}

fn require_no_update_in_progress(
    command: &Command,
    environment: &impl Environment,
) -> Result<(), ExecuteError> {
    if !command_blocked_during_update(command) {
        return Ok(());
    }

    let paths = pv_paths(environment)?;
    state::UpdateLock::require_no_update_in_progress(&paths).map_err(coordination_lock_error)
}

fn command_blocked_during_update(command: &Command) -> bool {
    match command {
        Command::Update(args) => args.check,
        Command::Mailpit(args) => args.blocks_update(),
        Command::Mail(args) => args.blocks_update(),
        Command::Redis(args) => args.blocks_update(),
        Command::Rustfs(args) => args.blocks_update(),
        Command::S3(args) => args.blocks_update(),
        Command::Mysql(args) => args.blocks_update(),
        Command::Postgres(args) => args.blocks_update(),
        Command::Pg(args) => args.blocks_update(),
        command => matches!(
            command,
            Command::Setup(_)
                | Command::Uninstall(_)
                | Command::InternalUpdateManagedResources
                | Command::DaemonEnable
                | Command::DaemonDisable
                | Command::DaemonRestart
                | Command::CaTrust
                | Command::CaUntrust
                | Command::Link(_)
                | Command::HooksTrust
                | Command::Unlink(_)
                | Command::PhpUse(_)
                | Command::PhpInstall(_)
                | Command::PhpUpdate
                | Command::PhpRestart(_)
                | Command::PhpUninstall(_)
                | Command::ComposerInstall
                | Command::ComposerUpdate
                | Command::ComposerUninstall(_)
        ),
    }
}

const RECONCILE_KIND: &str = "reconcile";
const SYSTEM_SCOPE: &str = "system";
const JOBS_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const DEFERRED_RECONCILIATION_WARNING: &str =
    "reconciliation deferred while another PV mutation holds the jobs lock";
const DAEMON_UNAVAILABLE_WARNING: &str =
    "PV daemon is not running; reconciliation will run after `pv setup` starts it";

fn acquire_jobs_lock(paths: &PvPaths) -> Result<state::JobsLock, ExecuteError> {
    state::JobsLock::acquire(paths).map_err(coordination_lock_error)
}

/// Submits a reconciliation request for state a command has already committed.
///
/// The command releases `jobs.lock` before notifying the daemon, so a competing
/// mutation can win the handoff and make the daemon reject this request. Retry
/// that specific rejection until the request is admitted instead of losing the
/// reconciliation for committed state. Warnings go to `stderr`.
async fn submit_reconciliation(
    paths: &PvPaths,
    scope: &str,
    stderr: &mut Output<'_>,
) -> Result<Option<::daemon::SubmittedJob>, ExecuteError> {
    let mut deferred = false;
    loop {
        let submitted = ::daemon::submit_job(paths.clone(), RECONCILE_KIND, scope).await;
        match submitted {
            Ok(job) => return Ok(Some(job)),
            Err(::daemon::DaemonError::Io(error)) if daemon_is_unavailable(&error) => {
                if stderr.surface().decorated() {
                    let _ = stderr.warning("PV is not running. Start it with `pv setup`");
                } else {
                    let _ = stderr.warning(DAEMON_UNAVAILABLE_WARNING);
                }

                return Ok(None);
            }
            Err(::daemon::DaemonError::DaemonRejected { message })
                if message.contains(paths.jobs_lock().as_str()) =>
            {
                if !deferred {
                    deferred = true;
                    let _ = stderr.warning(DEFERRED_RECONCILIATION_WARNING);
                }
                platform::clock::poll(JOBS_LOCK_RETRY_INTERVAL).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Requests system reconciliation for committed state. The job line is part
/// of the command's result; warnings go to stderr.
fn request_system_reconciliation(
    paths: &PvPaths,
    streams: &mut Streams<'_>,
) -> Result<(), ExecuteError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    if let Some(job) =
        runtime.block_on(submit_reconciliation(paths, SYSTEM_SCOPE, &mut streams.err))?
    {
        write_reconciliation_requested(&mut streams.out, &job.id)?;
    }

    Ok(())
}

/// Requests reconciliation of one Project for committed state.
fn request_project_reconciliation(
    paths: &PvPaths,
    project: &state::ProjectRecord,
    streams: &mut Streams<'_>,
) -> Result<(), ExecuteError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(request_project_reconciliation_async(
        paths, project, streams,
    ))?;
    Ok(())
}

async fn request_project_reconciliation_async(
    paths: &PvPaths,
    project: &state::ProjectRecord,
    streams: &mut Streams<'_>,
) -> Result<Option<::daemon::SubmittedJob>, ExecuteError> {
    let scope = format!("project:{}", project.id);
    let job = submit_reconciliation(paths, &scope, &mut streams.err).await?;
    if let Some(job) = &job {
        streams.out.follow_up(
            Line::from("Queued reconciliation ")
                .value(&job.id)
                .text(format!(" for {}", project_display_name(project))),
        )?;
    }

    Ok(job)
}

/// Whether the operating system refused to connect to the daemon socket, as an agent sandbox does,
/// rather than finding no daemon behind it.
fn daemon_connection_denied(error: &DaemonError) -> bool {
    matches!(error, DaemonError::Io(source) if source.kind() == io::ErrorKind::PermissionDenied)
}

/// Opens `pv.db` for a command that only reads it. Current state opens read-only, so the command
/// writes nothing and works where `~/.pv` is read-only, as inside a coding agent's sandbox. A
/// missing or outdated database is created or migrated as for any other command.
fn open_database_for_reading(paths: &PvPaths) -> Result<Database, ExecuteError> {
    match Database::open_current_read_only(paths) {
        Ok(Some(database)) => return Ok(database),
        Ok(None) => {}
        // `pv.db-wal` and `pv.db-shm` are missing and can't be created here.
        Err(error) if error.is_write_denied() => {}
        Err(error) => return Err(error.into()),
    }

    Database::open(paths).map_err(|error| {
        if error.is_write_denied() {
            CliError::StateNotWritable {
                path: paths.root().to_path_buf(),
            }
            .into()
        } else {
            error.into()
        }
    })
}

/// The name users know a Project by: its slug when resource-only, otherwise
/// its primary hostname.
fn project_display_name(project: &state::ProjectRecord) -> &str {
    if project.mode == state::ProjectMode::ResourceOnly {
        return project.slug.as_str();
    }

    project
        .primary_hostname
        .as_deref()
        .unwrap_or(project.slug.as_str())
}

/// The error for a current directory that resolves to no Project. Inside a Git checkout nested in
/// a linked Project, such as a worktree PV hasn't linked yet, it names that checkout.
fn unresolved_project_error(
    database: &Database,
    current_dir: &Utf8Path,
) -> Result<ExecuteError, ExecuteError> {
    if let Some(checkout) = state::fs::git_checkout_root(current_dir)?
        && let Some(parent) = checkout.parent()
        && database.nearest_project_for_path(parent)?.is_some()
    {
        return Ok(CliError::ProjectNotLinkedInCheckout {
            checkout: checkout.to_path_buf(),
        }
        .into());
    }

    Ok(CliError::ProjectNotResolved.into())
}

/// Reports a system file PV must not touch because it is not PV-owned or
/// cannot be inspected.
fn write_left_in_place(
    output: &mut Output<'_>,
    summary: &str,
    path: &camino::Utf8Path,
    message: Option<&str>,
) -> io::Result<()> {
    output.failure(Line::field(summary, path))?;
    if let Some(message) = message {
        output.detail(message)?;
    }
    output.detail("Leaving it in place.")
}

/// Reports a declined `--prune` confirmation, which changes nothing.
fn write_prune_cancelled(output: &mut Output<'_>) -> io::Result<()> {
    output.note("Prune cancelled.")?;
    if output.surface().decorated() {
        output.detail("·  nothing changed")?;
    }

    Ok(())
}

/// The follow-up line for an accepted system reconciliation request.
fn write_reconciliation_requested(output: &mut Output<'_>, job_id: &str) -> io::Result<()> {
    output.follow_up(Line::field("System reconciliation requested: ", job_id))
}

enum PhpAction {
    Install,
    Use,
}

fn write_php_install(
    installed: &PhpPairInstall,
    action: PhpAction,
    streams: &mut Streams<'_>,
) -> io::Result<()> {
    write_revoked_latest_warning(&installed.php, &mut streams.err);
    write_revoked_latest_warning(&installed.frankenphp, &mut streams.err);
    let output = &mut streams.out;
    let track = installed.php.track();
    let version = installed.php.artifact_version().as_str();
    if !output.surface().decorated() {
        output.success(Line::field(
            "Installed PHP track ",
            format!("{track} ({version})"),
        ))?;
        return output.success(Line::field(
            "Installed FrankenPHP track ",
            installed.frankenphp.track(),
        ));
    }
    match action {
        PhpAction::Install => {
            output.success(Line::field("PHP ", track).text(" installed · includes FrankenPHP"))
        }
        PhpAction::Use => {
            output.success(Line::field("Installed PHP and FrankenPHP track ", track))?;
            output.detail(Line::field("·  ", version))
        }
    }
}

fn write_track_install(
    name: &str,
    installed: &ManagedResourceInstall,
    streams: &mut Streams<'_>,
) -> io::Result<()> {
    write_revoked_latest_warning(installed, &mut streams.err);
    let output = &mut streams.out;
    let summary = Line::field(&format!("Installed {name} track "), installed.track());
    let version = installed.artifact_version().as_str();
    if output.surface().decorated() {
        output.success(summary)?;
        output.detail(Line::field("·  ", version))
    } else {
        output.success(summary.text(" (").value(version).text(")"))
    }
}

fn write_track_update(
    name: &str,
    installs: &[ManagedResourceInstall],
    streams: &mut Streams<'_>,
) -> io::Result<()> {
    write_revoked_latest_warnings(installs, &mut streams.err);
    let output = &mut streams.out;
    if output.surface().decorated()
        && let [install] = installs
    {
        return output.success(Line::field(
            &format!("{name} updated · "),
            install.artifact_version().as_str(),
        ));
    }
    write_updated(output, installs.len(), &format!("{name} track(s)"))?;
    for install in installs {
        output.detail(Line::field(
            &format!("{}  ", install.track()),
            install.artifact_version().as_str(),
        ))?;
    }
    Ok(())
}

fn runtime_subject_label(subject: &RuntimeSubject) -> String {
    match subject {
        RuntimeSubject::Gateway => "gateway".to_owned(),
        RuntimeSubject::PhpWorker { php_track: key }
        | RuntimeSubject::PhpRuntimeWorker {
            php_runtime_key: key,
        } => format!("worker:{key}"),
        RuntimeSubject::Resource { name, track } => format!("{name}:{track}"),
    }
}

/// A runtime's mark. A degraded runtime is a failure, as `pv status` and
/// `pv doctor` count it.
fn runtime_mark(status: Option<RuntimeObservedStatus>) -> Mark {
    match status {
        Some(RuntimeObservedStatus::Running) => Mark::Running,
        Some(RuntimeObservedStatus::Degraded | RuntimeObservedStatus::Failed) => Mark::Failure,
        Some(RuntimeObservedStatus::Pending | RuntimeObservedStatus::Stopped) | None => Mark::Idle,
    }
}

/// Announces a step that sudo will ask an administrator password for, as an
/// active stderr step like the prompt it introduces. The step must then run
/// live, without a spinner or captured rows, so the prompt stays visible.
fn write_administrator_step(stderr: &mut Output<'_>, stdout_decorated: bool, line: String) {
    if !stderr.surface().decorated() {
        return;
    }
    let _ = if stdout_decorated {
        stderr.flow_step(Mark::Active, line)
    } else {
        stderr.status(Mark::Active, line)
    };
}

/// Reports how many tracks an update changed; nothing changed is a no-op.
fn write_updated(output: &mut Output<'_>, count: usize, what: &str) -> io::Result<()> {
    let mark = if count == 0 {
        Mark::Idle
    } else {
        Mark::Success
    };
    output.status(mark, format!("Updated {count} {what}"))
}

fn daemon_is_unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn coordination_lock_error(error: StateError) -> ExecuteError {
    match error {
        StateError::CoordinationLockHeld { path } => CliError::CoordinationLockHeld {
            path: path.to_string(),
        }
        .into(),
        error => error.into(),
    }
}

fn pv_paths(environment: &impl Environment) -> Result<PvPaths, ExecuteError> {
    let home = environment.home_dir().ok_or(StateError::MissingHome)?;
    let home = Utf8PathBuf::from_path_buf(home).map_err(|path| StateError::NonUtf8Home { path })?;

    Ok(PvPaths::for_home(home))
}

fn cached_default_track(paths: &PvPaths, resource: &str) -> Result<String, ExecuteError> {
    let name = ResourceName::new(resource)?;
    let manifest = ArtifactManifestCache::new(paths.downloads()).load_cached()?;
    Ok(manifest
        .resolve_track(&name, TrackSelector::Latest)?
        .to_string())
}

fn current_dir(environment: &impl Environment) -> Result<Utf8PathBuf, ExecuteError> {
    Utf8PathBuf::from_path_buf(environment.current_dir()?)
        .map_err(|path| CliError::NonUtf8Path { path }.into())
}

fn resolve_project_path(
    path: Option<&str>,
    environment: &impl Environment,
) -> Result<Utf8PathBuf, ExecuteError> {
    match path.map(Utf8Path::new) {
        Some(path) if path.is_absolute() => Ok(path.to_owned()),
        Some(path) => Ok(current_dir(environment)?.join(path)),
        None => current_dir(environment),
    }
}

fn resource_commands(
    paths: &PvPaths,
    environment: &impl Environment,
) -> Result<ManagedResourceCommands, ExecuteError> {
    Ok(ManagedResourceCommands::new(
        paths.clone(),
        artifact_manifest_url(environment),
        environment.resolve_target_platform()?,
    ))
}

/// Keep the mutation lock through installation and release it before asking the daemon to reconcile.
fn download_resource<T>(
    paths: &PvPaths,
    environment: &impl Environment,
    stderr: &mut Output<'_>,
    operation: impl FnOnce(
        &ManagedResourceCommands,
        &dyn ResourceHttpClient,
        &DownloadProgressRenderer<'_>,
    ) -> Result<T, ExecuteError>,
) -> Result<T, ExecuteError> {
    let commands = resource_commands(paths, environment)?;
    let _lock = acquire_jobs_lock(paths)?;
    let progress = DownloadProgressRenderer::with_output(stderr);
    with_resource_http_client(environment, |client| {
        operation(&commands, client, &progress)
    })
}

fn with_resource_http_client<T>(
    environment: &impl Environment,
    operation: impl FnOnce(&dyn ResourceHttpClient) -> T,
) -> T {
    match environment.resource_http_client() {
        Some(client) => operation(client),
        None => operation(&UreqResourceHttpClient::default()),
    }
}

fn write_revoked_latest_warnings(installs: &[ManagedResourceInstall], stderr: &mut Output<'_>) {
    for install in installs {
        write_revoked_latest_warning(install, stderr);
    }
}

fn write_revoked_latest_warning(install: &ManagedResourceInstall, stderr: &mut Output<'_>) {
    let Some(revoked_latest) = install.revoked_latest.as_ref() else {
        return;
    };

    let _ = stderr.warning(&format!(
        "newest {} artifact {} for track {} was revoked ({}); installed fallback {}",
        install.resource_name(),
        revoked_latest.artifact_version,
        install.track(),
        revoked_latest.reason,
        install.artifact_version(),
    ));
}
