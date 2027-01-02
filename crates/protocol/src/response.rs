use serde::{Deserialize, Serialize};

use crate::PROTOCOL_VERSION;
use crate::update_check::ManagedResourceUpdateCheck;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum LineType {
    #[serde(rename = "response")]
    Response,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DaemonResponse {
    #[serde(rename = "type")]
    line_type: LineType,
    pub protocol_version: u16,
    pub status: ResponseStatus,
    pub message: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_check: Option<ManagedResourceUpdateCheck>,
}

impl DaemonResponse {
    pub fn ok(message: impl Into<String>) -> Self {
        Self::new(ResponseStatus::Ok, message, None, None)
    }

    pub fn accepted(message: impl Into<String>, job_id: impl Into<String>) -> Self {
        Self::new(ResponseStatus::Accepted, message, Some(job_id.into()), None)
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::new(ResponseStatus::Error, message, None, None)
    }

    pub fn ok_update_check(
        message: impl Into<String>,
        update_check: ManagedResourceUpdateCheck,
    ) -> Self {
        Self::new(ResponseStatus::Ok, message, None, Some(update_check))
    }

    fn new(
        status: ResponseStatus,
        message: impl Into<String>,
        job_id: Option<String>,
        update_check: Option<ManagedResourceUpdateCheck>,
    ) -> Self {
        Self {
            line_type: LineType::Response,
            protocol_version: PROTOCOL_VERSION,
            status,
            message: message.into(),
            job_id,
            update_check,
        }
    }
}

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStatus {
    Ok,
    Accepted,
    Error,
}
