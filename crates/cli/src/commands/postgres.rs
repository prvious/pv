use std::process::ExitCode;

use daemon::DaemonError;
use resources::TrackName;

use crate::args::{ListArgs, PostgresInstallArgs, PostgresRestartArgs, PostgresUninstallArgs};
use crate::commands::artifact_resource::{self, ArtifactResourceCommandSpec};
use crate::commands::daemon_is_unavailable;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::Streams;
use crate::progress::DownloadProgressRenderer;

const SPEC: ArtifactResourceCommandSpec = ArtifactResourceCommandSpec {
    resource_name: "postgres",
    display_name: "Postgres",
    adapter: resources::postgres_adapter,
};

pub(crate) fn install(
    args: PostgresInstallArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    artifact_resource::install(SPEC, args.track.as_deref(), environment, streams)
}

pub(crate) fn update(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    artifact_resource::update(SPEC, environment, streams)
}

pub(crate) fn uninstall(
    args: PostgresUninstallArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    artifact_resource::uninstall(
        SPEC,
        &args.track,
        args.prune,
        args.force,
        environment,
        streams,
    )
}

pub(crate) fn restart(
    args: PostgresRestartArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = artifact_resource::pv_paths(environment)?;
    let track = TrackName::new(args.track)?;
    let mut progress = DownloadProgressRenderer::with_output(&mut streams.err);
    let job = daemon::run_job_with_events_blocking(
        paths,
        "restart",
        &format!("resource:postgres:{track}"),
        &mut progress,
    )
    .map_err(|error| match error {
        DaemonError::DaemonRejected { message } => {
            CliError::PostgresRestartFailed { message }.into()
        }
        DaemonError::Io(source) if daemon_is_unavailable(&source) => {
            CliError::PostgresRestartDaemonUnavailable.into()
        }
        error => ExecuteError::from(error),
    })?;
    drop(progress);
    streams.out.success(job.summary)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn list(
    args: ListArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    artifact_resource::list(SPEC, args, environment, streams)
}
