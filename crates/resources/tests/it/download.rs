//! HTTP responses and progress events for PV's download and install tests.
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;

use resources::{
    DownloadProgress, DownloadProgressEvent, ResourceHttpClient, ResourceOperation,
    ResourceOperationEvent, ResourceOperationOutcome, ResourcesError,
};

#[derive(Debug)]
pub(crate) struct ScriptedClient {
    text_responses: RefCell<VecDeque<Result<String, ResourcesError>>>,
    byte_responses: RefCell<VecDeque<ScriptedByteResponse>>,
    text_request_count: Cell<usize>,
    byte_request_count: Cell<usize>,
}

enum ScriptedByteResponse {
    Bytes(Vec<u8>),
    Error(ResourcesError),
}

impl std::fmt::Debug for ScriptedByteResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => formatter
                .debug_tuple("Bytes")
                .field(&format!("{} byte(s)", bytes.len()))
                .finish(),
            Self::Error(error) => formatter.debug_tuple("Error").field(error).finish(),
        }
    }
}

impl ScriptedClient {
    pub(crate) fn new() -> Self {
        Self {
            text_responses: RefCell::new(VecDeque::new()),
            byte_responses: RefCell::new(VecDeque::new()),
            text_request_count: Cell::new(0),
            byte_request_count: Cell::new(0),
        }
    }

    pub(crate) fn with_text(self, text: &str) -> Self {
        self.text_responses
            .borrow_mut()
            .push_back(Ok(text.to_string()));
        self
    }

    pub(crate) fn with_text_error(self, error: ResourcesError) -> Self {
        self.text_responses.borrow_mut().push_back(Err(error));
        self
    }

    pub(crate) fn with_bytes(self, bytes: &[u8]) -> Self {
        self.byte_responses
            .borrow_mut()
            .push_back(ScriptedByteResponse::Bytes(bytes.to_vec()));
        self
    }

    pub(crate) fn with_download_error(self, error: ResourcesError) -> Self {
        self.byte_responses
            .borrow_mut()
            .push_back(ScriptedByteResponse::Error(error));
        self
    }

    pub(crate) fn text_request_count(&self) -> usize {
        self.text_request_count.get()
    }

    pub(crate) fn byte_request_count(&self) -> usize {
        self.byte_request_count.get()
    }
}

impl ResourceHttpClient for ScriptedClient {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        self.text_request_count
            .set(self.text_request_count.get() + 1);
        self.text_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| {
                Err(ResourcesError::HttpRequestFailed {
                    url: url.to_string(),
                    reason: "no scripted text response".to_string(),
                })
            })
    }

    fn download(&self, url: &str, writer: &mut dyn Write) -> resources::Result<()> {
        self.byte_request_count
            .set(self.byte_request_count.get() + 1);
        let response = self
            .byte_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| {
                ScriptedByteResponse::Error(ResourcesError::HttpRequestFailed {
                    url: url.to_string(),
                    reason: "no scripted byte response".to_string(),
                })
            });
        let bytes = match response {
            ScriptedByteResponse::Bytes(bytes) => bytes,
            ScriptedByteResponse::Error(error) => return Err(error),
        };
        writer
            .write_all(&bytes)
            .map_err(|source| ResourcesError::DownloadWriteFailed {
                url: url.to_string(),
                reason: source.to_string(),
            })
    }
}

#[derive(Default)]
pub(crate) struct RecordingDownloadProgress {
    events: RefCell<Vec<String>>,
    pub(crate) operations: RefCell<Vec<String>>,
}

impl RecordingDownloadProgress {
    pub(crate) fn events(&self) -> Vec<String> {
        self.events.borrow().clone()
    }

    pub(crate) fn operations(&self) -> Vec<String> {
        self.operations.borrow().clone()
    }
}

impl DownloadProgress for RecordingDownloadProgress {
    fn report(&self, event: DownloadProgressEvent<'_>) {
        self.events.borrow_mut().push(match event {
            DownloadProgressEvent::Started { artifact } => {
                format!(
                    "started {} {} {} total={}",
                    artifact.resource_name(),
                    artifact.track(),
                    artifact.artifact_version(),
                    artifact.size()
                )
            }
            DownloadProgressEvent::Advanced {
                artifact,
                downloaded_bytes,
            } => {
                format!(
                    "advanced {} {} {} downloaded={}/{}",
                    artifact.resource_name(),
                    artifact.track(),
                    artifact.artifact_version(),
                    downloaded_bytes,
                    artifact.size()
                )
            }
            DownloadProgressEvent::Finished {
                artifact,
                downloaded_bytes,
            } => {
                format!(
                    "finished {} {} {} downloaded={}/{}",
                    artifact.resource_name(),
                    artifact.track(),
                    artifact.artifact_version(),
                    downloaded_bytes,
                    artifact.size()
                )
            }
        });
    }

    fn operation_started(&self, operation: ResourceOperation<'_>) {
        self.operations
            .borrow_mut()
            .push(format!("{} started", resource_operation_name(operation)));
    }

    fn operation_finished(&self, event: ResourceOperationEvent<'_, '_>) {
        let operation = resource_operation_name(event.operation);
        let outcome = match event.outcome {
            ResourceOperationOutcome::Succeeded => "succeeded".to_owned(),
            ResourceOperationOutcome::Failed => "failed".to_owned(),
            ResourceOperationOutcome::Skipped => "skipped".to_owned(),
            ResourceOperationOutcome::Fallback { reason } => format!("fallback: {reason}"),
        };
        self.operations
            .borrow_mut()
            .push(format!("{operation} {outcome}"));
    }
}

fn resource_operation_name(operation: ResourceOperation<'_>) -> String {
    match operation {
        ResourceOperation::Manifest => "manifest".to_owned(),
        ResourceOperation::Download(artifact) => format!(
            "download {}:{}:{}",
            artifact.resource_name(),
            artifact.track(),
            artifact.artifact_version()
        ),
        ResourceOperation::Install(artifact) => format!(
            "install {}:{}:{}",
            artifact.resource_name(),
            artifact.track(),
            artifact.artifact_version()
        ),
    }
}
