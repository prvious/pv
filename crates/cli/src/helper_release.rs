use camino::{Utf8Path, Utf8PathBuf};
use platform::PrivilegedHelperStatus;
use resources::app_update;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{CliError, ExecuteResult};

const HELPER_METADATA_FILE_NAME: &str = "pv-helper.json";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HelperReleaseMetadata {
    pub version: String,
    pub protocol_version: u32,
    pub sha256: String,
}

impl HelperReleaseMetadata {
    pub(crate) fn read(helper_path: &Utf8Path) -> ExecuteResult<Self> {
        let metadata_path = metadata_path(helper_path);
        let content = state::fs::read_to_string(&metadata_path)?;
        let metadata = serde_json::from_str::<Self>(&content)
            .map_err(|error| invalid(&metadata_path, error))?;
        metadata.validate(&metadata_path)?;

        Ok(metadata)
    }

    pub(crate) fn write(&self, helper_path: &Utf8Path) -> ExecuteResult<()> {
        let metadata_path = metadata_path(helper_path);
        self.validate(&metadata_path)?;
        let mut content = serde_json::to_string_pretty(self)?;
        content.push('\n');
        state::fs::write_sensitive_file(&metadata_path, &content)?;

        Ok(())
    }

    pub(crate) fn matches_file(&self, path: &Utf8Path, size: u64) -> bool {
        pv_fs::read_bytes(path).is_ok_and(|bytes| {
            bytes.len() as u64 == size && format!("{:x}", Sha256::digest(bytes)) == self.sha256
        })
    }

    pub(crate) fn matches_status(&self, status: &PrivilegedHelperStatus) -> bool {
        self.version == status.version && self.protocol_version == status.protocol_version
    }

    fn validate(&self, path: &Utf8Path) -> Result<(), CliError> {
        app_update::parse_version(&self.version).map_err(|error| invalid(path, error))?;
        if self.protocol_version == 0 {
            return Err(invalid(path, "protocol_version must be greater than zero"));
        }
        app_update::parse_sha256(&self.sha256).map_err(|error| invalid(path, error))?;
        Ok(())
    }
}

fn invalid(path: &Utf8Path, reason: impl ToString) -> CliError {
    CliError::InvalidPrivilegedHelperReleaseMetadata {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}

pub(crate) fn metadata_path(helper_path: &Utf8Path) -> Utf8PathBuf {
    helper_path.with_file_name(HELPER_METADATA_FILE_NAME)
}
