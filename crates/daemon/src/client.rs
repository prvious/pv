#[cfg(windows)]
use std::collections::BTreeSet;
use std::time::Duration;

use futures_util::StreamExt;
use platform::clock::{self, Deadline, Limit};
use serde_json::Value;
use state::PvPaths;
use tokio::io::AsyncRead;

use crate::{DaemonError, Result, ipc};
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
pub struct CompletedJob {
    pub id: String,
    pub summary: String,
}

pub use protocol::JobDownloadProgress;

pub trait JobEventHandler {
    fn job_accepted(&mut self, _job_id: &str) {}

    fn job_started(&mut self, _kind: &str, _scope: &str) {}

    fn progress(&mut self, _message: &str) {}

    fn log(&mut self, _message: &str) {}

    fn download_progress(&mut self, _progress: JobDownloadProgress) {}
}

impl JobEventHandler for () {}

pub async fn run_job(
    paths: &PvPaths,
    kind: &str,
    scope: &str,
    events: &mut impl JobEventHandler,
) -> Result<CompletedJob> {
    let (id, mut transport) = start_job(paths, kind, scope).await?;
    events.job_accepted(&id);
    let summary = read_job_completion(&mut transport, &id, events).await?;
    Ok(CompletedJob { id, summary })
}

/// libcurl can retain parsed CA stores after the bundle at that path changes.
/// Restart each live track once, including its extension-specific workers.
#[cfg(windows)]
pub async fn restart_php_workers_after_trust_change(paths: &PvPaths) -> Result<()> {
    let mut tracks = BTreeSet::new();
    for subject in crate::recorded_monitor_subjects(paths)? {
        if let Some(key) = subject.strip_prefix("workers/php-")
            && crate::live_runtime(paths, &subject)?.is_some()
        {
            tracks.insert(
                key.split_once('+')
                    .map_or(key, |(track, _)| track)
                    .to_owned(),
            );
        }
    }
    let mut failure = None;
    for track in tracks {
        let scope = format!("resource:php:{track}");
        if let Err(error) = run_job(paths, "restart", &scope, &mut ()).await {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

pub async fn managed_resource_update_check(paths: &PvPaths) -> Result<ManagedResourceUpdateCheck> {
    let (response, _) = request(
        paths,
        DaemonCommand::ManagedResourceUpdateCheck,
        ProtocolCheck::Current,
    )
    .await?;
    response.update_check.ok_or_else(|| {
        DaemonError::unexpected("daemon accepted update check without an update_check payload")
    })
}

/// Return the accepted job ID without waiting for completion.
pub async fn submit_job(paths: &PvPaths, kind: &str, scope: &str) -> Result<String> {
    let (id, _) = start_job(paths, kind, scope).await?;
    Ok(id)
}

type Transport = protocol::DaemonTransport<ipc::LocalStream>;

async fn start_job(paths: &PvPaths, kind: &str, scope: &str) -> Result<(String, Transport)> {
    let command = DaemonCommand::RunJob {
        kind: kind.to_owned(),
        scope: scope.to_owned(),
    };
    let (response, transport) = request(paths, command, ProtocolCheck::Current).await?;
    let id = response
        .job_id
        .ok_or(DaemonError::unexpected(response.message))?;
    Ok((id, transport))
}

#[derive(Clone, Copy)]
pub enum ProtocolCheck {
    Current,
    // During an update the old CLI must be able to probe the new daemon.
    AllowMismatch,
}

pub async fn wait_until_healthy(paths: &PvPaths, protocol: ProtocolCheck) -> Result<()> {
    let deadline = Deadline::after(&DAEMON_HEALTH_TIMEOUT);

    loop {
        match request(paths, DaemonCommand::Health, protocol).await {
            Ok(_) => return Ok(()),
            Err(error) if health_error_is_retryable(&error, &deadline) => {
                clock::poll(DAEMON_HEALTH_POLL_INTERVAL).await;
            }
            Err(error) => return Err(error),
        }
    }
}

pub async fn health(paths: &PvPaths) -> Result<()> {
    request(paths, DaemonCommand::Health, ProtocolCheck::Current)
        .await
        .map(drop)
}

async fn request(
    paths: &PvPaths,
    command: DaemonCommand,
    protocol: ProtocolCheck,
) -> Result<(DaemonResponse, Transport)> {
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
        return Err(DaemonError::unexpected(
            "daemon closed before sending a response",
        ));
    };

    let response: DaemonResponse = serde_json::from_str(&line?)?;
    if response.line_type != "response" {
        return Err(DaemonError::unexpected(format!(
            "daemon sent unexpected `{}` line",
            response.line_type
        )));
    }
    if matches!(protocol, ProtocolCheck::Current) && response.protocol_version != PROTOCOL_VERSION {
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
) -> Result<String>
where
    Stream: AsyncRead + Unpin,
{
    loop {
        let Some(line) = clock::timeout(&DAEMON_EVENT_TIMEOUT, transport.next())
            .await
            .map_err(|_| DaemonError::ProtocolTimedOut { phase: "job event" })?
        else {
            return Err(DaemonError::unexpected(
                "daemon closed before completing the job",
            ));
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
) -> Result<Option<String>> {
    let value: Value = serde_json::from_str(line)?;
    let line_type = value["type"]
        .as_str()
        .ok_or_else(|| DaemonError::unexpected("daemon sent event without a type"))?;
    let validate_job = || {
        let id = value["job_id"]
            .as_str()
            .ok_or_else(|| DaemonError::unexpected("daemon sent job event without a job_id"))?;
        if id != expected_job_id {
            return Err(DaemonError::unexpected(format!(
                "daemon sent event for job `{id}` while waiting for `{expected_job_id}`"
            )));
        }
        Ok(())
    };
    let missing = |field: &str| {
        let article = if field == "error" { "an" } else { "a" };
        DaemonError::unexpected(format!("daemon sent {line_type} without {article} {field}"))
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
            return Err(DaemonError::unexpected(format!(
                "daemon sent unexpected `{line_type}` line"
            )));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::poll;
    use insta::assert_snapshot;
    use platform::clock::{self, Deadline, Limit};
    use protocol::{DaemonEvent, write_line};
    use tokio::io::duplex;

    use super::{
        DAEMON_EVENT_TIMEOUT, JobDownloadProgress, JobEventHandler, parse_job_event,
        read_job_completion,
    };

    /// Less than the event limit, so two steps outlast it only if each event restarts the wait.
    const STEP: Limit = Limit::new("step", Duration::from_secs(20));

    const STARTED: DaemonEvent<'static> = DaemonEvent::JobStarted {
        job_id: "job-1",
        kind: "reconcile",
        scope: "system",
    };

    #[derive(Debug, Default, PartialEq)]
    struct RecordingEvents {
        downloads: Vec<JobDownloadProgress>,
        started: Vec<(String, String)>,
        progress: Vec<String>,
        logs: Vec<String>,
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
        }

        fn download_progress(&mut self, progress: JobDownloadProgress) {
            self.downloads.push(progress);
        }
    }

    #[test]
    fn parse_job_event_rejects_invalid_callback_events() {
        let mut events = RecordingEvents::default();
        let errors = [
            r#"{"type":"job_started","job_id":"job-1","scope":"system"}"#,
            r#"{"type":"job_started","job_id":"job-1","kind":"reconcile","scope":1}"#,
            r#"{"type":"progress","job_id":"job-1"}"#,
            r#"{"type":"log","job_id":"job-1","message":false}"#,
            r#"{"type":"download_progress","job_id":"job-1","resource":"redis","track":"8.8","artifact_version":"8.8.1-pv1","downloaded_bytes":42}"#,
            r#"{"type":"progress","job_id":"job-2","message":"resources"}"#,
        ].map(|line| parse_job_event(line, "job-1", &mut events).unwrap_err().to_string());
        assert_eq!(events, RecordingEvents::default());
        assert_snapshot!(errors.join("\n"), @r"
        daemon protocol error: daemon sent job_started without a kind
        daemon protocol error: daemon sent job_started without a scope
        daemon protocol error: daemon sent progress without a message
        daemon protocol error: daemon sent log without a message
        daemon protocol error: daemon sent download_progress without a total_bytes
        daemon protocol error: daemon sent event for job `job-2` while waiting for `job-1`
        ");
    }

    #[tokio::test]
    async fn queued_job_heartbeats_extend_event_timeout() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (client, server) = duplex(1024);
        let mut reader = protocol::transport(client);
        let mut writer = protocol::transport(server);
        let mut events = RecordingEvents::default();
        let waiting = "Waiting for the reconciliation slot";
        let download = JobDownloadProgress {
            resource: "redis".to_owned(),
            track: "8.8".to_owned(),
            artifact_version: "8.8.1-pv1".to_owned(),
            downloaded_bytes: 42,
            total_bytes: 100,
        };
        let job_id = "job-1";

        let summary = {
            let completion = read_job_completion(&mut reader, job_id, &mut events);
            tokio::pin!(completion);
            for _ in 0..2 {
                // Poll through any previous heartbeat to the next read. A single 30-second
                // deadline for the whole job would expire during the second 20-second step.
                assert!(poll!(&mut completion).is_pending());
                let _step = Deadline::after(&STEP);
                clock.advance_when_waiting(&STEP).await?;
                assert!(clock.is_waiting(&DAEMON_EVENT_TIMEOUT));
                write_line(
                    &mut writer,
                    &DaemonEvent::Log {
                        job_id,
                        message: waiting,
                    },
                )
                .await?;
            }
            for event in [
                STARTED,
                DaemonEvent::Progress {
                    job_id,
                    message: "demand_discovery",
                },
                DaemonEvent::DownloadProgress {
                    job_id,
                    progress: &download,
                },
                DaemonEvent::JobCompleted {
                    job_id,
                    summary: "done",
                },
            ] {
                write_line(&mut writer, &event).await?;
            }
            completion.await?
        };

        assert_eq!(summary, "done");
        assert_eq!(
            events.started,
            [("reconcile".to_owned(), "system".to_owned())]
        );
        assert_eq!(events.logs, [waiting; 2]);
        assert_eq!(events.progress, ["demand_discovery"]);
        assert_eq!(events.downloads, [download]);
        Ok(())
    }

    #[tokio::test]
    async fn started_job_retains_running_event_timeout() -> anyhow::Result<()> {
        let clock = clock::install_fake_for_test();
        let (client, server) = duplex(1024);
        let mut reader = protocol::transport(client);
        let mut writer = protocol::transport(server);
        write_line(&mut writer, &STARTED).await?;
        let mut events = RecordingEvents::default();
        let completion = read_job_completion(&mut reader, "job-1", &mut events);
        tokio::pin!(completion);
        assert!(poll!(&mut completion).is_pending());
        clock.advance_when_waiting(&DAEMON_EVENT_TIMEOUT).await?;
        assert!(matches!(
            completion.await,
            Err(super::DaemonError::ProtocolTimedOut { phase: "job event" })
        ));
        Ok(())
    }
}
