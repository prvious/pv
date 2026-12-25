use std::io::{self, Read, Write};
use std::time::Duration;

use url::Url;

use crate::{ResourcesError, Result};

const DOWNLOAD_BUFFER_SIZE: usize = 8192;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// Covers the TCP connection and the TLS handshake together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connection may go without receiving anything. This is an artifact download's only
/// limit once its body starts, so a slow download finishes as long as bytes keep arriving.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// The limit for the whole manifest, which is small. PV can often use its saved copy instead.
const MANIFEST_BODY_TIMEOUT: Duration = Duration::from_secs(30);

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

    /// Streams the bytes of `url` that follow the first `offset` into `writer`.
    ///
    /// When the server can't continue at `offset`, implementations should
    /// return [`ResourcesError::HttpStatusFailed`] without writing anything.
    /// Implementations should return [`ResourcesError::HttpRequestFailed`] for
    /// transport or response-body read failures and
    /// [`ResourcesError::HttpStatusFailed`] for HTTP status responses.
    /// Destination write failures must use a non-retriable error such as
    /// [`ResourcesError::DownloadWriteFailed`] so the downloader does not retry
    /// local filesystem failures as network failures.
    fn download(&self, url: &str, offset: u64, writer: &mut dyn Write) -> Result<()>;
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
        Self::with_timeouts(RESPONSE_HEADER_TIMEOUT, STALL_TIMEOUT)
    }

    fn with_timeouts(headers: Duration, stall: Duration) -> Self {
        let agent = |body| {
            ureq::Agent::config_builder()
                .timeout_resolve(Some(RESOLVE_TIMEOUT))
                .timeout_connect(Some(CONNECT_TIMEOUT))
                .timeout_recv_response(Some(headers))
                .timeout_per_read(Some(stall))
                .timeout_recv_body(body)
                .build()
                .into()
        };
        Self {
            text_agent: agent(Some(MANIFEST_BODY_TIMEOUT)),
            download_agent: agent(None),
        }
    }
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

    fn download(&self, url: &str, offset: u64, writer: &mut dyn Write) -> Result<()> {
        let mut request = self.download_agent.get(url);
        if offset > 0 {
            request = request.header("Range", format!("bytes={offset}-"));
        }
        let mut response = request.call().map_err(|source| http_error(url, source))?;
        let range = response
            .headers()
            .get("Content-Range")
            .and_then(|range| range.to_str().ok())
            .and_then(|range| range.strip_prefix(&format!("bytes {offset}-")))
            .and_then(|range| range.split_once('/'));
        let (already_written, more_ranges) = match (response.status().as_u16(), range) {
            _ if offset == 0 => (0, false),
            (206, Some((end, total))) => {
                // A server may cap the range even when we asked for all remaining bytes.
                let more = matches!(
                    (end.parse::<u64>(), total.parse::<u64>()),
                    (Ok(end), Ok(total)) if end < total.saturating_sub(1)
                );
                (0, more)
            }
            // The server ignored the range and sends the whole file.
            (200, _) => (offset, false),
            (status_code, _) => {
                return Err(ResourcesError::HttpStatusFailed {
                    url: url.to_string(),
                    status_code,
                });
            }
        };
        let read_failed = |source: io::Error| ResourcesError::HttpRequestFailed {
            url: url.to_string(),
            reason: source.to_string(),
        };
        let mut reader = response.body_mut().as_reader();
        io::copy(&mut reader.by_ref().take(already_written), &mut io::sink())
            .map_err(read_failed)?;
        let mut buffer = [0_u8; DOWNLOAD_BUFFER_SIZE];

        loop {
            let read = reader.read(&mut buffer).map_err(read_failed)?;
            if read == 0 {
                break;
            }

            writer.write_all(&buffer[..read]).map_err(|source| {
                ResourcesError::DownloadWriteFailed {
                    url: url.to_string(),
                    reason: source.to_string(),
                }
            })?;
        }

        if more_ranges {
            return Err(ResourcesError::HttpRequestFailed {
                url: url.to_string(),
                reason: "the response covers only part of the remaining file".to_owned(),
            });
        }
        Ok(())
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
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    use anyhow::Result;
    use platform::clock::real;

    use super::{RESPONSE_HEADER_TIMEOUT, STALL_TIMEOUT, UreqResourceHttpClient};
    use crate::{ResourceHttpClient, ResourcesError};

    #[test]
    fn ureq_client_times_out_when_response_headers_stall() -> Result<()> {
        // The kernel completes the local handshake. Leave the request queued
        // until the client times out waiting for response headers.
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let url = format!("http://{}/manifest.json", listener.local_addr()?);
        let client =
            UreqResourceHttpClient::with_timeouts(Duration::from_millis(40), STALL_TIMEOUT);

        let result = client.get_text(&url);
        listener.set_nonblocking(true)?;
        let _connection = listener.accept()?;
        assert!(
            matches!(&result, Err(ResourcesError::HttpRequestFailed { reason, .. }) if reason.contains("timeout")),
            "{result:?}"
        );
        Ok(())
    }

    #[test]
    fn ureq_client_finishes_a_body_that_outlasts_the_header_timeout() -> Result<()> {
        let headers = Duration::from_secs(1);
        let client = UreqResourceHttpClient::with_timeouts(headers, STALL_TIMEOUT);
        let mut body = Vec::new();

        let result = serve_body_in_halves(
            |_| real::sleep_blocking(headers * 3 / 2),
            |url| client.download(url, 0, &mut body),
        )?;

        assert_eq!((result, body.as_slice()), (Ok(()), b"data".as_slice()));
        Ok(())
    }

    #[test]
    fn ureq_client_times_out_when_a_download_stalls() -> Result<()> {
        let client = UreqResourceHttpClient::with_timeouts(
            RESPONSE_HEADER_TIMEOUT,
            Duration::from_millis(40),
        );

        // Send nothing more until the client gives up and closes the connection.
        let result = serve_body_in_halves(
            |reader| drop(reader.read_line(&mut String::new())),
            |url| client.download(url, 0, &mut Vec::new()),
        )?;

        assert!(
            matches!(&result, Err(ResourcesError::HttpRequestFailed { reason, .. }) if reason.contains("timeout")),
            "{result:?}"
        );
        Ok(())
    }

    /// Serves the headers and half of the body, then the other half once `pause` returns.
    fn serve_body_in_halves<T>(
        pause: impl FnOnce(&mut BufReader<&TcpStream>) + Send,
        request: impl FnOnce(&str) -> T,
    ) -> Result<T> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?;
        let url = format!("http://{address}/artifact.tar.gz");
        std::thread::scope(|scope| {
            let server = scope.spawn(|| -> Result<()> {
                let (mut stream, _) = listener.accept()?;
                // A client that never gives up must fail the test, not hang it.
                stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                let reader = stream.try_clone()?;
                let mut reader = BufReader::new(&reader);
                let mut line = String::new();
                while reader.read_line(&mut line)? > "\r\n".len() {
                    line.clear();
                }
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nda")?;
                pause(&mut reader);
                // Fails when the client gave up and closed the connection.
                let _ = stream.write_all(b"ta");
                Ok(())
            });
            let result = request(&url);
            // Unblocks the server if the request never reached it, for example behind a proxy.
            drop(TcpStream::connect(address));
            server.join().unwrap()?;
            Ok(result)
        })
    }
}
