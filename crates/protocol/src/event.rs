use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct JobDownloadProgress {
    pub resource: String,
    pub track: String,
    pub artifact_version: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

pub type DaemonEvent<'a> = JobEvent<&'a str, &'a JobDownloadProgress>;
pub type ReceivedEvent = JobEvent<String, JobDownloadProgress>;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobEvent<Text, Download> {
    JobStarted {
        job_id: Text,
        kind: Text,
        scope: Text,
    },
    Progress {
        job_id: Text,
        message: Text,
    },
    DownloadProgress {
        job_id: Text,
        #[serde(flatten)]
        progress: Download,
    },
    Log {
        job_id: Text,
        message: Text,
    },
    JobCompleted {
        job_id: Text,
        summary: Text,
    },
    JobFailed {
        job_id: Text,
        error: Text,
    },
}

impl ReceivedEvent {
    pub fn job_id(&self) -> &str {
        match self {
            Self::JobStarted { job_id, .. }
            | Self::Progress { job_id, .. }
            | Self::DownloadProgress { job_id, .. }
            | Self::Log { job_id, .. }
            | Self::JobCompleted { job_id, .. }
            | Self::JobFailed { job_id, .. } => job_id,
        }
    }
}
