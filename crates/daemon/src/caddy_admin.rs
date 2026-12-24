use std::fmt;
use std::time::Duration;

use crate::{DaemonError, supervisor::poll_readiness};
use bytes::Bytes;
use camino::{Utf8Path, Utf8PathBuf};
use http_body_util::BodyExt as _;
use http_body_util::Full;
use hyper::client::conn::http1;
use hyper::header::{CACHE_CONTROL, HOST};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use platform::clock::{Deadline, Limit};
use serde_json::{Deserializer, Value};
use thiserror::Error;
use tokio::net::UnixStream;

pub const MAX_RESPONSE_DETAIL_BYTES: usize = 4096;

const MAX_LOAD_RESPONSE_BYTES: usize = 64 * 1024;
const CADDY_ADMIN_CONNECT_TIMEOUT: Limit =
    Limit::new("caddy admin connect", Duration::from_secs(2));
/// How long one admin request may take in all, from connecting to reading the response.
pub const CADDY_ADMIN_REQUEST_TIMEOUT: Limit =
    Limit::new("caddy admin request", Duration::from_secs(15));
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaddyAdminOperation {
    Load,
    Profile,
    Readiness,
    Rollback,
}

impl fmt::Display for CaddyAdminOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load => formatter.write_str("load"),
            Self::Profile => formatter.write_str("profile"),
            Self::Readiness => formatter.write_str("readiness"),
            Self::Rollback => formatter.write_str("rollback"),
        }
    }
}

#[derive(Debug, Error)]
pub enum CaddyAdminError {
    #[error("Caddy admin endpoint {endpoint} is unavailable: {reason}")]
    EndpointUnavailable {
        endpoint: Utf8PathBuf,
        reason: String,
    },

    #[error("Caddy admin {operation} request to {endpoint} timed out after {timeout_ms}ms")]
    RequestTimedOut {
        endpoint: Utf8PathBuf,
        operation: CaddyAdminOperation,
        timeout_ms: u128,
    },

    #[error(
        "Caddy admin {operation} request to {endpoint} may still be executing or may have been accepted: {reason}"
    )]
    RequestOutcomeUnknown {
        endpoint: Utf8PathBuf,
        operation: CaddyAdminOperation,
        reason: String,
    },

    #[error("Caddy admin {operation} request to {endpoint} was not sent: {reason}")]
    RequestNotSent {
        endpoint: Utf8PathBuf,
        operation: CaddyAdminOperation,
        reason: Box<Self>,
    },

    #[error("Caddy admin load at {endpoint} was rejected with HTTP {status}: {detail}")]
    LoadRejected {
        endpoint: Utf8PathBuf,
        status: u16,
        detail: String,
    },

    #[error("Caddy admin load at {endpoint} failed after returning HTTP {status}: {detail}")]
    LoadReportedFailure {
        endpoint: Utf8PathBuf,
        status: u16,
        detail: String,
    },

    #[error(
        "Caddy admin endpoint {endpoint} did not become ready within {timeout_ms}ms; last error: {last_error:?}"
    )]
    AdminReadinessTimedOut {
        endpoint: Utf8PathBuf,
        timeout_ms: u128,
        last_error: Option<String>,
    },

    #[error("runtime `{runtime}` ownership changed before Caddy admin load")]
    RuntimeOwnershipChanged { runtime: String },

    #[error("{original_error}; rolling back the runtime config also failed: {rollback_error}")]
    RollbackFailed {
        original_error: Box<Self>,
        rollback_error: Box<Self>,
    },

    #[error("Caddy admin {operation} task failed: {reason}")]
    TaskFailed {
        operation: CaddyAdminOperation,
        reason: String,
    },
}

impl CaddyAdminError {
    pub fn runtime_ownership_changed(runtime: impl Into<String>) -> Self {
        Self::RuntimeOwnershipChanged {
            runtime: runtime.into(),
        }
    }

    pub(crate) fn rollback_failed(
        operation: CaddyAdminOperation,
        original: DaemonError,
        rollback: DaemonError,
    ) -> DaemonError {
        let admin_error = |error, operation| {
            Box::new(match error {
                DaemonError::CaddyAdmin(error) => error,
                error => Self::TaskFailed {
                    operation,
                    reason: error.to_string(),
                },
            })
        };
        Self::RollbackFailed {
            original_error: admin_error(original, operation),
            rollback_error: admin_error(rollback, CaddyAdminOperation::Rollback),
        }
        .into()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaddyLoad {
    IfChanged,
    Force,
}

/// Loads a complete active Caddyfile through its Unix-domain admin socket.
pub async fn load_caddyfile(
    endpoint: &Utf8Path,
    bytes: impl AsRef<[u8]>,
    mode: CaddyLoad,
) -> Result<(), CaddyAdminError> {
    let response = send(endpoint, Some((bytes.as_ref(), mode))).await?;
    if !is_success(response.status) {
        return Err(CaddyAdminError::LoadRejected {
            endpoint: endpoint.to_owned(),
            status: response.status,
            detail: response_detail(&response),
        });
    }

    match successful_load_response_error(&response) {
        Ok(None) => Ok(()),
        Ok(Some(detail)) => Err(CaddyAdminError::LoadReportedFailure {
            endpoint: endpoint.to_owned(),
            status: response.status,
            detail,
        }),
        Err(reason) => Err(CaddyAdminError::RequestOutcomeUnknown {
            endpoint: endpoint.to_owned(),
            operation: CaddyAdminOperation::Load,
            reason,
        }),
    }
}

/// Waits for the Caddy admin API to expose its configuration endpoint.
pub async fn wait_until_ready(endpoint: &Utf8Path, budget: &Limit) -> Result<(), CaddyAdminError> {
    poll_readiness(
        budget,
        Some(&CADDY_ADMIN_REQUEST_TIMEOUT),
        READINESS_POLL_INTERVAL,
        || Ok(()),
        || async {
            let response = send(endpoint, None)
                .await
                .map_err(|error| error.to_string())?;
            if is_success(response.status) {
                Ok(())
            } else {
                Err(format!("HTTP status {}", response.status))
            }
        },
        |last_error| CaddyAdminError::AdminReadinessTimedOut {
            endpoint: endpoint.to_owned(),
            timeout_ms: budget.duration().as_millis(),
            last_error,
        },
    )
    .await
}

/// Send a stop only over the connection the monitor authenticated. The response
/// tells the monitor whether to wait for graceful exit, never whether to release.
pub(crate) async fn request_stop(
    endpoint: &Utf8Path,
    deadline: &Deadline,
    owned: impl FnOnce(&UnixStream) -> bool,
) -> bool {
    let Ok(Ok(stream)) = deadline
        .timeout(&CADDY_ADMIN_CONNECT_TIMEOUT, UnixStream::connect(endpoint))
        .await
    else {
        return false;
    };
    if !owned(&stream) {
        return false;
    }
    let request = Request::post("/stop")
        .header(HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .expect("the stop URI and host are fixed and valid");
    exchange_request(request, stream, false, deadline)
        .await
        .is_ok_and(|response| is_success(response.status))
}

async fn send(
    endpoint: &Utf8Path,
    caddyfile: Option<(&[u8], CaddyLoad)>,
) -> Result<AdminResponse, CaddyAdminError> {
    let request = Request::builder().header(HOST, "localhost");
    let (operation, request) = match caddyfile {
        Some((bytes, mode)) => {
            let mut request = request
                .method(Method::POST)
                .uri("/load")
                .header("content-type", "text/caddyfile");
            if mode == CaddyLoad::Force {
                request = request.header(CACHE_CONTROL, "must-revalidate");
            }
            (
                CaddyAdminOperation::Load,
                request.body(Full::new(Bytes::copy_from_slice(bytes))),
            )
        }
        None => (
            CaddyAdminOperation::Readiness,
            request
                .method(Method::GET)
                .uri("/config/")
                .body(Full::new(Bytes::new())),
        ),
    };
    let request = request.map_err(|error| CaddyAdminError::TaskFailed {
        operation,
        reason: error.to_string(),
    })?;
    send_request(endpoint, request, operation).await
}

pub(crate) async fn profile_request(
    endpoint: &Utf8Path,
    method: Method,
    uri: &str,
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), CaddyAdminError> {
    let operation = CaddyAdminOperation::Profile;
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(HOST, "localhost")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .map_err(|error| CaddyAdminError::TaskFailed {
            operation,
            reason: error.to_string(),
        })?;
    let response = send_request(endpoint, request, operation).await?;
    Ok((response.status, response.body))
}

async fn send_request(
    endpoint: &Utf8Path,
    request: Request<Full<Bytes>>,
    operation: CaddyAdminOperation,
) -> Result<AdminResponse, CaddyAdminError> {
    let deadline = Deadline::after(&CADDY_ADMIN_REQUEST_TIMEOUT);
    let stream = match deadline
        .timeout(
            &CADDY_ADMIN_CONNECT_TIMEOUT,
            UnixStream::connect(endpoint.as_std_path()),
        )
        .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            return Err(request_not_sent(
                endpoint,
                operation,
                CaddyAdminError::EndpointUnavailable {
                    endpoint: endpoint.to_owned(),
                    reason: error.to_string(),
                },
            ));
        }
        Err(_) => {
            return Err(request_not_sent(
                endpoint,
                operation,
                CaddyAdminError::RequestTimedOut {
                    endpoint: endpoint.to_owned(),
                    operation,
                    timeout_ms: CADDY_ADMIN_CONNECT_TIMEOUT.duration().as_millis(),
                },
            ));
        }
    };

    let timeout_ms = CADDY_ADMIN_REQUEST_TIMEOUT.duration().as_millis();
    match exchange_request(
        request,
        stream,
        operation != CaddyAdminOperation::Readiness,
        &deadline,
    )
    .await
    {
        Ok(response) => Ok(response),
        Err(ExchangeError::Transport(error)) => Err(map_exchange_error(endpoint, operation, error)),
        Err(ExchangeError::TimedOut) if operation == CaddyAdminOperation::Load => {
            Err(CaddyAdminError::RequestOutcomeUnknown {
                endpoint: endpoint.to_owned(),
                operation,
                reason: format!("request timed out after {timeout_ms}ms"),
            })
        }
        Err(ExchangeError::TimedOut) => Err(CaddyAdminError::RequestTimedOut {
            endpoint: endpoint.to_owned(),
            operation,
            timeout_ms,
        }),
    }
}

#[derive(Debug, Default)]
struct AdminResponse {
    status: u16,
    body: Vec<u8>,
    body_truncated: bool,
    body_read_error: Option<String>,
}

async fn exchange_request(
    request: Request<Full<Bytes>>,
    stream: UnixStream,
    include_response_detail: bool,
    deadline: &Deadline,
) -> Result<AdminResponse, ExchangeError> {
    let (mut sender, connection) = deadline
        .timeout(
            &CADDY_ADMIN_REQUEST_TIMEOUT,
            http1::handshake(TokioIo::new(stream)),
        )
        .await
        .map_err(|_error| ExchangeError::TimedOut)?
        .map_err(ExchangeError::Transport)?;
    let connection_task = tokio::spawn(connection);
    let response = match deadline
        .timeout(&CADDY_ADMIN_REQUEST_TIMEOUT, sender.send_request(request))
        .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            connection_task.abort();
            return Err(ExchangeError::Transport(error));
        }
        Err(_error) => {
            connection_task.abort();
            return Err(ExchangeError::TimedOut);
        }
    };
    let mut result = AdminResponse {
        status: response.status().as_u16(),
        ..AdminResponse::default()
    };
    if include_response_detail {
        result.body.reserve(MAX_RESPONSE_DETAIL_BYTES);
        match deadline
            .timeout(
                &CADDY_ADMIN_REQUEST_TIMEOUT,
                bounded_response_body(response.into_body(), &mut result),
            )
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => result.body_read_error = Some(error.to_string()),
            Err(_error) => {
                result.body_read_error = Some(format!(
                    "response body timed out after {}ms",
                    CADDY_ADMIN_REQUEST_TIMEOUT.duration().as_millis()
                ));
            }
        }
    }
    connection_task.abort();
    Ok(result)
}

enum ExchangeError {
    Transport(hyper::Error),
    TimedOut,
}

async fn bounded_response_body(
    mut body: hyper::body::Incoming,
    response: &mut AdminResponse,
) -> Result<(), hyper::Error> {
    while let Some(frame) = body.frame().await {
        let frame = frame?;
        let Some(data) = frame.data_ref() else {
            continue;
        };
        let remaining = MAX_LOAD_RESPONSE_BYTES.saturating_sub(response.body.len());
        response
            .body
            .extend_from_slice(&data[..data.len().min(remaining)]);
        response.body_truncated |= data.len() > remaining;
    }

    Ok(())
}

fn response_detail(response: &AdminResponse) -> String {
    let detail_length = response.body.len().min(MAX_RESPONSE_DETAIL_BYTES);
    let mut detail = match String::from_utf8(response.body[..detail_length].to_vec()) {
        Ok(detail) => detail,
        Err(_) => "<non-UTF-8 response detail>".to_owned(),
    };

    if response.body_truncated || response.body.len() > MAX_RESPONSE_DETAIL_BYTES {
        detail.push_str("...");
    }
    if let Some(error) = &response.body_read_error {
        if !detail.is_empty() {
            detail.push_str("; ");
        }
        detail.push_str("response body read failed: ");
        detail.push_str(error);
    }

    detail
}

fn successful_load_response_error(response: &AdminResponse) -> Result<Option<String>, String> {
    if let Some(error) = &response.body_read_error {
        return Err(format!(
            "successful response body could not be read completely: {error}"
        ));
    }
    if response.body_truncated {
        return Err(format!(
            "successful response body exceeded {MAX_LOAD_RESPONSE_BYTES} bytes"
        ));
    }
    if response.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }

    let values = Deserializer::from_slice(&response.body)
        .into_iter::<Value>()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("successful response body was not valid JSON: {error}"))?;

    match values.as_slice() {
        [warnings] if is_adapter_warnings(warnings) => Ok(None),
        [error] => caddy_api_error(error)
            .map(str::to_owned)
            .map(Some)
            .ok_or_else(|| {
                "successful response body was neither adapter warnings nor an API error".to_owned()
            }),
        // Keep this HTTP 200 case until every Caddy or FrankenPHP build PV can run or adopt
        // includes the Caddy 2.11.6 fix.
        [warnings, error] if is_adapter_warnings(warnings) => caddy_api_error(error)
            .map(str::to_owned)
            .map(Some)
            .ok_or_else(|| {
                "successful response contained unexpected data after adapter warnings".to_owned()
            }),
        _ => Err("successful response contained unexpected data".to_owned()),
    }
}

fn is_adapter_warnings(value: &Value) -> bool {
    value.is_array()
        || value.as_object().is_some_and(|object| {
            object.len() == 1 && object.get("warnings").is_some_and(Value::is_array)
        })
}

fn caddy_api_error(value: &Value) -> Option<&str> {
    value.get("error").and_then(Value::as_str)
}

fn map_exchange_error(
    endpoint: &Utf8Path,
    operation: CaddyAdminOperation,
    error: hyper::Error,
) -> CaddyAdminError {
    if operation == CaddyAdminOperation::Load {
        CaddyAdminError::RequestOutcomeUnknown {
            endpoint: endpoint.to_owned(),
            operation,
            reason: error.to_string(),
        }
    } else {
        CaddyAdminError::EndpointUnavailable {
            endpoint: endpoint.to_owned(),
            reason: error.to_string(),
        }
    }
}

fn request_not_sent(
    endpoint: &Utf8Path,
    operation: CaddyAdminOperation,
    reason: CaddyAdminError,
) -> CaddyAdminError {
    CaddyAdminError::RequestNotSent {
        endpoint: endpoint.to_owned(),
        operation,
        reason: Box::new(reason),
    }
}

fn is_success(status: u16) -> bool {
    (200..300).contains(&status)
}
