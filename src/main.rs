use std::io;
use std::io::Write;
use std::process::ExitCode;

use cli::{ProcessEnvironment, run_with_environment};

fn main() -> ExitCode {
    let mut stderr = io::stderr();

    match run_with_environment(
        std::env::args_os(),
        &ProcessEnvironment,
        &mut io::stdout(),
        &mut stderr,
    ) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            let _ = writeln!(stderr, "error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
