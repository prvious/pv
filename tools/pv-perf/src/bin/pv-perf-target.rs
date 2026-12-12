//! Short-lived native stand-in for PHP. Never launches children or writes files.
//! Timed mode returns a fixed marker; probe mode verifies the real shim contract.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::process::ExitCode;

#[expect(
    clippy::disallowed_methods,
    reason = "the native fixture observes the real shim's process environment and working directory"
)]
fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if let Some(value) = arguments
        .iter()
        .find_map(|arg| arg.strip_prefix("--pv-perf-exit="))
    {
        return Ok(ExitCode::from(value.parse::<u8>()?));
    }
    if arguments.iter().any(|arg| arg == "--pv-perf-probe") {
        let environment = [
            "PHPRC",
            "PHP_INI_SCAN_DIR",
            "COMPOSER_HOME",
            "COMPOSER_CACHE_DIR",
            "PATH",
        ]
        .into_iter()
        .map(|name| {
            (
                name,
                std::env::var_os(name).map(|value| value.to_string_lossy().into_owned()),
            )
        })
        .collect::<BTreeMap<_, _>>();
        let probe = serde_json::json!({
            "protocol": 1,
            "executable": std::env::current_exe()?,
            "cwd": std::env::current_dir()?,
            "arguments": arguments,
            "environment": environment,
        });
        serde_json::to_writer(io::stdout().lock(), &probe)?;
        writeln!(io::stdout().lock())?;
    } else {
        writeln!(io::stdout().lock(), "PV_PERF_TARGET_OK")?;
    }
    Ok(ExitCode::SUCCESS)
}
