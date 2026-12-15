use std::time::Duration;

use futures_util::StreamExt;
use platform::clock::{self, Deadline, Limit};
use serde_json::Value;
use state::PvPaths;
use tokio::io::AsyncRead;

use crate::{DaemonError, build_runtime, ipc};
use protocol::{
    DaemonCommand, DaemonRequest, DaemonResponse, ManagedResourceUpdateCheck, PROTOCOL_VERSION,
    ResponseStatus, write_line,
};

const DAEMON_CONNECT_TIMEOUT: Limit = Limit::new("daemon connect", Duration::from_secs(3));
const DAEMON_WRITE_TIMEOUT: Limit = Limit::new("daemon request write", Duration::from_secs(3));
/// How long the client waits for the daemon to answer a request.
pub const DAEMON_RESPONSE_TIMEOUT: Limit = Limit::new("daemon response", Duration::from_secs(3));
/// How long the client waits for the next event of a running job.
pub const DAEMON_EVENT_TIMEOUT: Limit = Limit::new("daemon job event", Duration::from_secs(30));
/// How long the client keeps retrying a daemon that isn't answering yet.
pub const DAEMON_HEALTH_TIMEOUT: Limit = Limit::new("daemon health", Duration::from_secs(15));
const DAEMON_HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubmittedJob {
    pub id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletedJob {
    pub id: String,
    pub summary: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobDownloadProgress {
    pub resource: String,
    pub track: String,
    pub artifact_version: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

pub trait JobEventHandler {
    fn job_accepted(&mut self, _job_id: &str) {}

    fn job_started(&mut self, _kind: &str, _scope: &str) {}

    fn progress(&mut self, _message: &str) {}

    fn log(&mut self, _message: &str) {}

    fn download_progress(&mut self, _progress: JobDownloadProgress) {}
}

#[derive(Debug, Default)]
struct NoJobEvents;

impl JobEventHandler for NoJobEvents {}

pub fn submit_job_blocking(
    paths: PvPaths,
    kind: &str,
    scope: &str,
) -> Result<SubmittedJob, DaemonError> {
    build_runtime()?.block_on(submit_job(paths, kind, scope))
}

pub fn run_job_blocking(
    paths: PvPaths,
    kind: &str,
    scope: &str,
) -> Result<CompletedJob, DaemonError> {
    run_job_with_events_blocking(paths, kind, scope, &mut NoJobEvents)
}

pub fn run_job_with_events_blocking(
    paths: PvPaths,
    kind: &str,
    scope: &str,
    events: &mut impl JobEventHandler,
) -> Result<CompletedJob, DaemonError> {
    build_runtime()?.block_on(async {
        let (id, mut transport) = start_job(&paths, kind, scope).await?;
        events.job_accepted(&id);
        let summary = read_job_completion(&mut transport, &id, events).await?;
        Ok(CompletedJob { id, summary })
    })
}

pub fn wait_until_healthy_blocking(paths: PvPaths) -> Result<(), DaemonError> {
    build_runtime()?.block_on(wait_until_healthy(&paths, Protocol::Current))
}

pub fn wait_until_healthy_allowing_protocol_mismatch_blocking(
    paths: PvPaths,
) -> Result<(), DaemonError> {
    build_runtime()?.block_on(wait_until_healthy(&paths, Protocol::AllowMismatch))
}

pub fn health_blocking(paths: PvPaths) -> Result<(), DaemonError> {
    build_runtime()?.block_on(health(&paths, Protocol::Current))
}

pub fn managed_resource_update_check_blocking(
    paths: PvPaths,
) -> Result<ManagedResourceUpdateCheck, DaemonError> {
    let (response, _) = build_runtime()?.block_on(request(
        &paths,
        DaemonCommand::ManagedResourceUpdateCheck,
        Protocol::Current,
    ))?;
    response
        .update_check
        .ok_or_else(|| DaemonError::UnexpectedProtocolResponse {
            reason: "daemon accepted update check without an update_check payload".to_string(),
        })
}

pub async fn submit_job(
    paths: PvPaths,
    kind: &str,
    scope: &str,
) -> Result<SubmittedJob, DaemonError> {
    let (id, _) = start_job(&paths, kind, scope).await?;
    Ok(SubmittedJob { id })
}

type Transport = protocol::DaemonTransport<ipc::LocalStream>;

async fn start_job(
    paths: &PvPaths,
    kind: &str,
    scope: &str,
) -> Result<(String, Transport), DaemonError> {
    let command = DaemonCommand::RunJob {
        kind: kind.to_owned(),
        scope: scope.to_owned(),
    };
    let (response, transport) = request(paths, command, Protocol::Current).await?;
    let id = response
        .job_id
        .ok_or(DaemonError::UnexpectedProtocolResponse {
            reason: response.message,
        })?;
    Ok((id, transport))
}

#[derive(Clone, Copy)]
enum Protocol {
    Current,
    // During an update the old CLI must be able to probe the new daemon.
    AllowMismatch,
}

async fn wait_until_healthy(paths: &PvPaths, protocol: Protocol) -> Result<(), DaemonError> {
    let deadline = Deadline::after(&DAEMON_HEALTH_TIMEOUT);

    loop {
        match health(paths, protocol).await {
            Ok(()) => return Ok(()),
            Err(error) if health_error_is_retryable(&error, &deadline) => {
                clock::poll(DAEMON_HEALTH_POLL_INTERVAL).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn health(paths: &PvPaths, protocol: Protocol) -> Result<(), DaemonError> {
    request(paths, DaemonCommand::Health, protocol)
        .await
        .map(drop)
}

async fn request(
    paths: &PvPaths,
    command: DaemonCommand,
    protocol: Protocol,
) -> Result<(DaemonResponse, Transport), DaemonError> {
    let expected = match command {
        DaemonCommand::RunJob { .. } => ResponseStatus::Accepted,
        _ => ResponseStatus::Ok,
    };
    let stream = clock::timeout(&DAEMON_CONNECT_TIMEOUT, ipc::connect(paths))
        .await
        .map_err(|_| DaemonError::ProtocolTimedOut {
            phase: "connection",
        })??;

    let mut transport = protocol::transport(stream);
    let request = DaemonRequest {
        protocol_version: PROTOCOL_VERSION,
        command,
    };
    clock::timeout(&DAEMON_WRITE_TIMEOUT, write_line(&mut transport, &request))
        .await
        .map_err(|_| DaemonError::ProtocolTimedOut { phase: "write" })??;
    let Some(line) = clock::timeout(&DAEMON_RESPONSE_TIMEOUT, transport.next())
        .await
        .map_err(|_| DaemonError::ProtocolTimedOut { phase: "response" })?
    else {
        return Err(DaemonError::UnexpectedProtocolResponse {
            reason: "daemon closed before sending a response".to_string(),
        });
    };

    let response: DaemonResponse = serde_json::from_str(&line?)?;
    if response.line_type != "response" {
        return Err(DaemonError::UnexpectedProtocolResponse {
            reason: format!("daemon sent unexpected `{}` line", response.line_type),
        });
    }
    if matches!(protocol, Protocol::Current) && response.protocol_version != PROTOCOL_VERSION {
        return Err(DaemonError::ProtocolMismatch {
            expected: PROTOCOL_VERSION,
            actual: response.protocol_version,
        });
    }
    if response.status != expected {
        return Err(DaemonError::DaemonRejected {
            message: response.message,
        });
    }
    Ok((response, transport))
}

fn health_error_is_retryable(error: &DaemonError, deadline: &Deadline) -> bool {
    if deadline.is_expired() {
        return false;
    }

    matches!(
        error,
        DaemonError::Io(source)
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
    ) || matches!(
        error,
        DaemonError::ProtocolTimedOut {
            phase: "connection" | "response"
        }
    )
}

async fn read_job_completion<Stream>(
    transport: &mut protocol::DaemonTransport<Stream>,
    expected_job_id: &str,
    events: &mut impl JobEventHandler,
) -> Result<String, DaemonError>
where
    Stream: AsyncRead + Unpin,
{
    loop {
        let Some(line) = clock::timeout(&DAEMON_EVENT_TIMEOUT, transport.next())
            .await
            .map_err(|_| DaemonError::ProtocolTimedOut { phase: "job event" })?
        else {
            return Err(DaemonError::UnexpectedProtocolResponse {
                reason: "daemon closed before completing the job".to_string(),
            });
        };

        if let Some(summary) = parse_job_event(&line?, expected_job_id, events)? {
            return Ok(summary);
        }
    }
}

fn parse_job_event(
    line: &str,
    expected_job_id: &str,
    events: &mut impl JobEventHandler,
) -> Result<Option<String>, DaemonError> {
    let value: Value = serde_json::from_str(line)?;
    let unexpected = |reason| DaemonError::UnexpectedProtocolResponse { reason };
    let line_type = value["type"]
        .as_str()
        .ok_or_else(|| unexpected("daemon sent event without a type".to_owned()))?;
    let validate_job = || {
        let id = value["job_id"]
            .as_str()
            .ok_or_else(|| unexpected("daemon sent job event without a job_id".to_owned()))?;
        if id != expected_job_id {
            return Err(unexpected(format!(
                "daemon sent event for job `{id}` while waiting for `{expected_job_id}`"
            )));
        }
        Ok(())
    };
    let missing = |field: &str| {
        let article = if field == "error" { "an" } else { "a" };
        unexpected(format!("daemon sent {line_type} without {article} {field}"))
    };
    let text = |field: &str| value[field].as_str().ok_or_else(|| missing(field));
    let count = |field: &str| value[field].as_u64().ok_or_else(|| missing(field));

    match line_type {
        "job_started" => {
            validate_job()?;
            events.job_started(text("kind")?, text("scope")?);
        }
        "progress" => {
            validate_job()?;
            events.progress(text("message")?);
        }
        "log" => {
            validate_job()?;
            events.log(text("message")?);
        }
        "download_progress" => {
            validate_job()?;
            events.download_progress(JobDownloadProgress {
                resource: text("resource")?.to_owned(),
                track: text("track")?.to_owned(),
                artifact_version: text("artifact_version")?.to_owned(),
                downloaded_bytes: count("downloaded_bytes")?,
                total_bytes: count("total_bytes")?,
            });
        }
        "job_completed" => {
            validate_job()?;
            return Ok(Some(text("summary")?.to_owned()));
        }
        "job_failed" => {
            validate_job()?;
            return Err(DaemonError::DaemonRejected {
                message: text("error")?.to_owned(),
            });
        }
        _ => {
            return Err(unexpected(format!(
                "daemon sent unexpected `{line_type}` line"
            )));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use insta::assert_debug_snapshot;
    use platform::clock::{self, Deadline, Limit};
    use tokio::io::duplex;

    use super::{
        DAEMON_EVENT_TIMEOUT, JobDownloadProgress, JobEventHandler, parse_job_event,
        read_job_completion,
    };

    /// Less than the event limit, so two steps outlast it only if each event restarts the wait.
    const STEP: Limit = Limit::new("step", Duration::from_secs(20));

    #[derive(Default)]
    struct RecordingEvents {
        downloads: Vec<JobDownloadProgress>,
        started: Vec<(String, String)>,
        progress: Vec<String>,
        logs: Vec<String>,
        /// How many log events the reader has handled, for a test running beside it.
        logs_handled: Arc<AtomicUsize>,
    }

    impl JobEventHandler for RecordingEvents {
        fn job_started(&mut self, kind: &str, scope: &str) {
            self.started.push((kind.to_string(), scope.to_string()));
        }

        fn progress(&mut self, message: &str) {
            self.progress.push(message.to_string());
        }

        fn log(&mut self, message: &str) {
            self.logs.push(message.to_string());
            self.logs_handled.fetch_add(1, Ordering::SeqCst);
        }

        fn download_progress(&mut self, progress: JobDownloadProgress) {
            self.downloads.push(progress);
        }
    }

    #[test]
    fn parse_job_event_dispatches_callback_events() -> anyhow::Result<()> {
        let mut events = RecordingEvents::default();

        for line in [
            r#"{"type":"job_started","job_id":"job-1","kind":"reconcile","scope":"system"}"#,
            r#"{"type":"progress","job_id":"job-1","message":"demand_discovery"}"#,
            r#"{"type":"log","job_id":"job-1","message":"Reconciliation still running"}"#,
            r#"{"type":"download_progress","job_id":"job-1","resource":"redis","track":"8.8","artifact_version":"8.8.1-pv1","downloaded_bytes":42,"total_bytes":100}"#,
        ] {
            assert_eq!(parse_job_event(line, "job-1", &mut events)?, None);
        }

        assert_eq!(
            events.started,
            vec![("reconcile".to_string(), "system".to_string())]
        );
        assert_eq!(events.progress, vec!["demand_discovery"]);
        assert_eq!(events.logs, vec!["Reconciliation still running"]);

        assert_eq!(
            events.downloads,
            vec![JobDownloadProgress {
                resource: "redis".to_string(),
                track: "8.8".to_string(),
                artifact_version: "8.8.1-pv1".to_string(),
                downloaded_bytes: 42,
                total_bytes: 100,
            }]
        );

        Ok(())
    }

    #[test]
    fn parse_job_event_rejects_invalid_callback_events() {
        let lines = [
            r#"{"type":"job_started","job_id":"job-1","scope":"system"}"#,
            r#"{"type":"job_started","job_id":"job-1","kind":"reconcile","scope":1}"#,
            r#"{"type":"progress","job_id":"job-1"}"#,
            r#"{"type":"log","job_id":"job-1","message":false}"#,
            r#"{"type":"progress","job_id":"job-2","message":"resources"}"#,
        ];
        let mut errors = Vec::new();

        for line in lines {
            let mut events = RecordingEvents::default();
            errors.push(
                parse_job_event(line, "job-1", &mut events).map_err(|error| error.to_string()),
            );
            assert!(events.started.is_empty());
            assert!(events.progress.is_empty());
            assert!(events.logs.is_empty());
            assert!(events.downloads.is_empty());
        }

        assert_debug_snapshot!(errors, @r#"
        [
            Err(
                "daemon protocol error: daemon sent job_started without a kind",
            ),
            Err(
                "daemon protocol error: daemon sent job_started without a scope",
            ),
            Err(
                "daemon protocol error: daemon sent progress without a message",
            ),
            Err(
                "daemon protocol error: daemon sent log without a message",
            ),
            Err(
                "daemon protocol error: daemon sent event for job `job-2` while waiting for `job-1`",
            ),
        ]
        "#);
    }

    #[tokio::test]
    async fn queued_job_heartbeats_extend_event_timeout() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (client, server) = duplex(1024);
        let mut reader = protocol::transport(client);
        let mut events = RecordingEvents::default();
        let logs_handled = Arc::clone(&events.logs_handled);
        let writer = tokio::spawn(async move {
            let mut writer = protocol::transport(server);
            for heartbeat in 1..=2 {
                while !clock.is_waiting(&DAEMON_EVENT_TIMEOUT) {
                    tokio::task::yield_now().await;
                }
                let _step = Deadline::after(&STEP);
                clock.advance_when_waiting(&STEP).await?;
                // 20 s after the last event, the wait the reader renewed is still running. One
                // wait for the whole job would have ended at 30 s, before the second step.
                anyhow::ensure!(
                    clock.is_waiting(&DAEMON_EVENT_TIMEOUT),
                    "the event wait ended {heartbeat} steps in"
                );
                protocol::write_line(
                    &mut writer,
                    &protocol::DaemonEvent::Log {
                        job_id: "job-1",
                        message: "Waiting for the reconciliation slot",
                    },
                )
                .await?;
                // Step again only once the reader has handled this heartbeat and renewed its wait.
                while logs_handled.load(Ordering::SeqCst) < heartbeat {
                    tokio::task::yield_now().await;
                }
            }
            protocol::write_line(
                &mut writer,
                &protocol::DaemonEvent::JobStarted {
                    job_id: "job-1",
                    kind: "reconcile",
                    scope: "system",
                },
            )
            .await?;
            protocol::write_line(
                &mut writer,
                &protocol::DaemonEvent::JobCompleted {
                    job_id: "job-1",
                    summary: "done",
                },
            )
            .await?;

            Ok::<(), anyhow::Error>(())
        });

        let summary = read_job_completion(&mut reader, "job-1", &mut events).await?;

        writer.await??;
        assert_eq!(summary, "done");
        assert_eq!(
            events.started,
            vec![("reconcile".to_string(), "system".to_string())]
        );
        assert_eq!(
            events.logs,
            vec!["Waiting for the reconciliation slot".to_string(); 2]
        );

        Ok(())
    }

    #[tokio::test]
    async fn started_job_retains_running_event_timeout() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (client, server) = duplex(1024);
        let mut reader = protocol::transport(client);
        let mut writer = protocol::transport(server);
        // Written before the read starts, so the only event wait the advance can see is the one
        // after `job_started`.
        protocol::write_line(
            &mut writer,
            &protocol::DaemonEvent::JobStarted {
                job_id: "job-1",
                kind: "reconcile",
                scope: "system",
            },
        )
        .await?;
        let mut events = RecordingEvents::default();

        let (result, ()) = tokio::try_join!(
            async {
                Ok::<_, anyhow::Error>(read_job_completion(&mut reader, "job-1", &mut events).await)
            },
            async { Ok(clock.advance_when_waiting(&DAEMON_EVENT_TIMEOUT).await?) },
        )?;

        drop(writer);
        assert!(matches!(
            result,
            Err(super::DaemonError::ProtocolTimedOut { phase: "job event" })
        ));

        Ok(())
    }
}
