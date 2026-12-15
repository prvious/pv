//! HTTP fixtures shared by the resource, daemon and CLI suites.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::{ResourceHttpClient, ResourcesError, Result};

/// Clones observe the same requests and consume the same queue.
#[derive(Clone, Debug, Default)]
pub struct ScriptedClient(Arc<Mutex<Responses>>);

#[derive(Debug, Default)]
struct Responses {
    texts: VecDeque<Result<String>>,
    downloads: VecDeque<Result<Vec<u8>>>,
    text_requests: usize,
    byte_requests: usize,
}

impl ScriptedClient {
    fn responses(&self) -> MutexGuard<'_, Responses> {
        self.0.lock().expect("scripted HTTP client lock poisoned")
    }

    pub fn queue_text(&self, response: Result<String>) {
        self.responses().texts.push_back(response);
    }

    pub fn with_text(self, text: &str) -> Self {
        self.queue_text(Ok(text.to_owned()));
        self
    }

    pub fn with_text_error(self, error: ResourcesError) -> Self {
        self.queue_text(Err(error));
        self
    }

    pub fn with_bytes(self, bytes: &[u8]) -> Self {
        self.responses().downloads.push_back(Ok(bytes.to_vec()));
        self
    }

    pub fn with_download_error(self, error: ResourcesError) -> Self {
        self.responses().downloads.push_back(Err(error));
        self
    }

    pub fn text_request_count(&self) -> usize {
        self.responses().text_requests
    }

    pub fn byte_request_count(&self) -> usize {
        self.responses().byte_requests
    }
}

impl ResourceHttpClient for ScriptedClient {
    fn get_text(&self, url: &str) -> Result<String> {
        let mut responses = self.responses();
        responses.text_requests += 1;
        responses.texts.pop_front().unwrap_or_else(|| {
            Err(ResourcesError::HttpRequestFailed {
                url: url.to_owned(),
                reason: "no scripted text response".to_owned(),
            })
        })
    }

    fn download(&self, url: &str, writer: &mut dyn Write) -> Result<()> {
        let bytes = {
            let mut responses = self.responses();
            responses.byte_requests += 1;
            responses.downloads.pop_front().unwrap_or_else(|| {
                Err(ResourcesError::HttpRequestFailed {
                    url: url.to_owned(),
                    reason: "no scripted byte response".to_owned(),
                })
            })?
        };
        writer
            .write_all(&bytes)
            .map_err(|source| ResourcesError::DownloadWriteFailed {
                url: url.to_owned(),
                reason: source.to_string(),
            })
    }
}
