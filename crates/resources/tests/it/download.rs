//! Progress events for PV's download and install tests.
use std::cell::RefCell;

pub(crate) use resources::testing::ScriptedClient;
use resources::{
    DownloadProgress, DownloadProgressEvent, ResourceOperation, ResourceOperationEvent,
    ResourceOperationOutcome,
};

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
