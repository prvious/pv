use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use camino::Utf8Path;
use data_encoding::BASE64;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::{CAPTURE_TIMEOUT, HookEnvironment, HookError, finish_cleanup};
use crate::clock;
pub(super) use crate::windows::Job as HookProcess;
use crate::windows::powershell;

pub fn login_shell() -> Result<PathBuf, HookError> {
    Ok(powershell()?)
}

fn encoded(script: &str) -> String {
    BASE64.encode(
        &script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

pub(super) fn interpreter(script: &str) -> io::Result<Command> {
    let mut command = Command::new(powershell()?);
    // Keep the command a single script even when it contains quotes, newlines or Unicode.
    let script = format!(
        "$ErrorActionPreference = 'Stop'\n{script}\nif (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; exit 1 }}"
    );
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
        ])
        .arg(encoded(&script));
    Ok(command)
}

const MARKER: &str = "__PV_ENVIRONMENT__";
const CAPTURE: &str = r#"
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $env:PV_HOOK_PROJECT
Remove-Item Env:PV_HOOK_PROJECT
$json = ConvertTo-Json -Compress -InputObject ([Environment]::GetEnvironmentVariables())
[Console]::WriteLine()
[Console]::WriteLine('__PV_ENVIRONMENT__' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($json)))
"#;

fn capture_error(reason: &str) -> HookError {
    HookError::Environment {
        reason: reason.to_owned(),
        stderr: String::new(),
    }
}

pub async fn capture_environment(
    shell: &Path,
    home: &Utf8Path,
    project_path: &Utf8Path,
    shutdown: &CancellationToken,
) -> Result<HookEnvironment, HookError> {
    if shutdown.is_cancelled() {
        return Err(HookError::Interrupted);
    }
    let mut command = Command::new(shell);
    command
        .args(["-NoLogo", "-NonInteractive", "-EncodedCommand"])
        .arg(encoded(CAPTURE))
        .env("PV_HOOK_PROJECT", project_path)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut process = HookProcess::spawn(command)?;
    let stdout = process
        .take_stdout()
        .ok_or_else(|| capture_error("missing shell output"))?;
    let capture = async {
        // Ignore profile banners. Never include captured output in errors or logs.
        let mut output = BufReader::new(stdout.take(4 * 1024 * 1024)).split(b'\n');
        let bytes = loop {
            let line = output
                .next_segment()
                .await?
                .ok_or_else(|| capture_error("missing shell environment"))?;
            if let Some(data) = line.strip_prefix(MARKER.as_bytes()) {
                break BASE64
                    .decode(data.trim_ascii_end())
                    .map_err(|_| capture_error("invalid shell environment"))?;
            }
        };
        let mut values = BTreeMap::new();
        let json: BTreeMap<String, String> = serde_json::from_slice(&bytes)
            .map_err(|_| capture_error("invalid shell environment"))?;
        for (name, value) in json {
            let name = if name.eq_ignore_ascii_case("PATH") {
                "PATH".to_owned()
            } else {
                name
            };
            values.insert(OsString::from(name), OsString::from(value));
        }
        if !process.wait().await?.success() {
            return Err(capture_error("shell environment capture failed"));
        }
        Ok(HookEnvironment { values })
    };
    let result = tokio::select! {
        result = clock::timeout(&CAPTURE_TIMEOUT, capture) => result.unwrap_or_else(|_| Err(capture_error("shell timed out"))),
        () = shutdown.cancelled() => Err(HookError::Interrupted),
    };
    finish_cleanup(result, process.stop().await, shutdown.is_cancelled())
}
