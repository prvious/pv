use std::io;

use camino::Utf8Path;
use platform::{ResolverConfig, ResolverFileState};
use state::Database;
#[cfg(unix)]
use state::{PortOwner, PortRequest};
#[cfg(windows)]
use std::net::{Ipv4Addr, ToSocketAddrs};
#[cfg(windows)]
use std::time::{SystemTime, UNIX_EPOCH};

use super::pv_paths;
use crate::error::{ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark, Output};

pub(crate) fn status(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let dns_port = assigned_dns_port(Database::open_read_only(&paths)?.as_ref())?;
    let system_state = context
        .environment
        .inspect_system_resolver(dns_port.map(ResolverConfig::new).as_ref());
    let output = &mut context.out;

    output.heading("dns:status", Some("DNS resolver status"))?;
    match dns_port {
        Some(port) => output.status(Mark::Success, format!("DNS port: {port}"))?,
        None => {
            output.status(Mark::Idle, "DNS port: not assigned")?;
            output.detail("Run `pv setup`.")?;
        }
    }
    write_resolver_state(output, "System resolver config", &system_state)?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn configure(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let resolver = context
        .environment
        .inspect_system_resolver(Some(&ResolverConfig::new(53)));
    if !matches!(resolver, ResolverFileState::Current { .. }) {
        write_resolver_state(&mut context.out, "Windows DNS policy", &resolver)?;
        context
            .out
            .failure("Check Group Policy and VPN rules for .test, then run pv setup again.")?;
        return Err(ExecuteError::Reported);
    }
    // Go through the system resolver, with a fresh name to bypass cached answers.
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = format!("pv-{nonce}.test.");
    let resolved = (name.as_str(), 80)
        .to_socket_addrs()
        .is_ok_and(|addresses| {
            let mut addresses = addresses.peekable();
            addresses.peek().is_some()
                && addresses.all(|address| address.ip() == Ipv4Addr::LOCALHOST)
        });
    if !resolved {
        context.out.failure("Windows did not resolve a fresh .test name to 127.0.0.1. Check VPN and DNS policies, then run pv setup again.")?;
        return Err(ExecuteError::Reported);
    }
    context.out.success("Windows resolves .test through PV")?;
    Ok(())
}

/// Assigns PV's DNS port when `pv.db` has none, then points the system's `.test` lookups at it.
#[cfg(unix)]
pub(crate) fn configure(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let environment = context.environment;
    let paths = pv_paths(environment)?;
    let mut database = Database::open(&paths)?;
    let assigned = database.dns_port()?;
    let dns_port = match assigned {
        Some(port) => port,
        None => {
            database
                .assign_port(PortRequest::pv_dns(), daemon::dns_port_available)?
                .port
        }
    };
    let system_state = environment.inspect_system_resolver(Some(&ResolverConfig::new(dns_port)));
    let output = &mut context.out;

    match system_state {
        ResolverFileState::Current { path, port } => {
            output.note(
                Line::from(format!(
                    "System resolver config already matches PV on port {port}: "
                ))
                .value(path.as_str()),
            )?;
        }
        ResolverFileState::Missing { path } | ResolverFileState::Stale { path, .. } => {
            if let Err(error) = environment.apply_system_resolver(dns_port) {
                release_new_dns_port(&mut database, assigned)?;

                return Err(error.into());
            }
            if output.surface.decorated {
                output.success(".test domain routing configured")?;
                output.detail(Line::default().value(path.as_str()))?;
            } else {
                output.success(Line::field("Installed system resolver config: ", &path))?;
            }
            output.detail(Line::field("DNS resolver port: ", dns_port))?;
        }
        ResolverFileState::Conflict { path } => {
            release_new_dns_port(&mut database, assigned)?;
            write_resolver_conflict(output, &path)?;

            return Err(ExecuteError::Reported);
        }
        ResolverFileState::Unreadable { path, message } => {
            release_new_dns_port(&mut database, assigned)?;
            super::write_left_in_place(
                output,
                "System resolver config could not be inspected: ",
                &path,
                Some(&message),
            )?;

            return Err(ExecuteError::Reported);
        }
    }

    Ok(())
}

/// Removes PV's `.test` resolver configuration. The DNS port stays in `pv.db` until uninstall
/// deletes PV's state.
pub(crate) fn remove(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let output = &mut context.out;

    match context.environment.inspect_system_resolver(None) {
        ResolverFileState::Missing { path } => {
            output.note(Line::field(
                "System resolver config already absent: ",
                &path,
            ))?;

            Ok(())
        }
        ResolverFileState::Unreadable { path, message } if !cfg!(target_os = "linux") => {
            super::write_left_in_place(
                output,
                "System resolver config could not be inspected: ",
                &path,
                Some(&message),
            )?;

            Err(ExecuteError::Reported)
        }
        ResolverFileState::Conflict { path } if !cfg!(target_os = "linux") => {
            write_resolver_conflict(output, &path)?;

            Err(ExecuteError::Reported)
        }
        ResolverFileState::Current { path, .. }
        | ResolverFileState::Stale { path, .. }
        | ResolverFileState::Conflict { path }
        | ResolverFileState::Unreadable { path, .. } => {
            context.environment.remove_system_resolver()?;
            if output.surface.decorated {
                output.success(".test domain routing removed")?;
                output.detail(Line::default().value(path.as_str()))?;
            } else {
                output.success(Line::field(
                    "Removed PV-owned system resolver config: ",
                    &path,
                ))?;
            }

            Ok(())
        }
    }
}

/// Releases a DNS port this run assigned, so a failed setup leaves `pv.db` as it found it.
#[cfg(unix)]
fn release_new_dns_port(database: &mut Database, assigned: Option<u16>) -> ExecuteResult<()> {
    if assigned.is_none() {
        database.release_port(PortOwner::Dns)?;
    }

    Ok(())
}

fn write_resolver_conflict(output: &mut Output<'_>, path: &Utf8Path) -> io::Result<()> {
    super::write_left_in_place(
        output,
        "System resolver config is not PV-owned: ",
        path,
        None,
    )
}

fn write_resolver_state(
    output: &mut Output<'_>,
    label: &str,
    state: &ResolverFileState,
) -> io::Result<()> {
    let (mark, status, path) = match state {
        ResolverFileState::Missing { path } => (Mark::Idle, "missing", path),
        ResolverFileState::Current { path, .. } => (Mark::Success, "current", path),
        ResolverFileState::Stale { path, .. } => (Mark::Warning, "stale", path),
        ResolverFileState::Conflict { path } => (
            Mark::Failure,
            if cfg!(target_os = "linux") {
                "conflict"
            } else {
                "not PV-owned"
            },
            path,
        ),
        ResolverFileState::Unreadable { path, .. } => (Mark::Failure, "unreadable", path),
    };
    output.status(mark, format!("{label}: {status}"))?;
    output.detail(Line::field("path: ", path))?;
    match state {
        ResolverFileState::Current { port, .. } => output.detail(Line::field("port: ", port)),
        ResolverFileState::Stale {
            expected_port,
            actual_port,
            ..
        } => {
            let expected =
                expected_port.map_or_else(|| "unknown".to_string(), |port| port.to_string());
            let actual =
                actual_port.map_or_else(|| "unparseable".to_string(), |port| port.to_string());
            output.detail(Line::field("expected port: ", &expected))?;
            output.detail(Line::field("actual port: ", &actual))
        }
        ResolverFileState::Unreadable { message, .. } => output.detail(message),
        ResolverFileState::Missing { .. } | ResolverFileState::Conflict { .. } => Ok(()),
    }
}

/// The DNS port PV's resolver listens on, from `pv.db`.
#[cfg(unix)]
pub(super) fn assigned_dns_port(database: Option<&Database>) -> state::Result<Option<u16>> {
    database.map_or(Ok(None), Database::dns_port)
}

#[cfg(windows)]
pub(super) fn assigned_dns_port(_database: Option<&Database>) -> ExecuteResult<Option<u16>> {
    Ok(platform::windows::resolver::address()?.map(|address| address.port()))
}
