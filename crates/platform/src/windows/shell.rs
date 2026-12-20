use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use state::{PvPaths, fs};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use windows_sys::w;

use super::system;
use crate::current_thread_runtime;

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub executable: Utf8PathBuf,
    pub path: Utf8PathBuf,
    pub shell: String,
    #[serde(skip_serializing)]
    pub policy: Option<String>,
}

#[derive(Deserialize, Serialize, Default)]
pub struct Integration {
    pub profiles: Vec<Profile>,
    pub added_path: bool,
}

impl Integration {
    pub fn read(paths: &PvPaths) -> io::Result<Self> {
        let Some(value) = fs::read_optional_to_string(&paths.config().join("shell.json"))
            .map_err(io::Error::other)?
        else {
            return Ok(Self::default());
        };
        serde_json::from_str(&value).map_err(io::Error::other)
    }

    pub fn save(&self, paths: &PvPaths) -> io::Result<()> {
        fs::write_sensitive_file(
            &paths.config().join("shell.json"),
            &serde_json::to_string(self)?,
        )
        .map_err(io::Error::other)
    }
}

pub fn discover(requested: Option<&str>) -> io::Result<Profile> {
    let output = current_thread_runtime()?.block_on(system::run(
        include_str!("profile.ps1"),
        &[
            ("PV_SHELL", requested.unwrap_or_default()),
            ("PV_PROCESS", &std::process::id().to_string()),
        ],
    ))?;
    serde_json::from_str(&output).map_err(io::Error::other)
}

fn path_operation(directory: &Utf8Path, operation: &str) -> io::Result<String> {
    current_thread_runtime()?.block_on(system::run(
        include_str!("path.ps1"),
        &[
            ("PV_PATH_ACTION", operation),
            ("PV_DIRECTORY", directory.as_str()),
        ],
    ))
}

pub fn path_position(directory: &Utf8Path) -> io::Result<Option<usize>> {
    let index: i32 = path_operation(directory, "inspect")?
        .parse()
        .map_err(io::Error::other)?;
    Ok(index.try_into().ok())
}

pub fn update_path(directory: &Utf8Path, install: bool) -> io::Result<()> {
    let action = if install { "install" } else { "remove" };
    if path_operation(directory, action)? == "changed" {
        // SAFETY: The environment label is a static nul-terminated string.
        // Hung windows may ignore the notification without blocking setup.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                w!("Environment") as isize,
                SMTO_ABORTIFHUNG,
                1000,
                std::ptr::null_mut(),
            );
        }
    }
    Ok(())
}
