use std::time::Duration;

use crate::supervisor::poll_readiness;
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

#[derive(Debug, Error)]
pub enum CaddyAdminError {
    #[error("Caddy admin endpoint {endpoint} is unavailable: {reason}")]
    EndpointUnavailable {
        endpoint: Utf8PathBuf,
        reason: String,
    },

    #[error(
        "Caddy admin load request to {endpoint} may still be executing or may have been accepted: {reason}"
    )]
    RequestOutcomeUnknown {
        endpoint: Utf8PathBuf,
        reason: String,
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
}

impl CaddyAdminError {
    pub fn runtime_ownership_changed(runtime: impl Into<String>) -> Self {
        Self::RuntimeOwnershipChanged {
            runtime: runtime.into(),
        }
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
    let request = match caddyfile {
        Some((bytes, mode)) => {
            let mut request = request
                .method(Method::POST)
                .uri("/load")
                .header("content-type", "text/caddyfile");
            if mode == CaddyLoad::Force {
                request = request.header(CACHE_CONTROL, "must-revalidate");
            }
            request.body(Full::new(Bytes::copy_from_slice(bytes)))
        }
        None => request
            .method(Method::GET)
            .uri("/config/")
            .body(Full::new(Bytes::new())),
    }
    .expect("the admin URIs and headers are fixed and valid");
    let deadline = Deadline::after(&CADDY_ADMIN_REQUEST_TIMEOUT);
    let unavailable = |reason| CaddyAdminError::EndpointUnavailable {
        endpoint: endpoint.to_owned(),
        reason,
    };
    let stream = deadline
        .timeout(&CADDY_ADMIN_CONNECT_TIMEOUT, UnixStream::connect(endpoint))
        .await
        .map_err(|_| {
            unavailable(format!(
                "connect timed out after {}ms",
                CADDY_ADMIN_CONNECT_TIMEOUT.duration().as_millis()
            ))
        })?
        .map_err(|error| unavailable(error.to_string()))?;

    // After connecting, a failed exchange can leave a load running in Caddy.
    exchange_request(request, stream, caddyfile.is_some(), &deadline)
        .await
        .map_err(|reason| {
            if caddyfile.is_some() {
                CaddyAdminError::RequestOutcomeUnknown {
                    endpoint: endpoint.to_owned(),
                    reason,
                }
            } else {
                unavailable(reason)
            }
        })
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
) -> Result<AdminResponse, String> {
    let timed_out = || {
        format!(
            "request timed out after {}ms",
            CADDY_ADMIN_REQUEST_TIMEOUT.duration().as_millis()
        )
    };
    let (mut sender, connection) = deadline
        .timeout(
            &CADDY_ADMIN_REQUEST_TIMEOUT,
            http1::handshake(TokioIo::new(stream)),
        )
        .await
        .map_err(|_error| timed_out())?
        .map_err(|error| error.to_string())?;
    let connection_task = tokio::spawn(connection);
    let response = match deadline
        .timeout(&CADDY_ADMIN_REQUEST_TIMEOUT, sender.send_request(request))
        .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            connection_task.abort();
            return Err(error.to_string());
        }
        Err(_error) => {
            connection_task.abort();
            return Err(timed_out());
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
    let mut detail = String::from_utf8_lossy(&response.body[..detail_length]).into_owned();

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

    // Caddy before 2.11.6 can return an API error after adapter warnings with HTTP 200.
    let remaining = match values.as_slice() {
        [warnings, rest @ ..] if is_adapter_warnings(warnings) => rest,
        values => values,
    };
    match remaining {
        [] => Ok(None),
        [value] if let Some(Value::String(error)) = value.get("error") => Ok(Some(error.clone())),
        _ => Err("successful response contained unexpected data".to_owned()),
    }
}

fn is_adapter_warnings(value: &Value) -> bool {
    value.is_array()
        || value.as_object().is_some_and(|object| {
            object.len() == 1 && object.get("warnings").is_some_and(Value::is_array)
        })
}

fn is_success(status: u16) -> bool {
    (200..300).contains(&status)
}
