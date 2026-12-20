use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use camino::Utf8Path;
use data_encoding::BASE64;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::{HookEnvironment, HookError, capture};
pub(super) use crate::windows::Job as HookProcess;
use crate::windows::{powershell, shell::Integration};
use state::PvPaths;

pub fn login_shell() -> Result<PathBuf, HookError> {
    let configured = Integration::read(&PvPaths::default_home()?)?;
    match configured.profiles.last() {
        Some(shell) => Ok(shell.executable.clone().into_std_path_buf()),
        None => Ok(powershell()?),
    }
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
    // Named blocks and using statements require the whole script to be parsed
    // on its own. Invoking the block can reset $? after a native command fails.
    let script = encoded(script);
    command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!(r#"
            $ErrorActionPreference = 'Stop'
            $source = [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{script}'))
            $step = [ScriptBlock]::Create($source)
            if ($step.Ast.EndBlock.Unnamed) {{
                # Capture the last statement's status inside ordinary blocks.
                # An earlier native failure may already have been handled.
                $step = [ScriptBlock]::Create($source + [Environment]::NewLine + 'if (!$?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; exit 1 }}')
                & $step
            }} else {{
                & $step
                if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}
            }}
        "#));
    Ok(command)
}

const MARKER: &str = "__PV_ENVIRONMENT__";
const CAPTURE: &str = r#"
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $env:PV_HOOK_PROJECT
Remove-Item Env:PV_HOOK_PROJECT
Remove-Item Env:PV_CAPTURE_PS, Env:PV_CAPTURE_SCRIPT -ErrorAction SilentlyContinue
$json = ConvertTo-Json -Compress -InputObject ([Environment]::GetEnvironmentVariables())
[Console]::WriteLine()
[Console]::WriteLine('__PV_ENVIRONMENT__' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($json)))
"#;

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
    let mut login_home = home.to_owned();
    if shell
        .file_stem()
        .is_some_and(|name| name.eq_ignore_ascii_case("bash"))
    {
        let integration = Integration::read(&PvPaths::for_home(home))?;
        if let Some(profile) = integration.profiles.last()
            && profile.shell == "bash"
            && let Some(directory) = profile.path.parent()
        {
            login_home = directory.to_owned();
        }
        // Let MSYS translate PATH when crossing back to a native executable.
        // Use the same UTF-8 serialization as a PowerShell login, without
        // loading an additional PowerShell profile.
        command.args(["--login", "-i", "-c", r#"cd -- "$(cygpath -u "$PV_HOOK_PROJECT")" && exec "$(cygpath -u "$PV_CAPTURE_PS")" -NoLogo -NoProfile -NonInteractive -EncodedCommand "$PV_CAPTURE_SCRIPT""#])
            .env("PV_CAPTURE_PS", powershell()?)
            .env("PV_CAPTURE_SCRIPT", encoded(CAPTURE));
    } else {
        command
            .args(["-NoLogo", "-NonInteractive", "-EncodedCommand"])
            .arg(encoded(CAPTURE));
    }
    command
        .env("HOME", &login_home)
        .env("PV_HOOK_PROJECT", project_path)
        .current_dir(login_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    capture(command, shutdown).await
}

pub(super) async fn read_environment_entries(
    output: &mut (impl AsyncBufRead + Unpin),
) -> io::Result<Result<Vec<u8>, &'static str>> {
    // Ignore profile banners. Never include captured output in errors or logs.
    let mut lines = output.take(4 * 1024 * 1024).split(b'\n');
    while let Some(line) = lines.next_segment().await? {
        if let Some(data) = line.strip_prefix(MARKER.as_bytes()) {
            return Ok(BASE64
                .decode(data.trim_ascii_end())
                .map_err(|_| "invalid shell environment"));
        }
    }
    Ok(Err("missing shell environment"))
}

pub(super) fn parse_environment(bytes: &[u8]) -> Result<HookEnvironment, &'static str> {
    let mut values = BTreeMap::new();
    let json: BTreeMap<String, String> =
        serde_json::from_slice(bytes).map_err(|_| "invalid shell environment")?;
    for (name, value) in json {
        let name = if name.eq_ignore_ascii_case("PATH") {
            "PATH".to_owned()
        } else {
            name
        };
        values.insert(OsString::from(name), OsString::from(value));
    }
    Ok(HookEnvironment { values })
}
