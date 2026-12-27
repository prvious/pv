//! Mailpit's real command line and recordings of Mailpit 1.30.1 started by PV.

use std::convert::Infallible;
use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use camino::Utf8Path;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rustix::process::{Signal, getpid, kill_process};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use crate::{MailpitAfterResponse, accept, fake::Started, response};

/// Mailpit greets with the machine's hostname; PV never reads it.
const MAILPIT_GREETING: &str = "220 localhost Mailpit ESMTP Service ready\r\n";
/// PV only checks the dashboard's status.
const DASHBOARD_PAGE: &str = "<!DOCTYPE html>\n<html><head><title>Mailpit</title></head></html>\n";

/// Handles `mailpit --smtp <address> --listen <address> --database <path>
/// [--disable-version-check] [--smtp-auth-accept-any] [--smtp-auth-allow-insecure]
/// [--tags-username]`.
pub(crate) async fn start(
    argv: &[String],
    after_response: MailpitAfterResponse,
) -> Result<Started> {
    let (mut smtp, mut listen, mut database) = (None, None, None);
    let mut arguments = argv.iter().skip(1);
    while let Some(flag) = arguments.next() {
        let slot = match flag.as_str() {
            "--disable-version-check"
            | "--smtp-auth-accept-any"
            | "--smtp-auth-allow-insecure"
            | "--tags-username" => continue,
            "--smtp" => &mut smtp,
            "--listen" => &mut listen,
            "--database" => &mut database,
            _ => {
                print_error(&format!("Error: unknown flag: {flag}"));
                return Ok(Started::Exited(1));
            }
        };
        let Some(value) = arguments.next() else {
            print_error(&format!("Error: flag needs an argument: {flag}"));
            return Ok(Started::Exited(1));
        };
        *slot = Some(value.as_str());
    }
    let (Some(smtp), Some(listen), Some(database)) = (smtp, listen, database) else {
        bail!("expected `mailpit --smtp <address> --listen <address> --database <path>`");
    };
    if let Some(parent) = Utf8Path::new(database).parent()
        && !state::fs::path_is_directory(parent)?
    {
        log_error(&format!("[db] open {database}: no such file or directory"));
        return Ok(Started::Exited(1));
    }
    let Some(smtp) = bind(smtp).await? else {
        return Ok(Started::Exited(1));
    };
    let Some(dashboard) = bind(listen).await? else {
        return Ok(Started::Exited(1));
    };
    tokio::spawn(greet(smtp));
    tokio::spawn(serve_http(dashboard, after_response));
    Ok(Started::Serving)
}

fn mailpit_route(path: &str) -> Response<Full<Bytes>> {
    match path {
        "/" => response(
            StatusCode::OK,
            Some("text/html; charset=utf-8"),
            DASHBOARD_PAGE,
        ),
        "/readyz" | "/livez" => response(StatusCode::OK, None, ""),
        // Go's default not-found reply.
        _ => response(
            StatusCode::NOT_FOUND,
            Some("text/plain; charset=utf-8"),
            "404 page not found\n",
        ),
    }
}

/// Binds `address`, or logs Mailpit's error and returns `None` if it's busy.
async fn bind(address: &str) -> Result<Option<TcpListener>> {
    match TcpListener::bind(address).await {
        Ok(listener) => Ok(Some(listener)),
        Err(error) if error.kind() == ErrorKind::AddrInUse => {
            log_error(&format!(
                "listen tcp {address}: bind: address already in use"
            ));
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("binding {address}")),
    }
}

/// Sends the SMTP greeting, then holds each connection until the client closes it, as Mailpit
/// waits for commands.
async fn greet(listener: TcpListener) {
    loop {
        let mut stream = accept(&listener).await;
        tokio::spawn(async move {
            if stream.write_all(MAILPIT_GREETING.as_bytes()).await.is_ok() {
                let _copy_result = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
            }
        });
    }
}

async fn serve_http(listener: TcpListener, after_response: MailpitAfterResponse) {
    let answered = Arc::new(AtomicBool::new(false));
    loop {
        let stream = accept(&listener).await;
        if after_response == MailpitAfterResponse::Exit {
            tokio::spawn(answer_and_die(stream));
            continue;
        }
        let answered = Arc::clone(&answered);
        tokio::spawn(async move {
            let service = service_fn(|request: Request<Incoming>| {
                let already_answered = answered.swap(true, Ordering::Relaxed);
                let response = match after_response {
                    MailpitAfterResponse::Unavailable if already_answered => {
                        response(StatusCode::SERVICE_UNAVAILABLE, None, "")
                    }
                    _ => mailpit_route(request.uri().path()),
                };
                async move { Ok::<_, Infallible>(response) }
            });
            let _connection_result = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

/// PV looks for an exit 25 ms after a healthy reply. A normal exit can take longer on a busy
/// machine, so this one follows the reply in the next system call.
async fn answer_and_die(mut stream: TcpStream) -> io::Result<()> {
    if stream.read(&mut [0; 1024]).await? > 0 {
        stream.writable().await?;
        stream.try_write(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")?;
        kill_process(getpid(), Signal::KILL)?;
    }

    Ok(())
}

fn print_error(line: &str) {
    let _write_result = writeln!(io::stderr(), "{line}");
}

/// Prints `message` as Mailpit logs errors, without the timestamp.
fn log_error(message: &str) {
    print_error(&format!("level=error msg=\"{message}\""));
}
