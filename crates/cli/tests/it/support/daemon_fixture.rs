use std::os::unix::net::UnixListener;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use platform::clock::real;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener as AsyncUnixListener;
use tokio::sync::oneshot;

use super::RunOutput;

const REQUEST_GUARD: Duration = Duration::from_secs(30);

/// Handles one request and response line per connection until the CLI finishes.
pub(crate) fn run_with_daemon_fixture<Request: Send>(
    listener: UnixListener,
    expected_requests: usize,
    command: impl FnOnce() -> Result<RunOutput>,
    mut handle_request: impl FnMut(&str) -> Result<(Request, String)> + Send,
) -> Result<(RunOutput, Vec<Request>)> {
    listener.set_nonblocking(true)?;
    thread::scope(|scope| {
        let (command_running, mut command_done) = oneshot::channel::<()>();
        let server = scope.spawn(move || -> Result<Vec<Request>> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let listener = AsyncUnixListener::from_std(listener)?;
                    let mut requests = Vec::new();
                    for request_number in 1..=expected_requests {
                        let (stream, _address) = tokio::select! {
                            biased;
                            connection = listener.accept() => connection?,
                            _ = &mut command_done => break,
                        };
                        let serve_request = async {
                            let mut stream = BufReader::new(stream);
                            let mut line = String::new();
                            real::timeout(REQUEST_GUARD, stream.read_line(&mut line))
                                .await
                                .with_context(|| {
                                    format!("fake daemon timed out waiting for complete request {request_number}")
                                })??;
                            ensure!(
                                line.ends_with('\n'),
                                "peer closed before completing daemon request {request_number}"
                            );
                            let (request, response) = handle_request(line.trim_end())?;
                            stream.write_all(format!("{response}\n").as_bytes()).await?;

                            Ok(request)
                        };
                        let request = tokio::select! {
                            biased;
                            result = serve_request => result?,
                            _ = &mut command_done => break,
                        };
                        requests.push(request);
                    }

                    Ok(requests)
                })
        });
        let output = command();
        drop(command_running);
        let requests = server
            .join()
            .map_err(|_error| anyhow!("fake daemon thread panicked"))??;
        let output = output?;
        ensure!(
            requests.len() == expected_requests,
            "CLI finished after {} of {expected_requests} expected daemon requests: {output:?}",
            requests.len()
        );

        Ok((output, requests))
    })
}
