use clap::CommandFactory;
use clap_complete::generate;

use crate::args::{Cli, CompletionsArgs};
use crate::output::CommandContext;

pub(crate) fn run(args: CompletionsArgs, context: &mut CommandContext<'_>) {
    let mut command = Cli::command();
    generate(
        args.shell.completion_shell(),
        &mut command,
        "pv",
        context.out.writer(),
    );
}
