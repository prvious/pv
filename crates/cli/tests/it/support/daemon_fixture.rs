use std::os::unix::net::UnixListener;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use cli::Environment;
use platform::clock::real;
#[cfg(target_os = "macos")]
use protocol::DaemonResponse;
use protocol::{DaemonCommand, DaemonRequest, PROTOCOL_VERSION};
use state::PvPaths;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener as AsyncUnixListener;
use tokio::sync::oneshot;

use super::{RunOutput, run_pv};

const REQUEST_GUARD: Duration = Duration::from_secs(30);

pub(crate) type Exchange = (DaemonCommand, String);

#[cfg(target_os = "macos")]
pub(crate) fn health_response() -> Exchange {
    (
        DaemonCommand::Health,
        serde_json::to_string(&DaemonResponse::ok("daemon healthy")).unwrap(),
    )
}

pub(crate) fn reconcile(response: String) -> Exchange {
    (
        DaemonCommand::RunJob {
            kind: "reconcile".to_owned(),
            scope: "system".to_owned(),
        },
        response,
    )
}

pub(crate) fn run(
    paths: &PvPaths,
    environment: &impl Environment,
    args: &[&str],
    exchanges: impl IntoIterator<Item = Exchange>,
) -> Result<RunOutput> {
    let mut exchanges = exchanges.into_iter().collect::<Vec<_>>().into_iter();
    serve(
        paths,
        exchanges.len(),
        || run_pv(args, environment),
        |_| Ok(exchanges.next().unwrap()),
    )
}

/// Generate each reply after its request arrives, so a fixture can simulate a competing
/// mutation or perform work on behalf of a reconciliation job.
pub(crate) fn serve<Output: std::fmt::Debug>(
    paths: &PvPaths,
    expected_requests: usize,
    command: impl FnOnce() -> Result<Output>,
    mut exchange: impl FnMut(usize) -> Result<Exchange> + Send,
) -> Result<Output> {
    state::fs::ensure_user_dir(paths.run())?;
    state::fs::remove_file_if_exists(&paths.daemon_socket())?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    listener.set_nonblocking(true)?;
    thread::scope(|scope| {
        let (command_running, mut command_done) = oneshot::channel::<()>();
        let server = scope.spawn(move || -> Result<usize> {
            daemon::block_on(async {
                let listener = AsyncUnixListener::from_std(listener)?;
                let mut served = 0;
                for request_number in 1..=expected_requests {
                    let serve_request = async {
                        let (stream, _) = listener.accept().await?;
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
                        let (command, response) = exchange(request_number)?;
                        let expected = DaemonRequest {
                            protocol_version: PROTOCOL_VERSION,
                            command,
                        };
                        ensure!(
                            line == format!("{}\n", serde_json::to_string(&expected)?),
                            "request {request_number} expected {expected:?}, got {line:?}"
                        );
                        stream.write_all(format!("{response}\n").as_bytes()).await?;

                        anyhow::Ok(())
                    };
                    tokio::select! {
                        biased;
                        result = serve_request => result?,
                        _ = &mut command_done => break,
                    };
                    served += 1;
                }

                Ok(served)
            })
        });
        let output = command();
        drop(command_running);
        let served = server
            .join()
            .map_err(|_error| anyhow!("fake daemon thread panicked"))??;
        let output = output?;
        ensure!(
            served == expected_requests,
            "CLI finished after {served} of {expected_requests} expected daemon requests: {output:?}"
        );
        Ok(output)
    })
}
