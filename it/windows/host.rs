//! Only the disposable hosted-runner job may exercise the actual Windows account.
use std::env;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use camino::Utf8Path;
use state::{PvPaths, fs};

fn run(executable: &Utf8Path, args: &[&str]) -> Result<()> {
    let status = Command::new(executable).args(args).status()?;
    ensure!(
        status.success(),
        "{executable} {args:?} exited with {status}"
    );
    Ok(())
}

#[test]
#[ignore = "changes trust, DNS and services on a clean GitHub-hosted Windows runner"]
#[expect(
    clippy::disallowed_methods,
    reason = "requires explicit hosted runner opt-in"
)]
fn machine_lifecycle() -> Result<()> {
    ensure!(env::var("RUNNER_ENVIRONMENT")? == "github-hosted");
    ensure!(env::var("GITHUB_ACTIONS")? == "true");
    let extracted = env::var("PV_CLEAN_RUNNER_BUNDLE")?;
    let paths = PvPaths::default_home()?;
    ensure!(!fs::path_entry_exists(paths.root())?);
    ensure!(platform::trusted_ca_certificates()?.is_empty());
    let bundle = Utf8Path::new(&extracted);
    let metadata: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&bundle.join("pv-helper.json"))?)?;
    let digest = metadata["helper"]["sha256"]
        .as_str()
        .context("missing helper digest")?;
    let app = paths.active_pv_binary();
    run(
        &bundle.join("pv.exe"),
        &["setup", "--no-setup", "--non-interactive"],
    )?;
    let result = (|| {
        // Exercise the same installer as setup independently of the public
        // resource manifest, which cannot supply all Windows tracks yet.
        platform::install_privileged_helper(
            &paths.app_release_helper(env!("CARGO_PKG_VERSION")),
            &paths.config().join("helper"),
            digest,
            platform::PRIVILEGED_HELPER_VERSION,
            platform::HELPER_PROTOCOL_VERSION,
        )?;
        fs::write_sensitive_file(&paths.config().join("php/public.pem"), "public roots")?;
        let defaults = resources::windows_php::ca_bundle(&paths);
        run(&app, &["ca:trust"])?;
        let root = fs::read_to_string(&paths.ca_certificate())?;
        let normalize = |value: &str| value.split_whitespace().collect::<String>();
        ensure!(normalize(&fs::read_to_string(&defaults)?).contains(&normalize(&root)));
        ensure!(platform::trusted_ca_certificates()?.len() == 1);
        for operation in ["daemon:enable", "daemon:restart"] {
            run(&app, &[operation])?;
            let host = format!("pv-{}-{operation}.test.", std::process::id()).replace(':', "-");
            let addresses: Vec<_> = (host.as_str(), 80).to_socket_addrs()?.collect();
            ensure!(
                !addresses.is_empty() && addresses.iter().all(|a| a.ip() == Ipv4Addr::LOCALHOST),
                "{host} resolved to {addresses:?}"
            );
        }
        run(&app, &["ca:untrust"])?;
        ensure!(platform::trusted_ca_certificates()?.is_empty());
        ensure!(fs::read_to_string(&defaults)? == "public roots");
        // Leave a trusted CA for uninstall to remove.
        run(&app, &["ca:trust"])?;
        Ok::<_, anyhow::Error>(())
    })();
    let cleanup = run(&app, &["uninstall", "--prune", "--force"]);
    result?;
    cleanup?;
    ensure!(!fs::path_entry_exists(paths.root())?);
    ensure!(platform::trusted_ca_certificates()?.is_empty());
    Ok(())
}
