use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

use crate::daemon_fixture::{shutdown_after, start_without_adapters};
use crate::host::{
    RuntimeGuard, install_latest, link_project, reconcile_installed_gateway,
    reconciliation_phase_events,
};
use anyhow::{Context, Result, bail, ensure};
use camino::Utf8Path;
use platform::clock::{self, real};
use resources::testing::real_artifact_home;
use state::{Database, PortAssignment, PortOwner, PvPaths};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const ODD_FOLDER: &str = "a {env.HOME} {$HOME} 100% \"é\" ";
/// Prints what PHP sees of the header the Gateway adds for the worker, which should be nothing.
const LEAKED_HEADER: &str = "$_SERVER['HTTP_X_PV_ROOT'] ?? ''";
/// Prints how PHP believes the visitor connected, which should be https on the standard port.
const VISITOR_CONNECTION: &str =
    "implode(' ', [$_SERVER['REQUEST_SCHEME'], $_SERVER['HTTPS'], $_SERVER['SERVER_PORT']])";

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_artifact_gateway_e2e_serves_tiny_php_project() -> Result<()> {
    let Some((tempdir, paths, commands)) = real_artifact_home()? else {
        return Ok(());
    };
    let mut runtimes = RuntimeGuard::new(&paths)?;
    install_latest(&commands, "caddy")?;
    let php_install = crate::install_php_pair(&commands)?.php;
    pv_fake::seed_local_ca(&paths)?;

    // `pv link` saves resolved folders, and OPcache lists files by their resolved path.
    let projects = state::fs::canonicalize(tempdir.path())?;
    // Says which Projects' pages are cached in this Project's worker.
    state::fs::write_sensitive_file(
        &projects.join("parent/public/cached.php"),
        &format!(
            "<?php foreach (['parent', '{ODD_FOLDER}'] as $name) \
             echo (int) opcache_is_script_cached(dirname(__DIR__, 2).\"/$name/public/index.php\");"
        ),
    )?;

    // The extension gives the admin Project its own worker, so only the Gateway can pick it. Caddy
    // would expand the placeholders in the other folder name.
    for (name, hostname, config) in [
        ("parent", "laravel.test", "root: public\n"),
        (ODD_FOLDER, "odd.laravel.test", "root: public\n"),
        (
            "admin",
            "admin.laravel.test",
            "root: public\nphp:\n  extensions: [apcu]\n",
        ),
    ] {
        let root = projects.join(name);
        let page = root.join("public/index.php");
        state::fs::write_sensitive_file(
            &page,
            &format!("<?php echo '{name}', {LEAKED_HEADER}, ' ', {VISITOR_CONNECTION};"),
        )?;
        // PHP doesn't cache a file that changed in the last seconds.
        state::fs::open_private_append_file(&page)?
            .set_modified(clock::system_time() - Duration::from_secs(60))?;
        link_project(&paths, &root, hostname, config)?;
    }

    let php_track = php_install.track().as_str();
    let worker_runtime_keys = [
        php_track.to_owned(),
        state::php_runtime_key(php_track, &["apcu".to_owned()])?,
    ];
    let gateway_listeners = crate::host::test_gateway_listeners()?;
    let request = async {
        verify_worker_routing(&paths, &gateway_listeners, &worker_runtime_keys[1]).await?;
        verify_worker_forgets_unlinked_project(&paths, &gateway_listeners).await
    }
    .await;
    let cleanup = runtimes.cleanup().await;
    pv_fake::propagate_after_cleanup(
        request.with_context(|| real_artifact_diagnostics(&paths, &worker_runtime_keys)),
        cleanup.context("gateway runtime cleanup failed"),
    )
}

#[tokio::test]
#[ignore = "requires PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn real_artifact_gateway_e2e_proxies_local_project() -> Result<()> {
    let Some((tempdir, paths, commands)) = real_artifact_home()? else {
        return Ok(());
    };
    pv_fake::install_monitor(&paths)?;
    install_latest(&commands, "caddy")?;
    pv_fake::seed_local_ca(&paths)?;

    let upstream_port = pv_fake::port()?;
    let hostname = "api.laravel.test";
    let project = link_project(
        &paths,
        &tempdir.path().join("api"),
        hostname,
        &format!("proxy: {upstream_port}\n"),
    )?;
    let scope = format!("project:{}", project.id);

    let host = crate::host::test_host()?;
    let (_, https_port) = host.gateway_listeners.ports();
    let daemon = start_without_adapters(&paths, host).await?;
    let request = async {
        reconcile(&paths, "system").await?;
        let unavailable = request_gateway_https_with_curl(
            &paths,
            https_port,
            hostname,
            &["--no-fail", "--write-out", "\n%{http_code}"],
        )?;
        ensure!(
            unavailable
                == format!(
                    "PV could not reach http://127.0.0.1:{upstream_port}. Start your app and check that it listens on this address.\n502"
                ),
            "an offline upstream returned {unavailable:?}"
        );

        // A config load for another Project leaves an open WebSocket alone.
        let upstream = TcpListener::bind(("127.0.0.1", upstream_port)).await?;
        let request_paths = paths.clone();
        let websocket = tokio::task::spawn_blocking(move || {
            let upgrade = [
                "--http1.1",
                "--header",
                "Connection: Upgrade",
                "--header",
                "Upgrade: websocket",
            ];
            request_gateway_https_with_curl(&request_paths, https_port, hostname, &upgrade)
        });
        let (stream, _) = real::timeout(Duration::from_secs(30), upstream.accept())
            .await
            .context("the Gateway did not forward the WebSocket to the upstream")??;
        let mut stream = BufReader::new(stream);
        read_request_headers(&mut stream).await?;
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
            .await?;
        link_project(
            &paths,
            &tempdir.path().join("other"),
            "other.test",
            &format!("proxy: {}\n", pv_fake::port()?),
        )?;
        reconcile(&paths, "system").await?;
        stream.write_all(b"still open").await?;
        drop(stream);
        let received = websocket.await??;
        ensure!(
            received == "still open",
            "the WebSocket received {received:?} after another Project was linked"
        );

        state::fs::write_sensitive_file(&project.config_path, "proxy: 0\n")?;
        ensure!(
            reconcile(&paths, &scope).await.is_err(),
            "an invalid proxy port was applied"
        );

        let request_paths = paths.clone();
        let request = tokio::task::spawn_blocking(move || {
            request_gateway_https_with_curl(&request_paths, https_port, hostname, &[])
        });
        let echo = async {
            real::timeout(Duration::from_secs(30), echo_proxy_request(upstream))
                .await
                .context("the Gateway did not forward the request to the upstream")?
        };
        let ((), response) = tokio::try_join!(echo, async { request.await? })?;
        let authority = format!("{hostname}:{https_port}");
        ensure!(
            response == format!("{authority}|{authority}|https|127.0.0.1"),
            "the upstream received {response:?}"
        );
        let database = Database::open(&paths)?;
        let tracks = database.managed_resource_tracks()?;
        let ports = database.assigned_ports()?;
        ensure!(tracks.iter().all(|track| track.resource_name == "caddy"));
        ensure!(
            ports
                .iter()
                .all(|port| !matches!(port.owner, PortOwner::PhpWorker { .. }))
        );
        drop(database);

        state::fs::write_sensitive_file(
            &project.config_path,
            &format!("serve: false\nproxy: {upstream_port}\n"),
        )?;
        let stopped = reconcile(&paths, &scope).await?;
        let removed = request_gateway_https_with_curl(&paths, https_port, hostname, &["--no-fail"]);
        ensure!(
            removed.is_err(),
            "{hostname} still answered after serving was disabled: {removed:?}"
        );
        ensure!(
            !paths
                .gateway_projects_config_dir()
                .join(format!("{}.Caddyfile", project.id))
                .exists()
        );
        let targeted_gateway = reconciliation_phase_events(&paths, &stopped.id)?
            .iter()
            .any(|record| record["phase"] == "gateway" && record["subject"] == "target_project");
        ensure!(
            targeted_gateway,
            "proxy removal should reconcile only the target Project"
        );
        Ok(())
    };
    shutdown_after(daemon, &paths, request)
        .await
        .with_context(|| real_artifact_diagnostics(&paths, &[]))
}

async fn reconcile(paths: &PvPaths, scope: &str) -> Result<daemon::CompletedJob> {
    Ok(daemon::run_job(paths, "reconcile", scope, &mut ()).await?)
}

async fn read_request_headers(
    stream: &mut BufReader<TcpStream>,
) -> Result<BTreeMap<String, String>> {
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await? == 0 || line == "\r\n" {
            return Ok(headers);
        }
        if let Some((name, value)) = line.trim_end().split_once(':') {
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
    }
}

async fn echo_proxy_request(upstream: TcpListener) -> Result<()> {
    let (stream, _) = upstream.accept().await?;
    let mut stream = BufReader::new(stream);
    let headers = read_request_headers(&mut stream).await?;
    let body = [
        "host",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-forwarded-for",
    ]
    .map(|name| headers.get(name).map_or("", String::as_str))
    .join("|");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.get_mut().write_all(response.as_bytes()).await?;
    Ok(())
}

async fn verify_worker_routing(
    paths: &PvPaths,
    gateway_listeners: &daemon::GatewayListenerHolder,
    admin_runtime_key: &str,
) -> Result<()> {
    reconcile_installed_gateway(paths, gateway_listeners).await?;
    let (_, https_port) = gateway_listeners.source().ports();
    ensure!(
        paths.worker_runtime_metadata(admin_runtime_key).exists(),
        "admin.laravel.test is not on its own `{admin_runtime_key}` worker"
    );

    let retry = ["--retry", "10", "--retry-delay", "1", "--retry-all-errors"];
    // A visitor can't choose the document root, even by naming the header as one for the proxy.
    let forged = [
        "--header",
        "X-Pv-Root: /",
        "--header",
        "Connection: X-Pv-Root",
    ];
    for (hostname, project) in [
        ("tenant.laravel.test", "parent"),
        ("admin.laravel.test", "admin"),
        ("odd.laravel.test", ODD_FOLDER),
    ] {
        for arguments in [&retry[..], &forged[..]] {
            let response = request_gateway_https_with_curl(paths, https_port, hostname, arguments)?;
            ensure!(
                response == format!("{project} https on 443"),
                "{hostname} returned {response:?}"
            );
        }
    }

    // Other programs can reach the worker's port. A website whose domain points at this computer can
    // send any header but a Project's `Host`.
    let database = Database::open(paths)?;
    let port = PortAssignment::worker_port(&database.assigned_ports()?, admin_runtime_key)
        .context("missing worker port assignment")?;
    let projects = database.projects()?;
    let root = |hostname| {
        projects
            .iter()
            .find(|project| project.primary_hostname.as_deref() == Some(hostname))
            .map(|project| project.path.join("public"))
            .context("missing linked Project")
    };
    let (served, foreign) = (root("admin.laravel.test")?, root("laravel.test")?);
    for (host, root, expected) in [
        (
            "admin.laravel.test",
            served.as_str(),
            "admin https on 443200",
        ),
        ("evil.example", served.as_str(), "404"),
        ("127.0.0.1", served.as_str(), "404"),
        ("admin.laravel.test", foreign.as_str(), "404"),
        // Without its slash, the worker would look in its own working directory.
        ("admin.laravel.test", &served.as_str()[1..], "404"),
        ("admin.laravel.test", "", "404"),
    ] {
        let output = Command::new("/usr/bin/curl")
            .args(["--silent", "--max-time", "30"])
            .args(["--write-out", "%{http_code}"])
            .args(["--header", &format!("Host: {host}")])
            .args(["--header", &format!("X-Pv-Root: {root}")])
            .arg(format!("http://127.0.0.1:{port}/index.php"))
            .output()?;
        ensure!(
            output.stdout == expected.as_bytes(),
            "{host} got {output:?} for {root:?}"
        );
    }

    Ok(())
}

/// PHP can only empty a full OPcache if the files of departed Projects count as outdated.
async fn verify_worker_forgets_unlinked_project(
    paths: &PvPaths,
    gateway_listeners: &daemon::GatewayListenerHolder,
) -> Result<()> {
    let (_, https_port) = gateway_listeners.source().ports();
    let cached = || {
        let page = ["--request-target", "/cached.php"];
        request_gateway_https_with_curl(paths, https_port, "laravel.test", &page)
    };
    let before = cached()?;
    ensure!(before == "11", "both Projects should be cached: {before:?}");

    let mut database = Database::open(paths)?;
    let odd = database
        .projects()?
        .into_iter()
        .find(|project| project.primary_hostname.as_deref() == Some("odd.laravel.test"))
        .context("missing linked Project")?;
    database.unlink_project(&odd.id)?;
    drop(database);
    reconcile_installed_gateway(paths, gateway_listeners).await?;
    let after = cached()?;
    ensure!(
        after == "10",
        "only the unlinked Project should be outdated: {after:?}"
    );

    Ok(())
}

fn real_artifact_diagnostics(paths: &PvPaths, worker_runtime_keys: &[String]) -> String {
    let mut diagnostics = format!("PV real-artifact diagnostics root: {}\n", paths.root());
    let worker_paths = worker_runtime_keys.iter().flat_map(|runtime_key| {
        [
            paths.worker_root_config(runtime_key),
            paths.worker_log(runtime_key),
            paths.worker_runtime_metadata(runtime_key),
        ]
    });
    for path in [
        paths.gateway_root_config(),
        paths.gateway_log(),
        paths.gateway_access_log(),
        paths.gateway_error_log(),
        paths.gateway_supervisor_log(),
        paths.gateway_runtime_metadata(),
    ]
    .into_iter()
    .chain(worker_paths)
    {
        append_optional_file(&mut diagnostics, &path);
    }

    diagnostics
}

fn append_optional_file(diagnostics: &mut String, path: &Utf8Path) {
    match state::fs::read_to_string(path) {
        Ok(content) => diagnostics.push_str(&format!("--- {path} ---\n{content}\n")),
        Err(error) => diagnostics.push_str(&format!("--- {path} unavailable: {error} ---\n")),
    }
}

fn request_gateway_https_with_curl(
    paths: &PvPaths,
    https_port: u16,
    hostname: &str,
    extra_arguments: &[&str],
) -> Result<String> {
    let ca_certificate = paths.ca_certificate().to_string();
    let resolve = format!("{hostname}:{https_port}:127.0.0.1");
    let url = format!("https://{hostname}:{https_port}/");
    let output = Command::new("/usr/bin/curl")
        .args([
            "--silent",
            "--show-error",
            "--fail",
            "--connect-timeout",
            "5",
            "--max-time",
            "30",
            "--cacert",
            &ca_certificate,
            "--resolve",
            &resolve,
        ])
        .args(extra_arguments)
        .arg(url)
        .output()?;

    if !output.status.success() {
        bail!(
            "curl failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}
