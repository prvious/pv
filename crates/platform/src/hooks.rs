//! Project hook environment capture and foreground/background command execution.

use crate::clock::Limit;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use camino::Utf8Path;
use state::{PvPaths, StateError};
use thiserror::Error;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as native;
#[cfg(windows)]
mod windows;
use native::HookProcess;
pub use native::{capture_environment, login_shell};
#[cfg(windows)]
use windows as native;

/// How long a login shell gets to print its environment before PV stops it.
pub const CAPTURE_TIMEOUT: Limit = Limit::new("hook environment capture", Duration::from_secs(10));

/// A run's transient environment. Deliberately has no debug or serialization implementation.
pub struct HookEnvironment {
    values: BTreeMap<OsString, OsString>,
}

#[derive(Clone, Copy)]
pub enum HookOutput<'a> {
    Terminal,
    Log(&'a Utf8Path),
}

pub struct HookCommandContext<'a> {
    pub paths: &'a PvPaths,
    pub project_path: &'a Utf8Path,
    pub source_path: Option<&'a Utf8Path>,
    pub environment: &'a HookEnvironment,
    pub output: HookOutput<'a>,
}

#[derive(Debug, Error)]
pub enum HookError {
    #[error("couldn't load your shell environment: {reason}{stderr}")]
    Environment { reason: String, stderr: String },
    #[error("hook command `{command}` exited with {status}")]
    CommandFailed { command: String, status: String },
    #[error("hook run interrupted")]
    Interrupted,
    #[error("hook process error: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    State(#[from] StateError),
    #[error("{original}; hook process-group cleanup failed: {cleanup}")]
    Cleanup {
        #[source]
        original: Box<HookError>,
        cleanup: io::Error,
    },
    #[error("hook process-group cleanup failed: {0}")]
    CleanupFailed(#[source] io::Error),
}

/// The Composer shim and Project hooks use the same home, cache and ordered PATH overlay.
pub fn composer_env_overlay(
    paths: &PvPaths,
    path: Option<&OsStr>,
) -> io::Result<Vec<(OsString, OsString)>> {
    #[cfg(unix)]
    let pv_bin = paths.bin().as_std_path().to_path_buf();
    #[cfg(windows)]
    let pv_bin = paths.bin().join("current").into_std_path_buf();
    let composer_bin = paths.composer().join("vendor/bin").into_std_path_buf();
    let mut entries = vec![pv_bin.clone(), composer_bin.clone()];
    if let Some(path) = path {
        entries.extend(
            std::env::split_paths(path).filter(|entry| entry != &pv_bin && entry != &composer_bin),
        );
    }
    let path = std::env::join_paths(entries)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    Ok(vec![
        (
            OsString::from("COMPOSER_HOME"),
            paths.composer().as_os_str().to_os_string(),
        ),
        (
            OsString::from("COMPOSER_CACHE_DIR"),
            paths
                .composer()
                .join("cache")
                .into_std_path_buf()
                .into_os_string(),
        ),
        (OsString::from("PATH"), path),
    ])
}

pub async fn run_commands(
    context: &HookCommandContext<'_>,
    phase: &str,
    commands: &[String],
    shutdown: &CancellationToken,
    mut announce: impl FnMut(&str) -> io::Result<()>,
) -> Result<(), HookError> {
    let mut log = match context.output {
        HookOutput::Terminal => None,
        HookOutput::Log(path) => {
            #[cfg(windows)]
            state::fs::write_sensitive_file(path, "")?;
            let file = state::fs::open_private_append_file(path)?;
            #[cfg(unix)]
            file.set_len(0)?;
            Some(file)
        }
    };
    let overlay = composer_env_overlay(
        context.paths,
        context
            .environment
            .values
            .get(&OsString::from("PATH"))
            .map(OsString::as_os_str),
    )?;
    for script in commands {
        if shutdown.is_cancelled() {
            return Err(HookError::Interrupted);
        }
        let announcement = format!("Running {phase}: {script}");
        let mut command = native::interpreter(script)?;
        command
            .current_dir(context.project_path)
            .env_clear()
            .envs(&context.environment.values)
            .envs(overlay.iter().cloned())
            .stdin(Stdio::null());
        if let Some(source) = context.source_path {
            command.env("PV_SOURCE_PATH", source);
        } else {
            command.env_remove("PV_SOURCE_PATH");
        }
        if let Some(log) = log.as_mut() {
            writeln!(log, "{announcement}")?;
            command.stdout(log.try_clone()?).stderr(log.try_clone()?);
        } else {
            announce(&announcement)?;
            command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        }
        let mut process = HookProcess::spawn(command)?;
        let result = tokio::select! {
            result = process.wait() => result.map_err(HookError::from),
            () = shutdown.cancelled() => Err(HookError::Interrupted),
        };
        let cleanup = process.stop().await;
        let result = result.and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(HookError::CommandFailed {
                    command: script.clone(),
                    status: status.to_string(),
                })
            }
        });
        finish_cleanup(result, cleanup, shutdown.is_cancelled())?;
    }
    Ok(())
}

fn finish_cleanup<T>(
    result: Result<T, HookError>,
    cleanup: io::Result<()>,
    interrupted: bool,
) -> Result<T, HookError> {
    let result = result.and_then(|value| {
        if interrupted {
            Err(HookError::Interrupted)
        } else {
            Ok(value)
        }
    });
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(HookError::CleanupFailed(error)),
        (Err(original), Err(cleanup)) => Err(HookError::Cleanup {
            original: Box::new(original),
            cleanup,
        }),
    }
}
