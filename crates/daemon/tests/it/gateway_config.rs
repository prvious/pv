use anyhow::{Context, Result};
use camino::Utf8Path;
use daemon::DaemonError;
use daemon::gateway_config::{
    GatewayUpstream, render_gateway_config, render_gateway_project_config, render_php_worker_config,
};
use insta::assert_snapshot;
use state::PvPaths;

fn gateway(paths: &PvPaths) -> daemon::Result<String> {
    render_gateway_config(
        paths,
        &paths.certificates().join("caddy"),
        Some(&paths.gateway_projects_config_dir()),
    )
}

fn worker(paths: &PvPaths) -> daemon::Result<String> {
    render_php_worker_config(paths, "8.4", 45001)
}

#[test]
fn config_renderers_quote_path_tokens_with_spaces() -> Result<()> {
    let paths = PvPaths::for_home("/Users/Alice Smith");
    let gateway = gateway(&paths)?;
    let worker = worker(&paths)?;
    let threads = (std::thread::available_parallelism()?.get() * 2).min(128);
    let worker = worker.replace(
        &format!("num_threads {threads}\n"),
        "num_threads <two per core>\n",
    );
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
    let root = Utf8Path::new("/Users/alice/Code/acme/public");
    let render = |upstream| render_gateway_project_config(&paths, "acme.test", root, upstream);
    assert_snapshot!(render(GatewayUpstream::Php(45001))?);
    assert_snapshot!(
        "gateway_proxy_project_caddyfile",
        render(GatewayUpstream::Proxy(3000))?
    );

    Ok(())
}

/// Caddy would expand `{...}` and drop a trailing space. The real-artifact test serves such folders.
#[test]
fn gateway_project_config_escapes_the_document_root() -> Result<()> {
    let paths = PvPaths::for_home("/Users/alice");
    let render = |root: &str| -> Result<String> {
        let config = render_gateway_project_config(
            &paths,
            "acme.test",
            Utf8Path::new(root),
            GatewayUpstream::Php(45001),
        )?;
        let line = config.lines().find(|line| line.contains("X-Pv-Root"));
        Ok(line.context("missing document root")?.trim().to_owned())
    };
    assert_snapshot!(render("/a b/quo\"te/100%/{env.HOME}/{$HOME}/end ")?);

    Ok(())
}
