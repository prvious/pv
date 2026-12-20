#[cfg(target_os = "linux")]
use clap::{Parser, Subcommand};
#[cfg(target_os = "linux")]
use platform::run_privileged_helper_lifecycle;
#[cfg(unix)]
use platform::serve_privileged_helper;
#[cfg(target_os = "linux")]
use platform::{start_resolver_link, stop_resolver_link};
#[cfg(target_os = "linux")]
use std::io;

#[cfg(target_os = "linux")]
#[derive(Parser)]
struct Arguments {
    #[command(subcommand)]
    command: Option<Command>,
}

#[cfg(target_os = "linux")]
#[derive(Subcommand)]
enum Command {
    #[command(hide = true)]
    DnsLink {
        #[command(subcommand)]
        action: DnsLinkCommand,
    },
    #[command(hide = true)]
    HelperLifecycle {
        #[arg(long)]
        owner_uid: u32,
    },
}

#[cfg(target_os = "linux")]
#[derive(Subcommand)]
enum DnsLinkCommand {
    Up {
        #[arg(long, value_parser = clap::value_parser!(u16).range(1024..))]
        port: u16,
    },
    Down,
}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    serve_privileged_helper()?;

    Ok(())
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    match Arguments::parse().command {
        Some(Command::DnsLink { action }) => match action {
            DnsLinkCommand::Up { port } => start_resolver_link(port)?,
            DnsLinkCommand::Down => stop_resolver_link()?,
        },
        Some(Command::HelperLifecycle { owner_uid }) => {
            let outcome = run_privileged_helper_lifecycle(owner_uid)?;
            serde_json::to_writer(io::stdout().lock(), &outcome)?;
        }
        None => serve_privileged_helper()?,
    }
    Ok(())
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let owner = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("missing PV helper owner SID"))?;
    if owner == "--release-metadata" {
        use std::io::Write;
        anyhow::ensure!(
            platform::PRIVILEGED_HELPER_VERSION == env!("CARGO_PKG_VERSION"),
            "inconsistent helper versions"
        );
        writeln!(
            std::io::stdout(),
            "{} {}",
            platform::PRIVILEGED_HELPER_VERSION,
            platform::HELPER_PROTOCOL_VERSION
        )?;
        return Ok(());
    }
    platform::windows::helper::serve(owner)?;
    Ok(())
}
