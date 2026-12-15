use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

use daemon::{DaemonError, block_on};
use resources::{
    ManagedResourceUninstallOptions, ResourceAdapter, ResourceName, TrackName, TrackSelector,
};
use serde::Serialize;
use state::{Database, PortAssignment, RuntimeObservedStatus, RuntimeSubject};

use super::{
    PhpAction, daemon_is_unavailable, download_resource, php, pv_paths, resource_commands,
};
use crate::args::{ListArgs, ServiceAction};
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Mark, Streams, Table, display_resource};
use crate::progress::DownloadProgressRenderer;
use crate::prompt;

#[derive(Clone, Copy)]
pub(super) enum Service {
    Php,
    Composer,
    Backing(&'static str),
}

pub(super) const MAILPIT: Service = Service::Backing("mailpit");
pub(super) const MYSQL: Service = Service::Backing("mysql");
pub(super) const POSTGRES: Service = Service::Backing("postgres");
pub(super) const REDIS: Service = Service::Backing("redis");
pub(super) const RUSTFS: Service = Service::Backing("rustfs");

impl Service {
    fn name(self) -> &'static str {
        match self {
            Self::Php => "php",
            Self::Composer => "composer",
            Self::Backing(name) => name,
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
                    Self::Composer | Self::Backing(..) => self.display_name(),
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

    pub(super) fn install(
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
        let (php_pair, resource) = download_resource(
            &paths,
            environment,
            &mut streams.err,
            |commands, client, progress| {
                Ok(match self {
                    Self::Php => (
                        Some(commands.install_php_pair(selector, client, progress)?),
                        None,
                    ),
                    Self::Composer => {
                        let php = match Database::open(&paths)?.global_php_default_track()? {
                            Some(track) => TrackSelector::Track(TrackName::new(track)?),
                            None => TrackSelector::Latest,
                        };
                        let installed =
                            commands.install_composer_with_php_pair(php, client, progress)?;
                        (Some(installed.php_pair), Some(installed.composer))
                    }
                    Self::Backing(name) => {
                        let adapter = ResourceAdapter::for_target(name, commands.target_platform)?;
                        let installed =
                            commands.install_with_progress(&adapter, selector, client, progress)?;
                        (None, Some(installed))
                    }
                })
            },
        )?;
        if let Some(pair) = php_pair {
            super::write_php_install(&pair, PhpAction::Install, streams)?;
        }
        if let Some(installed) = resource {
            super::write_track_install(self.display_name(), &installed, streams)?;
        }
        super::request_system_reconciliation(&paths, streams)?;

        Ok(ExitCode::SUCCESS)
    }

    pub(super) fn update(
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
                    Self::Composer | Self::Backing(..) => commands.update(
                        &ResourceAdapter::for_target(self.name(), commands.target_platform)?,
                        client,
                        progress,
                    )?,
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
            Self::Composer | Self::Backing(..) => {
                super::write_track_update(self.display_name(), &updated.installs, streams)?
            }
        }
        super::request_system_reconciliation(&paths, streams)?;

        Ok(ExitCode::SUCCESS)
    }

    pub(super) fn uninstall(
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
            Self::Composer | Self::Backing(..) => self.display_name(),
        };
        if prune && !force {
            let (refusal, message) = match self {
                Self::Composer => (
                    CliError::ComposerPruneRequiresTerminal,
                    "Prune PV-owned Composer home and cache?".to_owned(),
                ),
                _ => (
                    CliError::ResourcePruneRequiresTerminal {
                        display_name: self.display_name(),
                        resource_name: self.name(),
                        track: track.to_string(),
                    },
                    format!("Prune PV-owned data for {label} track {track}?"),
                ),
            };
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
            Self::Composer | Self::Backing(..) => {
                commands.uninstall(&resource_name, &track, options)?;
                output
                    .success(Line::field(&summary, &track))
                    .and_then(|()| {
                        let prefix = if decorated { "·  " } else { "" };
                        match (self, prune) {
                            (Self::Composer, true) => return Ok(()),
                            (Self::Composer, false) => {
                                return output.detail(format!("{prefix}home and cache preserved"));
                            }
                            (_, true) => {
                                return output.detail(format!("{prefix}data will be pruned"));
                            }
                            (_, false) => {}
                        }
                        let data_path = paths.resource_data_dir(self.name(), track.as_str());
                        if data_path.exists() {
                            output.detail(Line::field(
                                &format!("{prefix}data preserved under "),
                                data_path,
                            ))?;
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
        let statuses = track_statuses(&database, self.name())?;
        let assignments = database.assigned_ports()?;
        let rows = tracks.iter().map(|track| {
            let name = track.track.as_str();
            let status = statuses.get(name).copied();
            let ports = if status == Some(RuntimeObservedStatus::Running) {
                PortAssignment::resource_ports(&assignments, self.name(), name)
            } else {
                BTreeMap::new()
            };
            ResourceListTrack {
                resource: track.resource_name.as_str(),
                track: name,
                status: status.map_or("not-running", RuntimeObservedStatus::as_str),
                mark: super::runtime_mark(status),
                ports,
                projects: track.usage_count,
                version: track.installed_version.as_str(),
                path: track.current_artifact_path.as_str(),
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

fn track_statuses(
    database: &Database,
    resource: &str,
) -> Result<BTreeMap<String, RuntimeObservedStatus>, ExecuteError> {
    Ok(database
        .runtime_observed_states()?
        .into_iter()
        .filter_map(|state| match state.subject {
            RuntimeSubject::Resource { name, track } if name == resource => {
                Some((track, state.status))
            }
            _ => None,
        })
        .collect())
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
    let job = block_on(daemon::run_job(
        &paths,
        "restart",
        &format!("resource:{resource}:{track}"),
        &mut progress,
    ))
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
    let database = Database::open(&pv_paths(environment)?)?;
    let statuses = track_statuses(&database, MAILPIT.name())?;
    let url = database
        .managed_resource_tracks()?
        .into_iter()
        .filter(|track| {
            track.resource_name == MAILPIT.name()
                && track.usage_count != 0
                && statuses.get(&track.track) == Some(&RuntimeObservedStatus::Running)
        })
        .find_map(|mut track| track.env.remove("dashboard_url"));
    open(MAILPIT, "dashboard", url, environment, streams)
}

pub(super) fn open_rustfs(
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let database = Database::open(&pv_paths(environment)?)?;
    let mut url = None;
    for (track, status) in track_statuses(&database, RUSTFS.name())? {
        if status != RuntimeObservedStatus::Running {
            continue;
        }
        let ports =
            PortAssignment::resource_ports(&database.assigned_ports()?, RUSTFS.name(), &track);
        if let Some(&port) = ports.get("console")
            && console_port_is_reachable(port)
        {
            url = Some(format!("http://127.0.0.1:{port}"));
            break;
        }
    }
    open(RUSTFS, "console", url, environment, streams)
}

fn open(
    service: Service,
    page: &str,
    url: Option<String>,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let name = service.display_name();
    let output = &mut streams.out;
    if let Some(url) = url {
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

const CONSOLE_LIVENESS_TIMEOUT: Duration = Duration::from_millis(250);

fn console_port_is_reachable(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));

    TcpStream::connect_timeout(&address, CONSOLE_LIVENESS_TIMEOUT).is_ok()
}
