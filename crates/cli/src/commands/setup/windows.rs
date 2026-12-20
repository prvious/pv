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

fn write_profile(
    path: &Utf8Path,
    previous: Option<&str>,
    next: &str,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    if previous.unwrap_or_default() == next {
        return Ok(());
    }
    if previous.is_some() {
        let backup = backup_user_file(path)?;
        context
            .out
            .flow_step(Mark::Done, Line::field("Backed up shell profile: ", backup))?;
    }
    if let Some(parent) = path.parent() {
        pv_fs::create_dir_all(parent).map_err(path_io_error)?;
    }
    pv_fs::write_project_file(path, next, 0o600).map_err(path_io_error)?;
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
            if let Some(original) =
                pv_fs::read_optional_to_string(&profile.path).map_err(path_io_error)?
            {
                let next = profile_content(&original, None)?;
                write_profile(&profile.path, Some(&original), &next, context)?;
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
    let profile = shell::discover(args.shell.map(Shell::name))?;
    let original = pv_fs::read_optional_to_string(&profile.path).map_err(path_io_error)?;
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
    write_profile(&profile.path, original.as_deref(), &next, context)?;
    shell::update_path(&directory, true)?;
    context
        .out
        .flow_step(Mark::Success, "User PATH configured. Open a new terminal.")?;
    Ok(())
}
