//! Progress events for PV's download and install tests.
use camino::Utf8PathBuf;
use std::cell::RefCell;

pub(crate) use resources::testing::ScriptedClient;
use resources::{
    DownloadProgress, DownloadProgressEvent, ManifestArtifact, ResourceOperation,
    ResourceOperationEvent, ResourceOperationOutcome,
};

#[derive(Default)]
pub(crate) struct RecordingDownloadProgress {
    events: RefCell<Vec<String>>,
    watch_executable: Option<Utf8PathBuf>,
    operations: RefCell<Vec<String>>,
}

impl RecordingDownloadProgress {
    pub(crate) fn watching(executable: Utf8PathBuf) -> Self {
        Self {
            watch_executable: Some(executable),
            ..Self::default()
        }
    }

    fn record_operation(&self, operation: ResourceOperation<'_>, outcome: &str) {
        let name = resource_operation_name(operation);
        self.operations
            .borrow_mut()
            .push(format!("{name} {outcome}"));
        if let ResourceOperation::Install(_) = operation
            && let Some(path) = &self.watch_executable
        {
            let state = if path.is_file() {
                "file"
            } else if path.is_dir() {
                "directory"
            } else {
                "absent"
            };
            self.events
                .borrow_mut()
                .push(format!("{name} {outcome}, executable: {state}"));
        }
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.events.borrow().clone()
    }

    pub(crate) fn operations(&self) -> Vec<String> {
        self.operations.borrow().clone()
    }
}

impl DownloadProgress for RecordingDownloadProgress {
    fn report(&self, artifact: &ManifestArtifact, event: DownloadProgressEvent) {
        let name = format!(
            "{} {} {}",
            artifact.resource_name(),
            artifact.track(),
            artifact.artifact_version()
        );
        let size = artifact.size();
        self.events.borrow_mut().push(match event {
            DownloadProgressEvent::Started => format!("started {name} total={size}"),
            DownloadProgressEvent::Advanced(bytes) => {
                format!("advanced {name} downloaded={bytes}/{size}")
            }
            DownloadProgressEvent::Finished(bytes) => {
                format!("finished {name} downloaded={bytes}/{size}")
            }
        });
    }

    fn operation_started(&self, operation: ResourceOperation<'_>) {
        self.record_operation(operation, "started");
    }

    fn operation_finished(&self, event: ResourceOperationEvent<'_, '_>) {
        let outcome = match event.outcome {
            ResourceOperationOutcome::Succeeded => "succeeded".to_owned(),
            ResourceOperationOutcome::Failed => "failed".to_owned(),
            ResourceOperationOutcome::Skipped => "skipped".to_owned(),
            ResourceOperationOutcome::Fallback { reason } => format!("fallback: {reason}"),
        };
        self.record_operation(event.operation, &outcome);
    }
}

fn resource_operation_name(operation: ResourceOperation<'_>) -> String {
    let (action, artifact) = match operation {
        ResourceOperation::Manifest => return "manifest".to_owned(),
        ResourceOperation::Download(artifact) => ("download", artifact),
        ResourceOperation::Install(artifact) => ("install", artifact),
    };
    format!(
        "{action} {}:{}:{}",
        artifact.resource_name(),
        artifact.track(),
        artifact.artifact_version()
    )
}
