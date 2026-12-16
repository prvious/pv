use serde::Serialize;

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
pub struct JobDownloadProgress {
    pub resource: String,
    pub track: String,
    pub artifact_version: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonEvent<'message> {
    JobStarted {
        job_id: &'message str,
        kind: &'message str,
        scope: &'message str,
    },
    Progress {
        job_id: &'message str,
        message: &'message str,
    },
    DownloadProgress {
        job_id: &'message str,
        #[serde(flatten)]
        progress: &'message JobDownloadProgress,
    },
    Log {
        job_id: &'message str,
        message: &'message str,
    },
    JobCompleted {
        job_id: &'message str,
        summary: &'message str,
    },
    JobFailed {
        job_id: &'message str,
        error: &'message str,
    },
}
