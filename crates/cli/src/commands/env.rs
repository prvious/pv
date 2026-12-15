use crate::args::EnvArgs;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteResult};
use crate::output::CommandContext;
use crate::shell::Shell;

pub(crate) fn run(args: EnvArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let shell = match args.shell {
        Some(shell) => shell,
        None => detect_shell(context.environment)?,
    };
    context.out.line(shell.env_script())?;

    Ok(())
}

fn detect_shell(environment: &dyn Environment) -> Result<Shell, CliError> {
    let shell_path = environment.var_os("SHELL").ok_or(CliError::MissingShell)?;
    Shell::detect(&shell_path).ok_or_else(|| CliError::UnsupportedDetectedShell {
        shell: shell_path.to_string_lossy().into_owned(),
    })
}
