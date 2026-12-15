use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

use daemon::DaemonError;
use resources::{ManagedResourceUninstallOptions, ResourceName, TrackName, TrackSelector};
use serde::Serialize;
use state::{Database, PortAssignment, PortOwner, RuntimeObservedStatus, RuntimeSubject};

use super::{daemon_is_unavailable, pv_paths, resource_commands, with_resource_http_client};
use crate::args::{ListArgs, ServiceAction};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Mark, Streams, Table};
use crate::progress::DownloadProgressRenderer;
use crate::prompt;

pub(super) struct Service {
    resource_name: &'static str,
    display_name: &'static str,
    adapter: fn(resources::TargetPlatform) -> resources::Result<resources::RuntimeArtifactAdapter>,
}

pub(super) const MAILPIT: Service = Service {
    resource_name: "mailpit",
    display_name: "Mailpit",
    adapter: |_| resources::mailpit_adapter(),
};

pub(super) const MYSQL: Service = Service {
    resource_name: "mysql",
    display_name: "MySQL",
    adapter: |_| resources::mysql_adapter(),
};

pub(super) const POSTGRES: Service = Service {
    resource_name: "postgres",
    display_name: "Postgres",
    adapter: resources::postgres_adapter,
};

pub(super) const REDIS: Service = Service {
    resource_name: "redis",
    display_name: "Redis",
    adapter: |_| resources::redis_adapter(),
};

pub(super) const RUSTFS: Service = Service {
    resource_name: "rustfs",
    display_name: "RustFS",
    adapter: |_| resources::rustfs_adapter(),
};

impl Service {
    pub(super) fn run(
        self,
        action: ServiceAction,
        environment: &impl Environment,
        streams: &mut Streams<'_>,
    ) -> Result<ExitCode, ExecuteError> {
        match action {
            ServiceAction::Install(track) => self.install(track.as_deref(), environment, streams),
            ServiceAction::Update => self.update(environment, streams),
            ServiceAction::Restart(track) => restart(
                self.resource_name,
                self.display_name,
                track,
                environment,
                streams,
            ),
            ServiceAction::Uninstall {
                track,
                prune,
                force,
            } => self.uninstall(&track, prune, force, environment, streams),
            ServiceAction::List(args) => self.list(args, environment, streams),
        }
    }

    fn install(
        self,
        track: Option<&str>,
        environment: &impl Environment,
        streams: &mut Streams<'_>,
    ) -> Result<ExitCode, ExecuteError> {
        let paths = pv_paths(environment)?;
        let selector = match track {
            Some(track) => TrackSelector::parse(track)?,
            None => TrackSelector::Latest,
        };
        let adapter = (self.adapter)(environment.resolve_target_platform()?)?;
        let commands = resource_commands(&paths, environment)?;
        let jobs_lock = super::acquire_jobs_lock(&paths)?;
        let progress = DownloadProgressRenderer::with_output(&mut streams.err);
        let installed = with_resource_http_client(environment, |client| {
            commands.install_with_progress(&adapter, selector, client, &progress)
        })?;
        drop(progress);
        drop(jobs_lock);
        let output = &mut streams.out;

        super::write_revoked_latest_warning(&installed, &mut streams.err);
        let mut summary = Line::field(
            &format!("Installed {} track ", self.display_name),
            installed.track(),
        );
        if !output.surface().decorated() {
            summary = summary
                .text(" (")
                .value(installed.artifact_version().as_str())
                .text(")");
        }
        output.success(summary)?;
        if output.surface().decorated() {
            output.detail(Line::from("·  ").value(installed.artifact_version().as_str()))?;
        }
        super::request_system_reconciliation(&paths, streams)?;

        Ok(ExitCode::SUCCESS)
    }

    fn update(
        self,
        environment: &impl Environment,
        streams: &mut Streams<'_>,
    ) -> Result<ExitCode, ExecuteError> {
        let paths = pv_paths(environment)?;
        let adapter = (self.adapter)(environment.resolve_target_platform()?)?;
        let commands = resource_commands(&paths, environment)?;
        let jobs_lock = super::acquire_jobs_lock(&paths)?;
        let progress = DownloadProgressRenderer::with_output(&mut streams.err);
        let updated = with_resource_http_client(environment, |client| {
            commands.update_with_progress(&adapter, client, &progress)
        })?;
        drop(progress);
        drop(jobs_lock);
        let output = &mut streams.out;

        super::write_revoked_latest_warnings(updated.installs(), &mut streams.err);
        if output.surface().decorated() && updated.installs().is_empty() {
            output.success(format!("{} is up to date.", self.display_name))?;
        } else if output.surface().decorated() && updated.installs().len() == 1 {
            output.success(
                Line::from(format!("{} updated · ", self.display_name))
                    .value(updated.installs()[0].artifact_version().as_str()),
            )?;
        } else {
            super::write_updated(
                output,
                updated.installs().len(),
                &format!("{} track(s)", self.display_name),
            )?;
        }
        if !output.surface().decorated() || updated.installs().len() > 1 {
            for install in updated.installs() {
                output.detail(
                    Line::from(format!("{}  ", install.track()))
                        .value(install.artifact_version().as_str()),
                )?;
            }
        }
        super::request_system_reconciliation(&paths, streams)?;

        Ok(ExitCode::SUCCESS)
    }

    fn uninstall(
        self,
        track: &str,
        prune: bool,
        force: bool,
        environment: &impl Environment,
        streams: &mut Streams<'_>,
    ) -> Result<ExitCode, ExecuteError> {
        let paths = pv_paths(environment)?;
        let resource_name = ResourceName::new(self.resource_name)?;
        let track = TrackName::new(track)?;
        let commands = resource_commands(&paths, environment)?;
        if prune && !force {
            let refusal = CliError::ResourcePruneRequiresTerminal {
                display_name: self.display_name,
                resource_name: self.resource_name,
                track: track.to_string(),
            };
            let message = format!(
                "Prune PV-owned data for {} track {track}?",
                self.display_name
            );
            if !prompt::confirm_or(environment, streams, refusal, &message, false)? {
                super::write_prune_cancelled(&mut streams.out)?;
                return Ok(ExitCode::SUCCESS);
            }
        }
        let options = ManagedResourceUninstallOptions::new()
            .prune(prune)
            .force(force);
        let removal = commands.uninstall(&resource_name, &track, options)?;
        let output = &mut streams.out;

        let summary = if output.surface().decorated() {
            format!("Removal requested for {} track ", self.display_name)
        } else {
            format!("Queued removal for {} track ", self.display_name)
        };
        let displayed = (|| -> io::Result<()> {
            output.success(Line::field(&summary, removal.track()))?;
            let prefix = if output.surface().decorated() {
                "·  "
            } else {
                ""
            };
            if prune {
                output.detail(format!("{prefix}data will be pruned"))?;
            } else {
                let data_path =
                    paths.resource_data_dir(self.resource_name, removal.track().as_str());
                if data_path.exists() {
                    output.detail(Line::field(
                        &format!("{prefix}data preserved under "),
                        data_path,
                    ))?;
                }
            }
            Ok(())
        })();
        super::request_system_reconciliation(&paths, streams)?;
        displayed?;

        Ok(ExitCode::SUCCESS)
    }

    fn list(
        self,
        args: ListArgs,
        environment: &impl Environment,
        streams: &mut Streams<'_>,
    ) -> Result<ExitCode, ExecuteError> {
        let paths = pv_paths(environment)?;
        let resource_name = ResourceName::new(self.resource_name)?;
        let commands = resource_commands(&paths, environment)?;
        let tracks = commands.list(Some(&resource_name))?;

        let output = &mut streams.out;
        if !args.json && tracks.is_empty() {
            output.note(format!("No {} tracks installed", self.display_name))?;
            if output.surface().decorated() {
                output.hint("install one", &format!("pv {}:install", self.resource_name))?;
            }
            return Ok(ExitCode::SUCCESS);
        }

        let database = Database::open(&paths)?;
        let statuses = database
            .runtime_observed_states()?
            .into_iter()
            .filter_map(|state| match state.subject {
                RuntimeSubject::Resource { name, track } if name == self.resource_name => {
                    Some((track, state.status))
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        let assignments = database.assigned_ports()?;
        let rows = tracks.iter().map(|track| {
            let name = track.track().as_str();
            let status = statuses.get(name).copied();
            let ports = if status == Some(RuntimeObservedStatus::Running) {
                backing_resource_ports(&assignments, self.resource_name, name)
            } else {
                BTreeMap::new()
            };
            ResourceListTrack {
                resource: track.resource_name().as_str(),
                track: name,
                status: status.map_or("not-running", RuntimeObservedStatus::as_str),
                mark: super::runtime_mark(status),
                ports,
                projects: track.usage_count(),
                version: track.installed_version().as_str(),
                path: track.current_artifact_path().as_str(),
            }
        });
        if args.json {
            output.json(&ResourceListOutput {
                tracks: rows.collect(),
            })?;
            return Ok(ExitCode::SUCCESS);
        }

        let decorated = output.surface().decorated();
        let mut table = if decorated {
            Table::new(&["Track", "Status", "Ports", "Projects", "Version"])
        } else {
            Table::new(&["Track", "Status", "Ports", "Projects", "Version", "Path"])
        };
        for row in rows {
            let mut cells = vec![
                Line::from(row.track),
                Line::marked(row.mark, row.status),
                Line::default().value(format_backing_resource_ports(&row.ports)),
                Line::from(row.projects.to_string()),
                Line::default().value(row.version),
            ];
            if !decorated {
                cells.push(Line::from(row.path));
            }
            table.row(cells);
            if decorated {
                table.detail(Line::default().value(row.path));
            }
        }
        output.table(&table)?;
        Ok(ExitCode::SUCCESS)
    }
}

#[derive(Serialize)]
struct ResourceListOutput<'a> {
    tracks: Vec<ResourceListTrack<'a>>,
}

#[derive(Serialize)]
struct ResourceListTrack<'a> {
    resource: &'a str,
    track: &'a str,
    status: &'static str,
    #[serde(skip)]
    mark: Mark,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    ports: BTreeMap<String, u16>,
    projects: i64,
    version: &'a str,
    path: &'a str,
}

fn backing_resource_ports(
    assignments: &[PortAssignment],
    resource_name: &str,
    track: &str,
) -> BTreeMap<String, u16> {
    assignments
        .iter()
        .filter_map(|assignment| match &assignment.owner {
            PortOwner::Resource {
                name,
                track: owner_track,
                port,
            } if name == resource_name && owner_track == track => {
                Some((port.clone(), assignment.port))
            }
            _ => None,
        })
        .collect()
}

fn format_backing_resource_ports(ports: &BTreeMap<String, u16>) -> String {
    if ports.is_empty() {
        return "-".to_string();
    }

    ports
        .iter()
        .map(|(name, port)| format!("{name}={port}"))
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn restart(
    resource: &'static str,
    display_name: &'static str,
    track: String,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let paths = pv_paths(environment)?;
    let track = TrackName::new(track)?;
    let mut progress = DownloadProgressRenderer::with_output(&mut streams.err);
    let job = daemon::run_job_with_events_blocking(
        paths,
        "restart",
        &format!("resource:{resource}:{track}"),
        &mut progress,
    )
    .map_err(|error| match error {
        DaemonError::DaemonRejected { message } => CliError::ResourceRestartFailed {
            display_name,
            message,
        }
        .into(),
        DaemonError::Io(source) if daemon_is_unavailable(&source) => {
            CliError::ResourceRestartDaemonUnavailable { resource }.into()
        }
        error => ExecuteError::from(error),
    })?;
    drop(progress);
    streams.out.success(job.summary)?;
    Ok(ExitCode::SUCCESS)
}

pub(super) fn open_mailpit(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    open(
        "Mailpit",
        "dashboard",
        running_dashboard_url,
        environment,
        streams,
    )
}

pub(super) fn open_rustfs(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    open(
        "RustFS",
        "console",
        running_console_url,
        environment,
        streams,
    )
}

fn open(
    name: &str,
    page: &str,
    running_url: fn(&Database) -> Result<Option<String>, ExecuteError>,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let database = Database::open(&pv_paths(environment)?)?;
    let output = &mut streams.out;
    if let Some(url) = running_url(&database)? {
        environment.open_url(&url)?;
        output.success(Line::field(&format!("Opened {name} {page} at "), &url))?;
    } else {
        output.note(format!("{name} is not running for any linked Project"))?;
        if output.surface().decorated() {
            output.hint("inspect", "pv status")?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn running_dashboard_url(database: &Database) -> Result<Option<String>, ExecuteError> {
    let running_tracks = database
        .runtime_observed_states()?
        .into_iter()
        .filter_map(|state| match (state.subject, state.status) {
            (RuntimeSubject::Resource { name, track }, RuntimeObservedStatus::Running)
                if name == MAILPIT.resource_name =>
            {
                Some(track)
            }
            _ => None,
        })
        .collect::<BTreeSet<_>>();

    for track in database.managed_resource_tracks()? {
        if track.resource_name != MAILPIT.resource_name
            || track.usage_count == 0
            || !running_tracks.contains(&track.track)
        {
            continue;
        }
        if let Some(url) = track.env.get("dashboard_url") {
            return Ok(Some(url.clone()));
        }
    }

    Ok(None)
}

const CONSOLE_LIVENESS_TIMEOUT: Duration = Duration::from_millis(250);

fn running_console_url(database: &Database) -> Result<Option<String>, ExecuteError> {
    for state in database.runtime_observed_states()? {
        let RuntimeSubject::Resource { name, track } = state.subject else {
            continue;
        };
        if name != RUSTFS.resource_name || state.status != RuntimeObservedStatus::Running {
            continue;
        }
        if let Some(port) = console_port(database, &track)? {
            if !console_port_is_reachable(port) {
                continue;
            }

            return Ok(Some(format!("http://127.0.0.1:{port}")));
        }
    }

    Ok(None)
}

fn console_port(database: &Database, track: &str) -> Result<Option<u16>, ExecuteError> {
    let owner = PortOwner::Resource {
        name: RUSTFS.resource_name.to_string(),
        track: track.to_string(),
        port: "console".to_string(),
    };
    Ok(database
        .assigned_ports()?
        .into_iter()
        .find(|assignment| assignment.owner == owner)
        .map(|assignment| assignment.port))
}

fn console_port_is_reachable(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));

    TcpStream::connect_timeout(&address, CONSOLE_LIVENESS_TIMEOUT).is_ok()
}
