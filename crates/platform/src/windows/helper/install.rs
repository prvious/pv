use std::time::Duration;

use camino::Utf8Path;
use data_encoding::BASE64;
use serde::Serialize;

use super::{PrivilegedHelperClient, PrivilegedHelperStatus};
use crate::clock::Limit;
use crate::windows::system;
use crate::{PlatformError, Result, current_thread_runtime};

const ELEVATION_TIMEOUT: Limit =
    Limit::new("Windows administrator approval", Duration::from_secs(180));
const SCRIPT: &str = include_str!("service.ps1");
const ELEVATE: &str = include_str!("elevate.ps1");

pub struct PrivilegedHelperInstallOutcome {
    pub status: PrivilegedHelperStatus,
    pub cleanup_warning: Option<String>,
}

#[derive(Serialize)]
struct Change<'a> {
    owner: String,
    remove: bool,
    sha256: Option<&'a str>,
}

const OTHER_OWNER: &str = "PV is already registered to a different account or the service is not PV-owned. The owner must run `pv uninstall` first. If unavailable, ask an administrator to recover the installation.";

pub(super) fn registered() -> Result<bool> {
    let sid = pv_fs::windows::current_user_sid().map_err(PlatformError::PrivilegedHelperIo)?;
    let state = current_thread_runtime()
        .and_then(|runtime| runtime.block_on(system::run(SCRIPT, &[("PV_SERVICE_OWNER", &sid)])))
        .map_err(|error| PlatformError::PrivilegedHelperInstallation(error.to_string()))?;
    match state.as_str() {
        "missing" => Ok(false),
        "owned" => Ok(true),
        "foreign" => Err(PlatformError::PrivilegedHelperAuthentication(
            OTHER_OWNER.to_owned(),
        )),
        _ => Err(PlatformError::PrivilegedHelperInstallation(
            "unknown Windows service state".to_owned(),
        )),
    }
}

fn change(source: Option<&Utf8Path>, sha256: Option<&str>) -> Result<()> {
    let owner = pv_fs::windows::current_user_sid().map_err(PlatformError::PrivilegedHelperIo)?;
    let data = BASE64.encode(&serde_json::to_vec(&Change {
        owner,
        remove: source.is_none(),
        sha256,
    })?);
    // RunAs may use a different admin's profile and environment. Carry the
    // original caller and digest as encoded data, never executable text.
    let script = format!("$payload = '{data}'\n{SCRIPT}");
    let encoded = BASE64.encode(
        &script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    current_thread_runtime().and_then(|runtime| runtime.block_on(system::run_with_limit(
        ELEVATE, &[("PV_ELEVATED_COMMAND", &encoded), ("PV_HELPER_SOURCE", source.map_or("", Utf8Path::as_str))], &ELEVATION_TIMEOUT,
    ))).map(drop).map_err(|error| PlatformError::PrivilegedHelperInstallation(format!(
        "Windows did not complete the PV helper change. Check administrator approval, the service owner and the helper checksum. {error}"
    )))
}

pub fn install_privileged_helper(
    candidate_path: &Utf8Path,
    _prepared_directory: &Utf8Path,
    expected_sha256: &str,
    expected_version: &str,
    expected_protocol_version: u32,
) -> Result<PrivilegedHelperInstallOutcome> {
    if !candidate_path.is_absolute()
        || expected_sha256.len() != 64
        || !expected_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(PlatformError::PrivilegedHelperInstallation(
            "invalid helper path or checksum".into(),
        ));
    }
    registered()?;
    change(Some(candidate_path), Some(expected_sha256))?;
    let status = PrivilegedHelperClient.status()?;
    if status.version != expected_version || status.protocol_version != expected_protocol_version {
        return Err(PlatformError::PrivilegedHelperInstallation(
            "installed helper does not match the release".to_owned(),
        ));
    }
    Ok(PrivilegedHelperInstallOutcome {
        status,
        cleanup_warning: None,
    })
}

pub fn remove_privileged_helper() -> Result<()> {
    if registered()? {
        change(None, None)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::registered;

    #[test]
    fn inspect_windows_service_before_asking_for_elevation() -> crate::Result<()> {
        registered()?;
        Ok(())
    }
}
