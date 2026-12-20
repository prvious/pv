use std::io;

use camino::Utf8Path;
use platform::windows::shell::{self, Integration, Profile};
use state::PvPaths;

use super::{PV_ENV_END, PV_ENV_START, backup_user_file, path_io_error};
use crate::args::SetupArgs;
use crate::error::{CliError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark};
use crate::prompt;
use crate::shell::Shell;

const POWERSHELL: &str = r#"$pvBin = Join-Path $env:USERPROFILE '.pv\bin\current'
$pvFile = Get-Item -LiteralPath (Join-Path $pvBin 'env.ps1') -ErrorAction SilentlyContinue
if ($pvFile -and !($pvFile.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
    . $pvFile.FullName
} elseif (Test-Path -LiteralPath (Join-Path $pvBin 'pv.exe')) {
    & (Join-Path $pvBin 'pv.exe') env --shell powershell | Out-String | Invoke-Expression
}
Remove-Variable pvBin, pvFile"#;
const BASH: &str = r#"pv_bin="$(cygpath -u "$USERPROFILE")/.pv/bin/current"
if [[ -r "$pv_bin/env.sh" && ! -L "$pv_bin/env.sh" ]]; then
  source "$pv_bin/env.sh"
elif [[ -x "$pv_bin/pv.exe" ]]; then
  eval "$("$pv_bin/pv.exe" env --shell bash)"
fi
unset pv_bin"#;

fn profile_content(original: &str, install: Option<&Profile>) -> io::Result<String> {
    let mut retained = String::new();
    let mut inside = false;
    for line in original.split_inclusive('\n') {
        match (line.trim(), inside) {
            (PV_ENV_START, false) => inside = true,
            (PV_ENV_END, true) => inside = false,
            (PV_ENV_START | PV_ENV_END, _) => return Err(incomplete_block()),
            (_, false) => retained.push_str(line),
            (_, true) => {}
        }
    }
    if inside {
        return Err(incomplete_block());
    }
    if let Some(profile) = install {
        let bash = profile.shell == "bash";
        let ending = if bash { "\n" } else { "\r\n" };
        if !retained.is_empty() && !retained.ends_with('\n') {
            retained.push_str(ending);
        }
        let body = if bash { BASH } else { POWERSHELL };
        for line in [PV_ENV_START]
            .into_iter()
            .chain(body.lines())
            .chain([PV_ENV_END])
        {
            retained.push_str(line);
            retained.push_str(ending);
        }
    }
    Ok(retained)
}

fn incomplete_block() -> io::Error {
    io::Error::other(
        "the shell profile has an incomplete PV ENV block. Repair it before continuing.",
    )
}

#[derive(Default)]
enum Encoding {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le,
}

fn read_profile(path: &Utf8Path) -> io::Result<(Option<String>, Encoding)> {
    let Some(bytes) = pv_fs::optional(pv_fs::read_bytes(path)).map_err(path_io_error)? else {
        return Ok((None, Encoding::Utf8));
    };
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported shell profile encoding at {path}"),
        )
    };
    let (text, encoding) = if let Some(body) = bytes.strip_prefix(b"\xff\xfe") {
        let (pairs, tail) = body.as_chunks::<2>();
        if !tail.is_empty() {
            return Err(invalid());
        }
        let units = pairs
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>();
        (
            String::from_utf16(&units).map_err(|_| invalid())?,
            Encoding::Utf16Le,
        )
    } else if let Some(body) = bytes.strip_prefix(b"\xef\xbb\xbf") {
        (
            str::from_utf8(body).map_err(|_| invalid())?.to_owned(),
            Encoding::Utf8Bom,
        )
    } else {
        (
            String::from_utf8(bytes).map_err(|_| invalid())?,
            Encoding::Utf8,
        )
    };
    Ok((Some(text), encoding))
}

fn write_profile(
    path: &Utf8Path,
    previous: Option<&str>,
    encoding: Encoding,
    next: &str,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    if previous.unwrap_or_default() == next {
        return Ok(());
    }
    // Keep the startup path in the integration record. Resolve a dotfiles
    // link before replacing its contents, so the link itself survives.
    let resolved;
    let path = if pv_fs::optional(pv_fs::symlink_metadata(path))
        .map_err(path_io_error)?
        .is_some_and(|metadata| metadata.is_symlink())
    {
        resolved = state::fs::canonicalize(path)?;
        &resolved
    } else {
        path
    };
    if previous.is_some() {
        let backup = backup_user_file(path)?;
        context
            .out
            .flow_step(Mark::Done, Line::field("Backed up shell profile: ", backup))?;
    }
    if let Some(parent) = path.parent() {
        pv_fs::create_dir_all(parent).map_err(path_io_error)?;
    }
    match encoding {
        Encoding::Utf8 => pv_fs::write_project_file(path, next, 0o600),
        Encoding::Utf8Bom => pv_fs::write_project_file(path, &format!("\u{feff}{next}"), 0o600),
        Encoding::Utf16Le => {
            let bytes = std::iter::once(0xfeff)
                .chain(next.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>();
            pv_fs::replace_preserving_access(path, &bytes)
        }
    }
    .map_err(path_io_error)?;
    context
        .out
        .flow_step(Mark::Done, Line::field("Updated shell profile: ", path))?;
    Ok(())
}

pub(super) fn edit_shell_integration(
    setup: Option<&SetupArgs>,
    paths: &PvPaths,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let directory = paths.bin().join("current");
    let mut integration = Integration::read(paths)?;
    let Some(args) = setup else {
        for profile in integration.profiles {
            if let (Some(original), encoding) = read_profile(&profile.path)? {
                let next = profile_content(&original, None)?;
                write_profile(&profile.path, Some(&original), encoding, &next, context)?;
            }
        }
        if integration.added_path {
            shell::update_path(&directory, false)?;
        }
        return Ok(());
    };
    if args.no_path {
        context
            .out
            .flow_step(Mark::Idle, "User PATH and shell profile changes skipped.")?;
        context.out.follow_up(r#"PowerShell session only: & "$env:USERPROFILE\.pv\bin\current\pv.exe" env --shell powershell | Out-String | Invoke-Expression"#)?;
        context.out.follow_up(r#"Git Bash session only: eval "$("$(cygpath -u "$USERPROFILE")/.pv/bin/current/pv.exe" env --shell bash)""#)?;
        return Ok(());
    }
    let mut profile = shell::discover(args.shell.map(Shell::name))?;
    let blocked = profile
        .policy
        .take()
        .filter(|policy| matches!(policy.as_str(), "Restricted" | "AllSigned"));
    if let Some(policy) = &blocked {
        context.out.follow_up(format!("The {policy} execution policy prevents automatic PV activation. PV leaves this policy unchanged."))?;
        context.out.follow_up(r#"Activate in this session with & "$env:USERPROFILE\.pv\bin\current\pv.exe" env --shell powershell | Out-String | Invoke-Expression"#)?;
    }
    let (original, encoding) = read_profile(&profile.path)?;
    let next = profile_content(original.as_deref().unwrap_or_default(), Some(&profile))?;
    let position = shell::path_position(&directory)?;
    if original.as_deref() == Some(&next)
        && position == Some(0)
        && integration.profiles.last() == Some(&profile)
    {
        context
            .out
            .flow_step(Mark::Done, "User PATH and shell profile already current.")?;
        return Ok(());
    }
    let action = "update";
    let path = profile.path.to_string();
    if args.non_interactive {
        return Err(CliError::ShellProfileChangeNonInteractive { action, path }.into());
    }
    if !args.yes
        && !prompt::confirm_or(
            context,
            CliError::ShellProfileConfirmationRequired { action, path },
            &format!(
                "Put PV first on your user PATH and update {} for new terminals and approved hooks?",
                profile.path
            ),
            true,
        )?
    {
        context
            .out
            .flow_step(Mark::Idle, "User PATH and shell profile changes declined.")?;
        return Ok(());
    }
    // Record what to undo before either user-facing change. A retry can
    // finish an interrupted setup or remove just the changes already made.
    integration.added_path |= position.is_none();
    integration
        .profiles
        .retain(|previous| previous.path != profile.path);
    integration.profiles.push(profile.clone());
    integration.save(paths)?;
    write_profile(&profile.path, original.as_deref(), encoding, &next, context)?;
    shell::update_path(&directory, true)?;
    let message = if blocked.is_some() {
        "User PATH configured. Activate PV manually in PowerShell."
    } else {
        "User PATH configured. Open a new terminal."
    };
    context.out.flow_step(Mark::Success, message)?;
    Ok(())
}
