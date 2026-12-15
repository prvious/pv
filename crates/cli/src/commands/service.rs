use std::collections::{BTreeMap, BTreeSet};
use std::net::{SocketAddr, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

use daemon::DaemonError;
use resources::{ManagedResourceUninstallOptions, ResourceName, TrackName, TrackSelector};
use serde::Serialize;
use state::{Database, PortAssignment, PortOwner, RuntimeObservedStatus, RuntimeSubject};

use super::{
    PhpAction, daemon_is_unavailable, download_resource, php, pv_paths, resource_commands,
};
use crate::args::{ListArgs, ServiceAction};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Mark, Streams, Table, display_resource};
use crate::progress::DownloadProgressRenderer;
use crate::prompt;

type Adapter =
    fn(resources::TargetPlatform) -> resources::Result<resources::RuntimeArtifactAdapter>;

#[derive(Clone, Copy)]
pub(super) enum Service {
    Php,
    Backing(&'static str, Adapter),
}

pub(super) const MAILPIT: Service = Service::Backing("mailpit", |_| resources::mailpit_adapter());
pub(super) const MYSQL: Service = Service::Backing("mysql", |_| resources::mysql_adapter());
pub(super) const POSTGRES: Service = Service::Backing("postgres", resources::postgres_adapter);
pub(super) const REDIS: Service = Service::Backing("redis", |_| resources::redis_adapter());
pub(super) const RUSTFS: Service = Service::Backing("rustfs", |_| resources::rustfs_adapter());

impl Service {
    fn name(self) -> &'static str {
        match self {
            Self::Php => "php",
            Self::Backing(name, _) => name,
        }
    }

    fn display_name(self) -> &'static str {
        display_resource(self.name())
    }

    pub(super) fn run(
        self,
        action: ServiceAction,
        environment: &impl Environment,
        streams: &mut Streams<'_>,
    ) -> Result<ExitCode, ExecuteError> {
        match action {
            ServiceAction::Install(track) => self.install(track, environment, streams),
            ServiceAction::Update => self.update(environment, streams),
            ServiceAction::Restart(track) => restart(
                self.name(),
                match self {
                    Self::Php => "PHP worker",
                    Self::Backing(..) => self.display_name(),
                },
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
        track: Option<String>,
        environment: &impl Environment,
        streams: &mut Streams<'_>,
    ) -> Result<ExitCode, ExecuteError> {
        let paths = pv_paths(environment)?;
        let selector = match track {
            Some(track) => TrackSelector::parse(track)?,
            None => TrackSelector::Latest,
        };
        match self {
            Self::Php => {
                let pair = download_resource(
                    &paths,
                    environment,
                    &mut streams.err,
                    |commands, client, progress| {
                        Ok(commands.install_php_pair(selector, client, progress)?)
                    },
                )?;
                super::write_php_install(&pair, PhpAction::Install, streams)?;
            }
            Self::Backing(_, adapter) => {
                let installed = download_resource(
                    &paths,
                    environment,
                    &mut streams.err,
                    |commands, client, progress| {
                        let adapter = adapter(commands.target_platform())?;
                        Ok(commands.install_with_progress(&adapter, selector, client, progress)?)
                    },
                )?;
                super::write_track_install(self.display_name(), &installed, streams)?;
            }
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
        let updated = download_resource(
            &paths,
            environment,
            &mut streams.err,
            |commands, client, progress| {
                Ok(match self {
                    Self::Php => commands.update_php_pairs(client, progress)?,
                    Self::Backing(_, adapter) => {
                        commands.update(&adapter(commands.target_platform())?, client, progress)?
                    }
                })
            },
        )?;
        match self {
            Self::Php => php::write_update(&updated.installs, streams)?,
            Self::Backing(..) if streams.out.surface.decorated && updated.installs.is_empty() => {
                streams
                    .out
                    .success(format!("{} is up to date.", self.display_name()))?;
            }
            Self::Backing(..) => {
                super::write_track_update(self.display_name(), &updated.installs, streams)?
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
        let resource_name = ResourceName::new(self.name())?;
        let track = TrackName::new(track)?;
        let commands = resource_commands(&paths, environment)?;
        let label = match self {
            Self::Php => {
                if !force {
                    php::require_unused(&paths, &track)?;
                }
                "PHP/FrankenPHP"
            }
            Self::Backing(..) => self.display_name(),
        };
        if prune && !force {
            let refusal = CliError::ResourcePruneRequiresTerminal {
                display_name: self.display_name(),
                resource_name: self.name(),
                track: track.to_string(),
            };
            let message = format!("Prune PV-owned data for {label} track {track}?");
            if !prompt::confirm_or(environment, streams, refusal, &message, false)? {
                super::write_prune_cancelled(&mut streams.out)?;
                return Ok(ExitCode::SUCCESS);
            }
        }
        let options = ManagedResourceUninstallOptions { prune, force };
        let output = &mut streams.out;
        let decorated = output.surface.decorated;
        let summary = if decorated {
            format!("Removal requested for {label} track ")
        } else {
            format!("Queued removal for {} track ", self.display_name())
        };
        let displayed = match self {
            Self::Php => {
                commands.uninstall_php_pair(&track, options)?;
                output.success(Line::field(&summary, &track))?;
                if !decorated {
                    output.success(Line::field("Queued removal for FrankenPHP track ", &track))?;
                }
                Ok(())
            }
            Self::Backing(..) => {
                commands.uninstall(&resource_name, &track, options)?;
                output
                    .success(Line::field(&summary, &track))
                    .and_then(|()| {
                        let prefix = if decorated { "·  " } else { "" };
                        if prune {
                            return output.detail(format!("{prefix}data will be pruned"));
                        }
                        let data_path = paths.resource_data_dir(self.name(), track.as_str());
                        if data_path.exists() {
                            return output.detail(Line::field(
                                &format!("{prefix}data preserved under "),
                                data_path,
                            ));
                        }
                        Ok(())
                    })
            }
        };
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
        let resource_name = ResourceName::new(self.name())?;
        let commands = resource_commands(&paths, environment)?;
        if let Self::Php = self {
            let database = Database::open(&paths)?;
            return php::list(
                &database,
                &paths,
                commands.list(Some(&resource_name))?,
                args,
                &mut streams.out,
            );
        }
        let tracks = commands.list(Some(&resource_name))?;

        let output = &mut streams.out;
        if !args.json && tracks.is_empty() {
            output.note(format!("No {} tracks installed", self.display_name()))?;
            if output.surface.decorated {
                output.hint("install one", &format!("pv {}:install", self.name()))?;
            }
            return Ok(ExitCode::SUCCESS);
        }

        let database = Database::open(&paths)?;
        let statuses = database
            .runtime_observed_states()?
            .into_iter()
            .filter_map(|state| match state.subject {
                RuntimeSubject::Resource { name, track } if name == self.name() => {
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
                backing_resource_ports(&assignments, self.name(), name)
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

        let decorated = output.surface.decorated;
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

fn restart(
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
        if output.surface.decorated {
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
                if name == MAILPIT.name() =>
            {
                Some(track)
            }
            _ => None,
        })
        .collect::<BTreeSet<_>>();

    for track in database.managed_resource_tracks()? {
        if track.resource_name != MAILPIT.name()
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
        if name != RUSTFS.name() || state.status != RuntimeObservedStatus::Running {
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
        name: RUSTFS.name().to_string(),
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
