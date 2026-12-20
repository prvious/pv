mod args;
mod commands;
mod environment;
mod error;
mod helper_release;
mod output;
mod progress;
mod prompt;
mod shell;

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use anyhow::Result;
use args::Cli;
use clap::Parser;
use clap::error::ErrorKind;
pub use environment::{Environment, ProcessEnvironment, Terminals};
pub use error::CliError;
use error::{ExecuteError, ExecuteResult};
pub use helper_release::HelperReleaseMetadata;
use output::{CommandContext, Presentation, Surface};
pub use prompt::{Answer, Choice, Prompt, PromptKind, Validator};

pub fn run<I, Argument>(
    args: I,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<ExitCode>
where
    I: IntoIterator<Item = Argument>,
    Argument: Into<OsString>,
{
    run_with_environment(args, &ProcessEnvironment, stdout, stderr)
}

pub fn run_with_environment<I, Argument>(
    args: I,
    environment: &dyn Environment,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<ExitCode>
where
    I: IntoIterator<Item = Argument>,
    Argument: Into<OsString>,
{
    let args = args.into_iter().map(Into::into).collect::<Vec<_>>();
    // A successful shell startup needs neither the command tree nor terminal detection.
    if let Some(invocation) = commands::env::shell_invocation(&args) {
        let Err(error) = commands::env::run(invocation, environment, stdout) else {
            return Ok(ExitCode::SUCCESS);
        };
        let presentation = Presentation::detect(&args, environment);
        let mut context = CommandContext::new(environment, stdout, stderr, presentation);
        return finish_execution(Err(error), &mut context);
    }

    let presentation = Presentation::detect(&args, environment);
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let status_code = error.exit_code();
            write_clap_error(error, presentation, stdout, stderr)?;
            return Ok(ExitCode::from(u8::try_from(status_code).unwrap_or(1)));
        }
    };

    environment.set_terminal_colors(presentation.stderr.color);
    let mut context = CommandContext::new(environment, stdout, stderr, presentation);
    let result = commands::execute(cli, &mut context);

    finish_execution(result, &mut context)
}

fn finish_execution(
    result: ExecuteResult<ExitCode>,
    context: &mut CommandContext<'_>,
) -> Result<ExitCode> {
    let terminal_hint = match &result {
        Err(ExecuteError::User(CliError::ResourceOnlyProjectCannotOpen { .. })) => {
            Some(("try", "pv list"))
        }
        _ => None,
    };
    // A failed command's open flow closes before its error. A cancelled
    // prompt has already closed it with its own footer. The close is reported
    // after the error, so a broken stdout never hides the real failure.
    let closed = match &result {
        Ok(exit_code) if *exit_code == ExitCode::SUCCESS => Ok(()),
        Err(ExecuteError::User(CliError::PromptCancelled)) => Ok(()),
        _ => context.out.flow_stopped(),
    };
    let message = match result {
        Ok(exit_code) => {
            closed?;
            return Ok(exit_code);
        }
        Err(ExecuteError::User(CliError::PromptCancelled)) => return Ok(ExitCode::from(130)),
        // Daemon and state errors keep their cause chain, as `main` prints
        // them.
        Err(ExecuteError::Daemon(error)) => format!("{:#}", anyhow::Error::from(error)),
        Err(ExecuteError::State(error)) => format!("{:#}", anyhow::Error::from(error)),
        Err(error) => error.to_string(),
    };
    context.err.error(&message)?;
    if let Some((label, command)) = terminal_hint
        && context.err.surface.decorated
    {
        context.err.hint(label, command)?;
    }
    closed?;

    Ok(ExitCode::FAILURE)
}

/// Writes help and version to stdout and usage errors to stderr, in clap's
/// own format, styled when that stream allows color.
fn write_clap_error(
    error: clap::Error,
    presentation: Presentation,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> std::io::Result<()> {
    let (writer, surface): (&mut dyn Write, Surface) = if matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        (stdout, presentation.stdout)
    } else {
        (stderr, presentation.stderr)
    };
    if surface.color {
        write!(writer, "{}", error.render().ansi())
    } else {
        write!(writer, "{error}")
    }
}
