use std::ffi::OsString;
use std::io::Write;

use clap::ValueEnum;
use state::PvPaths;
#[cfg(unix)]
use state::fs;

use crate::args::EnvArgs;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteResult};
use crate::shell::Shell;

#[cfg(windows)]
pub(super) fn install_files(paths: &PvPaths) -> state::Result<()> {
    state::app_release::install_env_files(paths, env!("CARGO_PKG_VERSION"))
}

// Bash and zsh use the same exports. Keep the files private and replace each
// one atomically so a shell always reads a complete script.
#[cfg(unix)]
const ENV_FILES: [(&str, Shell); 2] = [("env.sh", Shell::Zsh), ("env.fish", Shell::Fish)];

#[cfg(unix)]
pub(super) fn install_files(paths: &PvPaths) -> state::Result<()> {
    for (name, shell) in ENV_FILES {
        let path = paths.bin().join(name);
        if !fs::sensitive_file_matches(&path, shell.env_script()) {
            fs::write_sensitive_file(&path, shell.env_script())?;
        }
    }
    Ok(())
}

// Between activation and the new executable taking over, even if interrupted,
// the profile falls back to the active executable's pv env.
#[cfg(unix)]
pub(super) fn remove_files(paths: &PvPaths) -> state::Result<()> {
    for (name, _) in ENV_FILES {
        fs::remove_file_if_exists(&paths.bin().join(name))?;
    }
    Ok(())
}

/// Recognize the calls made at shell startup. Leave flags, help and invalid input to clap.
pub(crate) fn shell_invocation(args: &[OsString]) -> Option<EnvArgs> {
    let [_, command, rest @ ..] = args else {
        return None;
    };
    if command != "env" {
        return None;
    }
    let name = match rest {
        [] => return Some(EnvArgs { shell: None }),
        [flag, name] if flag == "--shell" => name.to_str()?,
        [flag] => flag.to_str()?.strip_prefix("--shell=")?,
        _ => return None,
    };
    Some(EnvArgs {
        shell: Some(Shell::from_str(name, false).ok()?),
    })
}

pub(crate) fn run(
    args: EnvArgs,
    environment: &dyn Environment,
    stdout: &mut dyn Write,
) -> ExecuteResult<()> {
    let shell = match args.shell {
        Some(shell) => shell,
        None => detect_shell(environment)?,
    };
    #[cfg(windows)]
    stdout.write_all(shell.env_script().replace("\r\n", "\n").as_bytes())?;
    #[cfg(unix)]
    stdout.write_all(shell.env_script().as_bytes())?;

    Ok(())
}

fn detect_shell(environment: &dyn Environment) -> Result<Shell, CliError> {
    #[cfg(windows)]
    if environment.var_os("SHELL").is_none() {
        return Ok(Shell::Powershell);
    }
    let shell_path = environment.var_os("SHELL").ok_or(CliError::MissingShell)?;
    Shell::detect(&shell_path).ok_or_else(|| CliError::UnsupportedDetectedShell {
        shell: shell_path.to_string_lossy().into_owned(),
    })
}
