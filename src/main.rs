use std::io;
use std::io::Write;
use std::process::ExitCode;

#[cfg(windows)]
use cli::{Environment, ProcessEnvironment};

fn main() -> ExitCode {
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();

    let arguments = std::env::args_os();
    #[cfg(windows)]
    let arguments = {
        let mut arguments: Vec<_> = arguments.collect();
        // Select the entry point from the loaded image, never a caller-supplied argv[0].
        let image = ProcessEnvironment.current_exe().ok();
        if let Some(stem) = image
            .as_deref()
            .and_then(std::path::Path::file_stem)
            .and_then(|name| name.to_str())
            && let Some(name) = ["php", "composer"]
                .into_iter()
                .find(|name| name.eq_ignore_ascii_case(stem))
        {
            arguments.insert(1, format!("shim:{name}").into());
        }
        arguments
    };
    match cli::run(arguments, &mut stdout, &mut stderr) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            if writeln!(stderr, "error: {error:#}").is_err() {
                return ExitCode::FAILURE;
            }

            ExitCode::FAILURE
        }
    }
}
