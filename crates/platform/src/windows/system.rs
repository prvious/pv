use std::io;
use std::process::Stdio;
use std::time::Duration;

use data_encoding::BASE64;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::{Job, powershell};
use crate::clock::{self, Limit};

const POLICY_TIMEOUT: Limit = Limit::new("Windows policy operation", Duration::from_secs(12));

/// Only compiled-in scripts may run here. Values never become PowerShell source.
pub(crate) async fn run(script: &'static str, variables: &[(&str, &str)]) -> io::Result<String> {
    run_with_limit(script, variables, &POLICY_TIMEOUT).await
}

pub(super) async fn run_with_limit(
    script: &'static str,
    variables: &[(&str, &str)],
    limit: &'static Limit,
) -> io::Result<String> {
    let executable = powershell()?;
    let shell = executable
        .parent()
        .expect("PowerShell has an installation directory");
    let mut command = Command::new(&executable);
    command
        .current_dir(shell)
        .env("PSModulePath", shell.join("Modules"))
        .envs(variables.iter().copied())
        .args([
            "-NoProfile",
            "-NoLogo",
            "-NonInteractive",
            "-EncodedCommand",
        ])
        .arg(
            BASE64.encode(
                &script
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            ),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut job = Job::spawn(command)?;
    let mut stdout = job
        .take_stdout()
        .ok_or_else(|| io::Error::other("missing PowerShell stdout"))?;
    let mut stderr = job
        .take_stderr()
        .ok_or_else(|| io::Error::other("missing PowerShell stderr"))?;
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let run = async {
        tokio::try_join!(
            job.wait_empty(),
            stdout.read_to_end(&mut output),
            stderr.read_to_end(&mut errors)
        )
    };
    let (status, _, _) = clock::timeout(limit, run).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "Windows policy operation timed out",
        )
    })??;
    if !status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&errors).trim().to_owned(),
        ));
    }
    String::from_utf8(output)
        .map(|result| result.trim().to_owned())
        .map_err(io::Error::other)
}
