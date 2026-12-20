//! Only the disposable hosted-runner job may exercise the actual Windows account.
use std::env;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use platform::clock::real;
use platform::windows::powershell;
use platform::{KeychainTrustResult, PlatformError};
use state::{PvPaths, fs};

use super::link;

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
    let project = tempdir()?;
    let archives = env::var_os("PV_WINDOWS_ARCHIVES");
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
        if let Some(directory) = &archives {
            link::install_resources(
                &paths,
                Utf8Path::from_os_str(directory).context("invalid archive path")?,
            )?;
        }
        let public = paths.config().join("php/public.pem");
        fs::write_sensitive_file(&public, "public roots")?;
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
        ensure!(fs::read_to_string(&defaults)? == fs::read_to_string(&public)?);
        // Bypass the CLI's preflight to exercise the service itself. A
        // machine policy change can race with an earlier trust inspection.
        let disallow = |add: bool| -> Result<()> {
            let status = Command::new(powershell()?)
                .env("PV_CERT", paths.ca_certificate())
                .env("PV_DENY", if add { "add" } else { "remove" })
                .args(["-NoProfile", "-NonInteractive", "-Command", r#"
                    $ErrorActionPreference = 'Stop'
                    $cert = [Security.Cryptography.X509Certificates.X509Certificate2]::new($env:PV_CERT)
                    $store = [Security.Cryptography.X509Certificates.X509Store]::new('Disallowed', 'LocalMachine')
                    $store.Open('ReadWrite, OpenExistingOnly')
                    try {
                        if ($env:PV_DENY -eq 'add') { $store.Add($cert) }
                        else { $store.Remove($cert) }
                    } finally { $store.Close() }
                "#])
                .status()?;
            ensure!(status.success(), "cannot change test certificate policy");
            Ok(())
        };
        disallow(true)?;
        let refused = platform::trust_system_ca(&paths.ca_certificate());
        let entries = platform::trusted_ca_certificates();
        disallow(false)?;
        ensure!(
            matches!(refused, Err(PlatformError::PrivilegedHelperRejected { .. })),
            "{refused:?}"
        );
        let entries = entries?;
        ensure!(entries.len() == 1 && entries[0].trust == KeychainTrustResult::Deny);
        // Leave a trusted CA for uninstall to remove.
        run(&app, &["ca:trust"])?;
        if archives.is_some() {
            fs::write_sensitive_file(&project.path().join("pv.yml"), "php:\n  version: \"8.5\"\n")?;
            fs::write_sensitive_file(
                &project.path().join("public/index.php"),
                "<?php echo PHP_VERSION, ' ', PHP_SAPI;",
            )?;
            daemon::block_on(async {
                real::timeout(
                    Duration::from_secs(120),
                    link::check_project(&paths, project.path(), "acme.test", "8.5.7", None),
                )
                .await
                .context("host Project timed out")?
            })?;
        }
        Ok::<_, anyhow::Error>(())
    })();
    let cleanup = run(&app, &["uninstall", "--prune", "--force"]);
    result?;
    cleanup?;
    ensure!(!fs::path_entry_exists(paths.root())?);
    ensure!(platform::trusted_ca_certificates()?.is_empty());
    Ok(())
}
