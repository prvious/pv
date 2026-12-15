use std::io::{Read, Write};
use std::time::Duration;

use url::Url;

use crate::{ResourcesError, Result};

const DOWNLOAD_BUFFER_SIZE: usize = 8192;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const MANIFEST_BODY_TIMEOUT: Duration = Duration::from_secs(30);
const ARTIFACT_BODY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Reject backslashes before parsing, since URL parsing can treat them as slashes.
pub fn parse_https_url(value: &str) -> Option<Url> {
    if value.contains('\\') {
        return None;
    }
    Url::parse(value)
        .ok()
        .filter(|url| url.scheme() == "https" && url.host_str().is_some())
}

pub trait ResourceHttpClient {
    /// Fetches UTF-8 text from `url`.
    ///
    /// Implementations should return [`ResourcesError::HttpRequestFailed`] for
    /// transport or response-body read failures and
    /// [`ResourcesError::HttpStatusFailed`] for HTTP status responses.
    fn get_text(&self, url: &str) -> Result<String>;

    /// Streams bytes from `url` into `writer`.
    ///
    /// Implementations should return [`ResourcesError::HttpRequestFailed`] for
    /// transport or response-body read failures and
    /// [`ResourcesError::HttpStatusFailed`] for HTTP status responses.
    /// Destination write failures must use a non-retriable error such as
    /// [`ResourcesError::DownloadWriteFailed`] so the downloader does not retry
    /// local filesystem failures as network failures.
    fn download(&self, url: &str, writer: &mut dyn Write) -> Result<()>;
}

#[derive(Clone, Debug)]
pub struct UreqResourceHttpClient {
    text_agent: ureq::Agent,
    download_agent: ureq::Agent,
}

impl Default for UreqResourceHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqResourceHttpClient {
    pub fn new() -> Self {
        Self {
            text_agent: agent(RESPONSE_HEADER_TIMEOUT, MANIFEST_BODY_TIMEOUT),
            download_agent: agent(RESPONSE_HEADER_TIMEOUT, ARTIFACT_BODY_TIMEOUT),
        }
    }
}

fn agent(headers: Duration, body: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_resolve(Some(CONNECT_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(headers))
        .timeout_recv_body(Some(body))
        .build()
        .into()
}

impl ResourceHttpClient for UreqResourceHttpClient {
    fn get_text(&self, url: &str) -> Result<String> {
        let mut response = self
            .text_agent
            .get(url)
            .call()
            .map_err(|source| http_error(url, source))?;

        response
            .body_mut()
            .read_to_string()
            .map_err(|source| ResourcesError::HttpRequestFailed {
                url: url.to_string(),
                reason: source.to_string(),
            })
    }

    fn download(&self, url: &str, writer: &mut dyn Write) -> Result<()> {
        let mut response = self
            .download_agent
            .get(url)
            .call()
            .map_err(|source| http_error(url, source))?;
        let mut reader = response.body_mut().as_reader();
        let mut buffer = [0_u8; DOWNLOAD_BUFFER_SIZE];

        loop {
            let read =
                reader
                    .read(&mut buffer)
                    .map_err(|source| ResourcesError::HttpRequestFailed {
                        url: url.to_string(),
                        reason: source.to_string(),
                    })?;
            if read == 0 {
                return Ok(());
            }

            writer.write_all(&buffer[..read]).map_err(|source| {
                ResourcesError::DownloadWriteFailed {
                    url: url.to_string(),
                    reason: source.to_string(),
                }
            })?;
        }
    }
}

fn http_error(url: &str, source: ureq::Error) -> ResourcesError {
    match source {
        ureq::Error::StatusCode(status_code) => ResourcesError::HttpStatusFailed {
            url: url.to_string(),
            status_code,
        },
        error => ResourcesError::HttpRequestFailed {
            url: url.to_string(),
            reason: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::time::Duration;

    use anyhow::Result;

    use super::{MANIFEST_BODY_TIMEOUT, UreqResourceHttpClient, agent};
    use crate::{ResourceHttpClient, ResourcesError};

    #[test]
    fn ureq_client_times_out_when_response_headers_stall() -> Result<()> {
        // The kernel completes the local handshake. Leave the request queued
        // until the client times out waiting for response headers.
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let url = format!("http://{}/manifest.json", listener.local_addr()?);
        let client = UreqResourceHttpClient {
            text_agent: agent(Duration::from_millis(40), MANIFEST_BODY_TIMEOUT),
            ..UreqResourceHttpClient::new()
        };

        let result = client.get_text(&url);
        listener.set_nonblocking(true)?;
        let _connection = listener.accept()?;
        assert!(
            matches!(&result, Err(ResourcesError::HttpRequestFailed { reason, .. }) if reason.contains("timeout")),
            "{result:?}"
        );
        Ok(())
    }
}
