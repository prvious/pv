//! Project hook environment capture and foreground/background command execution.

use crate::clock::{self, Limit};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, BufReader, copy, sink};
use tokio::process::Command;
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

const STDERR_TAIL_LENGTH: usize = 2048;

async fn capture(
    command: Command,
    shutdown: &CancellationToken,
) -> Result<HookEnvironment, HookError> {
    let mut process =
        HookProcess::spawn(command).map_err(|error| environment_error(error.to_string(), &[]))?;
    let mut stdout = BufReader::new(process.take_stdout().ok_or_else(missing_output)?);
    let mut stderr = process.take_stderr().ok_or_else(missing_output)?;
    let mut stderr_bytes = Vec::new();
    let result = {
        let capture = async {
            let entries = native::read_environment_entries(&mut stdout).await?;
            // Drain exit-time output, but a background job can keep stdout open past shell exit.
            let mut discard = sink();
            let status = tokio::select! {
                status = process.wait() => status?,
                drained = copy(&mut stdout, &mut discard) => {
                    drained?;
                    process.wait().await?
                }
            };
            Ok::<_, io::Error>((status, entries))
        };
        let wait = async {
            tokio::pin!(capture);
            tokio::select! {
                biased;
                result = read_stderr_tail(&mut stderr, &mut stderr_bytes) => {
                    result?;
                    capture.await
                }
                result = &mut capture => result,
            }
        };
        tokio::select! {
            result = clock::timeout(&CAPTURE_TIMEOUT, wait) => match result {
                Ok(result) => result.map_err(HookError::Io),
                Err(_) => Err(environment_error(
                    format!("timed out after {} seconds", CAPTURE_TIMEOUT.duration().as_secs()),
                    &[],
                )),
            },
            () = shutdown.cancelled() => Err(HookError::Interrupted),
        }
    };
    let cleanup = process.stop().await;
    let result = match result {
        Ok((status, _)) if !status.success() => {
            Err(environment_error(status.to_string(), &stderr_bytes))
        }
        Ok((_, entries)) => entries
            .and_then(|entries| native::parse_environment(&entries))
            .map_err(|reason| environment_error(reason, &stderr_bytes)),
        Err(HookError::Interrupted) => Err(HookError::Interrupted),
        Err(HookError::Environment { reason, .. }) => Err(environment_error(reason, &stderr_bytes)),
        Err(error) => Err(environment_error(error.to_string(), &stderr_bytes)),
    };
    finish_cleanup(result, cleanup, shutdown.is_cancelled())
}

fn missing_output() -> io::Error {
    io::Error::other("hook environment capture output was not piped")
}

async fn read_stderr_tail(
    output: &mut (impl AsyncRead + Unpin),
    bytes: &mut Vec<u8>,
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let length = output.read(&mut buffer).await?;
        if length == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..length]);
        bytes.drain(..bytes.len().saturating_sub(STDERR_TAIL_LENGTH));
    }
}

fn environment_error(reason: impl Into<String>, stderr: &[u8]) -> HookError {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    HookError::Environment {
        reason: reason.into(),
        stderr: if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        },
    }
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
