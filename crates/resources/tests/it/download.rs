//! Progress events for PV's download and install tests.
use camino::Utf8PathBuf;
use std::cell::RefCell;

pub(crate) use resources::testing::ScriptedClient;
use resources::{
    DownloadProgress, DownloadProgressEvent, ManifestArtifact, ResourceOperation,
    ResourceOperationEvent,
};

#[derive(Default)]
pub(crate) struct RecordingDownloadProgress {
    events: RefCell<Vec<String>>,
    watch_executable: Option<Utf8PathBuf>,
}

impl RecordingDownloadProgress {
    pub(crate) fn watching(executable: Utf8PathBuf) -> Self {
        Self {
            watch_executable: Some(executable),
            ..Self::default()
        }
    }

    fn record_operation(&self, operation: ResourceOperation<'_>, outcome: &str) {
        let mut event = format!("{} {outcome}", resource_operation_name(operation));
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
            event.push_str(&format!(", executable: {state}"));
        }
        self.events.borrow_mut().push(event);
    }

    pub(crate) fn request(&self, url: &str) {
        self.events.borrow_mut().push(format!("GET {url}"));
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.events.borrow().clone()
    }
}

impl DownloadProgress for RecordingDownloadProgress {
    fn report(&self, artifact: &ManifestArtifact, event: DownloadProgressEvent) {
        self.events.borrow_mut().push(format!(
            "{event:?} {} {} {} total={}",
            artifact.resource_name(),
            artifact.track(),
            artifact.artifact_version(),
            artifact.size()
        ));
    }

    fn operation_started(&self, operation: ResourceOperation<'_>) {
        self.record_operation(operation, "Started");
    }

    fn operation_finished(&self, event: ResourceOperationEvent<'_>) {
        self.record_operation(event.operation, &format!("{:?}", event.outcome));
    }
}

/// Runs when PV reports that it waits for other PV work.
pub(crate) struct OnWaiting<F>(pub(crate) F);

impl<F: Fn()> DownloadProgress for OnWaiting<F> {
    fn report(&self, _artifact: &ManifestArtifact, _event: DownloadProgressEvent) {}

    fn waiting(&self, _reason: &str) {
        (self.0)();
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
