use std::assert_matches;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use anyhow::{Error, Result, bail};
use camino::Utf8PathBuf;
use camino_tempfile::tempdir;
use daemon::{
    CADDY_ADMIN_REQUEST_TIMEOUT, CaddyAdminError, CaddyAdminOperation, CaddyLoad,
    MAX_RESPONSE_DETAIL_BYTES, load_caddyfile, wait_until_ready,
};
use hyper::Request;
use platform::clock::Limit;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const READINESS: Limit = Limit::new("admin readiness", Duration::from_secs(5));

/// Every load gets exactly one request, even if the result leaves its outcome unknown.
async fn load_response(response: Vec<u8>) -> Result<(), CaddyAdminError> {
    let (endpoint, server) = spawn_response_server(vec![response]).unwrap();
    let body = b"{\n    apps {}\n}\n";
    let result = load_caddyfile(&endpoint, body, CaddyLoad::IfChanged).await;
    let requests = server.await.unwrap().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method(), "POST");
    assert_eq!(request.uri(), "/load");
    assert_eq!(request.headers()["host"], "localhost");
    assert_eq!(request.headers()["content-type"], "text/caddyfile");
    assert_eq!(request.body(), body);
    if let Err(CaddyAdminError::RequestOutcomeUnknown {
        endpoint: actual,
        operation,
        ..
    }) = &result
    {
        assert_eq!(actual, &endpoint);
        assert_eq!(*operation, CaddyAdminOperation::Load);
    }
    result
}

#[tokio::test]
async fn load_caddyfile_checks_for_api_errors_after_adapter_warnings() -> Result<()> {
    load_response(http_response(204, b"")).await?;
    let warnings =
        r#"[{"file":"Caddyfile","line":2,"message":"Caddyfile input is not formatted"}]"#;
    let frankenphp = format!(r#"{{"warnings":{warnings}}}"#);
    for prefix in ["", warnings, &frankenphp] {
        load_response(http_response(200, prefix.as_bytes())).await?;
        let body = format!("{prefix}{{\"error\":\"loading config: listener unavailable\"}}\n");
        let error = load_response(http_response(200, body.as_bytes()))
            .await
            .unwrap_err();
        assert_matches!(
            &error,
            CaddyAdminError::LoadReportedFailure { status: 200, detail, .. }
                if detail == "loading config: listener unavailable"
        );
    }
    Ok(())
}

#[tokio::test]
async fn load_caddyfile_requires_a_complete_success_response() {
    let warnings =
        br#"[{"message":"Caddyfile input is not formatted"}]{"error":"load failed"}garbage"#;
    for response in [
        http_response(200, warnings),
        // Hanging up before the promised 128 bytes leaves the body incomplete.
        b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nConnection: close\r\n\r\n[".to_vec(),
        b"not-an-http-response".to_vec(),
        http_response(200, &vec![b' '; 64 * 1024 + 1]),
    ] {
        let result = load_response(response).await;
        assert_matches!(result, Err(CaddyAdminError::RequestOutcomeUnknown { .. }));
    }
}

#[tokio::test]
async fn load_caddyfile_preserves_rejections_and_bounds_the_detail() {
    let truncated = b"HTTP/1.1 422 Unprocessable Entity\r\nContent-Length: 128\r\nConnection: close\r\n\r\nrejected";
    assert_matches!(
        load_response(truncated.to_vec()).await,
        Err(CaddyAdminError::LoadRejected { status: 422, .. })
    );

    let body = vec![b'x'; MAX_RESPONSE_DETAIL_BYTES + 128];
    let result = load_response(http_response(422, &body)).await;
    let Err(CaddyAdminError::LoadRejected { status, detail, .. }) = result else {
        panic!("expected a typed load rejection, got {result:?}");
    };
    assert_eq!(status, 422);
    assert_eq!(
        detail,
        format!("{}...", "x".repeat(MAX_RESPONSE_DETAIL_BYTES))
    );
}

#[tokio::test]
async fn load_caddyfile_distinguishes_connection_failure() -> Result<()> {
    let temp_dir = tempdir()?;
    let endpoint = temp_dir.path().join("missing.sock");

    let result = load_caddyfile(&endpoint, b"candidate\n", CaddyLoad::IfChanged).await;

    let Err(CaddyAdminError::RequestNotSent {
        endpoint: actual,
        operation: CaddyAdminOperation::Load,
        reason,
    }) = result
    else {
        bail!("expected a not-sent endpoint error, got {result:?}");
    };
    assert_eq!(actual, endpoint);
    assert_matches!(
        reason.as_ref(),
        CaddyAdminError::EndpointUnavailable { endpoint: actual, .. } if *actual == endpoint
    );

    Ok(())
}

#[tokio::test]
async fn load_caddyfile_has_a_bounded_request_timeout() -> Result<()> {
    let temp_dir = tempdir()?;
    let endpoint = temp_dir.path().join("admin.sock");
    let listener = UnixListener::bind(&endpoint)?;
    let (request_received, request_seen) = oneshot::channel();
    let server = tokio::task::spawn_blocking(move || -> Result<()> {
        let _temp_dir = temp_dir;
        let (mut stream, _) = listener.accept()?;
        let _request = read_request(&mut stream)?;
        let _sent = request_received.send(());
        // Never answers; returns once the client hangs up.
        let _closed = stream.read(&mut [0_u8; 1]);

        Ok(())
    });

    let clock = platform::clock::install_fake_for_test();
    let (result, ()) = tokio::try_join!(
        async {
            Ok::<_, Error>(load_caddyfile(&endpoint, b"candidate\n", CaddyLoad::IfChanged).await)
        },
        async {
            request_seen.await?;
            clock
                .advance_when_waiting(&CADDY_ADMIN_REQUEST_TIMEOUT)
                .await?;
            Ok(())
        },
    )?;

    let Err(CaddyAdminError::RequestOutcomeUnknown {
        endpoint: actual, ..
    }) = result
    else {
        bail!("expected an unknown post-contact request outcome, got {result:?}");
    };
    assert_eq!(actual, endpoint);
    server.await??;

    Ok(())
}

#[tokio::test]
async fn wait_until_ready_uses_config_endpoint_until_admin_is_ready() -> Result<()> {
    let (endpoint, server) = spawn_response_server(vec![
        http_response(503, b"starting"),
        http_response(200, b"{}"),
    ])?;

    wait_until_ready(&endpoint, &READINESS).await?;
    let requests = server.await??;

    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.method(), "GET");
        assert_eq!(request.uri(), "/config/");
        assert_eq!(request.headers()["host"], "localhost");
        assert!(request.body().is_empty());
    }

    Ok(())
}

#[tokio::test]
async fn wait_until_ready_reports_a_bounded_readiness_timeout() -> Result<()> {
    let (endpoint, server) = spawn_response_server(vec![http_response(503, b"starting")])?;

    let clock = platform::clock::install_fake_for_test();
    let (result, requests) = tokio::try_join!(
        async { Ok::<_, Error>(wait_until_ready(&endpoint, &READINESS).await) },
        async {
            // The fixture answers once; every later request fails to connect.
            let requests = server.await??;
            clock.advance_when_waiting(&READINESS).await?;
            Ok(requests)
        },
    )?;
    assert_eq!(requests.len(), 1);

    let Err(CaddyAdminError::AdminReadinessTimedOut {
        endpoint: actual,
        timeout_ms,
        ..
    }) = result
    else {
        bail!("expected a typed readiness timeout, got {result:?}");
    };
    assert_eq!(actual, endpoint);
    assert_eq!(timeout_ms, READINESS.duration().as_millis());

    Ok(())
}

type RecordedRequest = Request<Vec<u8>>;

fn spawn_response_server(
    responses: Vec<Vec<u8>>,
) -> Result<(Utf8PathBuf, JoinHandle<Result<Vec<RecordedRequest>>>)> {
    let temp_dir = tempdir()?;
    let endpoint = temp_dir.path().join("admin.sock");
    let listener = UnixListener::bind(&endpoint)?;
    let server = tokio::task::spawn_blocking(move || -> Result<Vec<RecordedRequest>> {
        let _temp_dir = temp_dir;
        let mut requests = Vec::with_capacity(responses.len());

        for response in responses {
            let (mut stream, _) = listener.accept()?;
            let request = read_request(&mut stream)?;
            stream.write_all(&response)?;
            requests.push(request);
        }

        Ok(requests)
    });

    Ok((endpoint, server))
}

fn read_request(stream: &mut UnixStream) -> Result<RecordedRequest> {
    let mut reader = BufReader::new(stream);
    let mut lines = reader.by_ref().take(64 * 1024).lines();
    let first = lines.next().unwrap()?;
    let mut parts = first.split_whitespace();
    let mut builder = Request::builder()
        .method(parts.next().unwrap())
        .uri(parts.next().unwrap());
    loop {
        let line = lines.next().unwrap()?;
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(':').unwrap();
        builder = builder.header(key, value.trim());
    }
    let mut request = builder.body(Vec::new())?;
    if let Some(length) = request.headers().get("content-length") {
        let length = length.to_str()?.parse()?;
        request.body_mut().resize(length, 0);
        reader.read_exact(request.body_mut())?;
    }
    Ok(request)
}

fn http_response(status: u16, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}
