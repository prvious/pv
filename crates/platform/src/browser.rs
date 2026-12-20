#[cfg(target_os = "macos")]
use std::io;

#[cfg(target_os = "macos")]
use crate::command::run_system_command_output;
use crate::{PlatformError, Result};

#[cfg(target_os = "macos")]
pub fn open_url(url: &str) -> Result<()> {
    // Linking AppKit for browser handoff makes every pv invocation load it, including shims.
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(PlatformError::BrowserOpen(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an HTTP or HTTPS URL",
        )));
    }
    run_system_command_output("/usr/bin/open", &["-u", url])
        .map(drop)
        .map_err(|error| PlatformError::BrowserOpen(io::Error::other(error)))
}

#[cfg(any(target_os = "linux", windows))]
pub fn open_url(url: &str) -> Result<()> {
    webbrowser::open(url).map_err(PlatformError::BrowserOpen)
}
