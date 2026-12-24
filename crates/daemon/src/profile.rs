//! The worker owns admission. The daemon only arms or stops a rule and
//! records its progress for readers, independently of the initiating CLI.
mod storage;

use std::io;
use std::time::Duration;

use hyper::Method;
use platform::clock::{self, Limit};
use protocol::{ProfileAction, ProfileMetrics, ProfileStatus, WebProfile};
use serde_json::json;
use state::{
    Database, ProjectMode, ProjectRecord, PvPaths, fs, installed_release, php_runtime_key,
};
use tokio::task::JoinSet;

use crate::reconciliation::ReconciliationQueue;
use crate::{DaemonError, Result, caddy_admin, client, gateway, structured_log};

use storage::Source;
pub use storage::{Progress, Recording, find, history};

pub const RECORDING_SECONDS: u64 = 300;
pub const MISSING_EXTENSION: &str = "this PHP build does not include the PV profiler. Run `pv php:update` to install a profiling-capable PHP pair";
pub const PROFILE_OBSERVATION: Limit =
    Limit::new("profile observation", Duration::from_millis(250));
// Reply within the client’s daemon response timeout, including a slow worker.
const WORKER_TIMEOUT: Limit = Limit::new("profile worker control", Duration::from_secs(2));
const FINALIZE_GRACE: Duration = Duration::from_secs(2);

fn error(message: impl Into<String>) -> DaemonError {
    DaemonError::Profile(message.into())
}

pub async fn control(
    paths: &PvPaths,
    project_id: &str,
    action: ProfileAction,
) -> Result<ProfileStatus> {
    match client::profile(paths, project_id, action).await {
        Err(DaemonError::DaemonRejected { message }) => Err(error(message)),
        Err(DaemonError::Io(source))
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Err(error(
                "profiling requires the PV daemon. Run `pv daemon:restart` or `pv setup`",
            ))
        }
        result => result,
    }
}

fn worker_source(
    paths: &PvPaths,
    database: &Database,
    project: &ProjectRecord,
    settings: WebProfile,
) -> Result<(Source, u32)> {
    if project.proxy_port.is_some() || project.mode != ProjectMode::Served || project.is_held() {
        return Err(error(
            "web profiling requires a Project served by PV's PHP worker",
        ));
    }
    project.served_hostname()?;
    let runtime = &project.php_runtime;
    let track = runtime
        .track
        .as_deref()
        .ok_or_else(|| error("this Project has no active PHP runtime"))?;
    let tracks = database.managed_resource_tracks()?;
    let release = installed_release(&tracks, "frankenphp", track)
        .ok_or_else(|| error("FrankenPHP is not installed for this Project"))?;
    if !fs::path_is_file(&release.join(resources::php_extensions::SPX_EXTENSION_PATH))? {
        return Err(error(MISSING_EXTENSION));
    }
    let worker = php_runtime_key(track, &runtime.loaded_extensions)?;
    let pid = gateway::profile_worker(paths, database, project, &worker, release)?;
    Ok((Source::Web { worker, settings }, pid))
}

fn prepare(paths: &PvPaths, project_id: &str, action: ProfileAction) -> Result<Recording> {
    let database = Database::open(paths)?;
    let project = database
        .project_by_id(project_id)?
        .ok_or_else(|| error("Project is no longer linked"))?;
    let (source, pid) = match action {
        ProfileAction::Start(settings) => worker_source(paths, &database, &project, settings)?,
        ProfileAction::Command { pid, metrics } => {
            gateway::profile_workers(paths)?;
            (Source::Command { metrics }, pid)
        }
        ProfileAction::Stop { id } => return find(paths, project_id, &id),
    };
    Recording::new(project, source, pid)
}

pub(crate) async fn handle(
    queue: &ReconciliationQueue,
    project: &str,
    action: ProfileAction,
    observer: &mut Option<Recording>,
) -> Result<ProfileStatus> {
    let paths = &queue.paths;
    let stop = matches!(action, ProfileAction::Stop { .. });
    let _routes = (!stop).then(|| queue.read_routes()).transpose()?;
    let recording = prepare(paths, project, action)?;
    if stop {
        if recording.web().is_none() {
            return Err(error("only a web recording can be stopped"));
        }
        // If status was damaged, the manifest still identifies the exact
        // worker and rule. A missing status must never prevent a stop.
        if let Ok(progress) = recording.progress(paths)
            && progress.complete()
        {
            return Ok(progress.status);
        }
        return worker(paths, &recording, Method::DELETE).await;
    }

    let status = recording.initial_status();
    recording.create(paths, &Progress::new(status.clone()))?;
    if recording.web().is_some()
        && let Err(failure) = worker(paths, &recording, Method::POST).await
    {
        if matches!(failure, DaemonError::Profile(_)) {
            // The matcher explicitly rejected the request before arming it.
            fs::remove_dir_all_if_exists(&recording.directory(paths))?;
        } else {
            // A lost reply may still have armed the worker. Use the same
            // observer to stop that ID and drain any requests it admitted.
            *observer = Some(recording);
        }
        return Err(failure);
    }
    *observer = Some(recording);
    Ok(status)
}

async fn worker(paths: &PvPaths, recording: &Recording, method: Method) -> Result<ProfileStatus> {
    let Source::Web { worker, settings } = &recording.source else {
        return Err(error("no PHP worker for this command"));
    };
    let starting = method == Method::POST;
    let (uri, body) = if starting {
        let (route_method, path) = settings.filter().map_err(error)?;
        let body = serde_json::to_vec(&json!({
            "id": recording.id,
            "project": recording.project_id,
            "method": route_method,
            "path": path,
            "limit": settings.next.map_or(0, |count| count.get()),
            "seconds": RECORDING_SECONDS,
            "metrics": settings.metrics.keys(),
            "builtins": settings.metrics == ProfileMetrics::All,
        }))?;
        ("/pv/profile".to_owned(), body)
    } else {
        (format!("/pv/profile?id={}", recording.id), Vec::new())
    };
    let endpoint = paths.worker_admin_socket(worker);
    let request = caddy_admin::profile_request(&endpoint, method, &uri, body);
    let (code, body) = clock::timeout(&WORKER_TIMEOUT, request)
        .await
        .map_err(|_| DaemonError::unexpected("PHP worker profiling request timed out"))??;
    match code {
        200 => {
            let status: ProfileStatus = serde_json::from_slice(&body)?;
            if !recording.valid_status(&status) {
                return Err(DaemonError::unexpected(
                    "invalid PHP worker recording status",
                ));
            }
            Ok(status)
        }
        404 if !starting => Err(DaemonError::ProfileMissing),
        404 => Err(error(
            "no profiling route for this Project on the current worker. Check `pv status` and run `pv daemon:restart` after installing a new runtime",
        )),
        409 => Err(error(
            "already recording this Project. Run `pv profile:show` or `pv profile:stop`",
        )),
        400 | 503 => Err(error(format!(
            "PHP worker rejected the recording (HTTP {code})"
        ))),
        _ => Err(DaemonError::unexpected(format!(
            "unexpected PHP worker response (HTTP {code})"
        ))),
    }
}

pub(crate) fn resume(paths: &PvPaths, tasks: &mut JoinSet<Result<()>>) -> Result<()> {
    for recording in storage::recordings(paths)? {
        if recording
            .progress(paths)
            .is_ok_and(|progress| progress.complete())
        {
            continue;
        }
        tasks.spawn(observe(paths.clone(), recording, false));
    }
    Ok(())
}

async fn current(
    paths: &PvPaths,
    recording: &Recording,
    interrupted: bool,
) -> Result<ProfileStatus> {
    match &recording.source {
        Source::Web { .. } => {
            let method = if interrupted {
                Method::DELETE
            } else {
                Method::GET
            };
            worker(paths, recording, method).await
        }
        Source::Command { .. } => {
            let running = recording.process.running()?;
            Ok(ProfileStatus {
                id: recording.id.clone(),
                active: running,
                admitted: 1,
                pending: u32::from(running),
            })
        }
    }
}

pub(crate) async fn observe(
    paths: PvPaths,
    recording: Recording,
    lost_receipt: bool,
) -> Result<()> {
    let result = track(&paths, &recording, lost_receipt).await;
    if let Err(failure) = &result {
        structured_log::profile_tracking_failed(&paths, &recording.id, &failure.to_string());
    }
    result
}

async fn track(paths: &PvPaths, recording: &Recording, lost_receipt: bool) -> Result<()> {
    let Some(_tracking) = recording.track(paths)? else {
        return Ok(());
    };
    let saved = recording.progress(paths);
    let needs_repair = saved.is_err();
    let mut last = match saved {
        Ok(progress) => progress,
        Err(failure) => {
            structured_log::profile_tracking_failed(paths, &recording.id, &failure.to_string());
            Progress::new(recording.initial_status())
        }
    };
    // Remember cancellation across restarts, but a failed status write
    // must not prevent DELETE after a lost acknowledgement.
    last.interrupted |= lost_receipt;
    if (lost_receipt || needs_repair)
        && let Err(failure) = recording.save(paths, &last)
    {
        structured_log::profile_tracking_failed(paths, &recording.id, &failure.to_string());
    }
    let mut drained = None;
    let mut unreachable = None;
    loop {
        clock::sleep(&PROFILE_OBSERVATION).await;
        let mut progress = match current(paths, recording, last.interrupted).await {
            Ok(status) => {
                unreachable = None;
                Progress {
                    interrupted: last.interrupted,
                    ..Progress::new(status)
                }
            }
            Err(failure) => {
                if unreachable.is_none() {
                    structured_log::profile_tracking_failed(
                        paths,
                        &recording.id,
                        &failure.to_string(),
                    );
                }
                let elapsed = clock::elapsed(*unreachable.get_or_insert_with(clock::now));
                // A transport failure says nothing about admission. Keep the
                // recording live until the worker forgets the rule, exits, or
                // a full rule lifetime has elapsed since the first failure.
                if recording.web().is_none() {
                    return Err(failure);
                }
                if !matches!(failure, DaemonError::ProfileMissing)
                    && elapsed < Duration::from_secs(RECORDING_SECONDS) + FINALIZE_GRACE
                    && recording.process.running()?
                {
                    continue;
                }
                let mut progress = last.clone();
                progress.status.active = false;
                progress.status.pending = 0;
                progress.interrupted = true;
                progress
            }
        };

        if progress.drained() {
            let reports = recording.reports(paths)?;
            if let Some((index, _)) = reports.last() {
                progress.status.admitted = progress.status.admitted.max(*index);
            }
            // An HTTP response can finish before PHP. The trace stays
            // locked through publication. Give late writers time to start.
            let traces = recording.traces(paths)?;
            if progress.interrupted {
                // The worker may have died after opening a trace but before
                // publishing the first count or the companion JSON file.
                progress.status.admitted = progress.status.admitted.max(traces.highest);
            }
            if traces.writing {
                drained = None;
            } else if reports.len() == progress.status.admitted as usize
                || recording.web().is_none()
                || clock::elapsed(*drained.get_or_insert_with(clock::now)) >= FINALIZE_GRACE
            {
                progress.completed_at_ms = Some(storage::timestamp_ms()?);
            }
        }
        if progress != last {
            recording.save(paths, &progress)?;
            last = progress;
        }
        if last.complete() {
            let paths = paths.clone();
            return tokio::task::spawn_blocking(move || storage::prune(&paths)).await?;
        }
    }
}
