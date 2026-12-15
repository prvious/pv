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
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

use crate::events::{EventKind, EventLog};
use crate::{MailpitAfterResponse, accept, fake::Started};

/// Mailpit greets with the machine's hostname; PV never reads it.
const MAILPIT_GREETING: &str = "220 localhost Mailpit ESMTP Service ready\r\n";
/// PV only checks the dashboard's status.
const DASHBOARD_PAGE: &str = "<!DOCTYPE html>\n<html><head><title>Mailpit</title></head></html>\n";

/// Handles `mailpit --smtp <address> --listen <address> --database <path>
/// [--disable-version-check]`.
pub(crate) async fn start(
    argv: &[String],
    after_response: MailpitAfterResponse,
    events: &EventLog,
) -> Result<Started> {
    let (mut smtp, mut listen, mut database) = (None, None, None);
    let mut arguments = argv.iter().skip(1);
    while let Some(flag) = arguments.next() {
        let slot = match flag.as_str() {
            "--disable-version-check" => continue,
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
    tokio::spawn(serve_http(dashboard, after_response, events.clone()));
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

async fn serve_http(listener: TcpListener, after_response: MailpitAfterResponse, events: EventLog) {
    let answered = Arc::new(AtomicBool::new(false));
    loop {
        let stream = accept(&listener).await;
        let answered = Arc::clone(&answered);
        let events = events.clone();
        tokio::spawn(async move {
            // The peer can open another connection before this response is flushed.
            // Only the connection that handled the request can trigger an exit.
            let exit = AtomicBool::new(false);
            let service = service_fn(|request: Request<Incoming>| {
                let already_answered = answered.swap(true, Ordering::Relaxed);
                let response = match after_response {
                    MailpitAfterResponse::Unavailable if already_answered => {
                        response(StatusCode::SERVICE_UNAVAILABLE, None, "")
                    }
                    _ => mailpit_route(request.uri().path()),
                };
                if after_response == MailpitAfterResponse::Exit {
                    exit.store(true, Ordering::Relaxed);
                    let _record_result = events.record(EventKind::Exit { code: 0 });
                }
                async move { Ok::<_, Infallible>(response) }
            });
            let _connection_result = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
            if exit.load(Ordering::Relaxed) {
                std::process::exit(0);
            }
        });
    }
}

fn response(
    status: StatusCode,
    content_type: Option<&'static str>,
    body: &'static str,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    *response.status_mut() = status;
    if let Some(content_type) = content_type {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    }

    response
}

fn print_error(line: &str) {
    let _write_result = writeln!(io::stderr(), "{line}");
}

/// Prints `message` as Mailpit logs errors, without the timestamp.
fn log_error(message: &str) {
    print_error(&format!("level=error msg=\"{message}\""));
}
