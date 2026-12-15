use anyhow::Result;
use camino::Utf8Path;
use daemon::DaemonError;
use daemon::gateway_config::{
    GatewayUpstream, render_gateway_config, render_gateway_project_config,
    render_php_worker_config, render_php_worker_project_config,
};
use insta::assert_snapshot;
use state::PvPaths;

fn gateway(paths: &PvPaths) -> Result<String, DaemonError> {
    render_gateway_config(
        paths,
        &paths.certificates().join("caddy"),
        Some(&paths.gateway_projects_config_dir()),
    )
}

fn worker(paths: &PvPaths) -> Result<String, DaemonError> {
    render_php_worker_config(
        &paths.worker_admin_socket("8.4"),
        45001,
        Some(&paths.worker_projects_config_dir("8.4")),
    )
}

#[test]
fn gateway_config_renderer_outputs_gateway_caddyfile() -> Result<()> {
    let rendered = gateway(&PvPaths::for_home("/Users/alice"))?;
    assert_snapshot!(rendered);
    Ok(())
}

#[test]
fn worker_config_renderer_outputs_track_caddyfile() -> Result<()> {
    let rendered = worker(&PvPaths::for_home("/Users/alice"))?;
    assert_snapshot!(rendered);
    Ok(())
}

#[test]
fn config_renderers_quote_path_tokens_with_spaces() -> Result<()> {
    let paths = PvPaths::for_home("/Users/Alice Smith");
    let gateway = gateway(&paths)?;
    let worker = worker(&paths)?;
    assert_snapshot!(format!("Gateway:\n{gateway}\nWorker:\n{worker}"));

    Ok(())
}

#[test]
fn config_renderers_reject_control_characters_in_path_tokens() {
    let result = gateway(&PvPaths::for_home("/Users/ali\nce"));
    assert!(matches!(
        result,
        Err(DaemonError::UnexpectedProtocolResponse { reason })
            if reason.contains("control character")
    ));
}

#[test]
fn gateway_project_config_renderer_outputs_project_caddyfile() -> Result<()> {
    let paths = PvPaths::for_home("/Users/alice");
    let render = |upstream| render_gateway_project_config(&paths, "acme.test", upstream);
    assert_snapshot!(render(GatewayUpstream::Php(45001))?);
    assert_snapshot!(
        "gateway_proxy_project_caddyfile",
        render(GatewayUpstream::Proxy(3000))?
    );

    Ok(())
}

#[test]
fn worker_project_config_renderer_outputs_project_caddyfile() -> Result<()> {
    let root = Utf8Path::new("/Users/alice/Code/acme/public");
    assert_snapshot!(render_php_worker_project_config("acme.test", root, 45001)?);
    Ok(())
}
