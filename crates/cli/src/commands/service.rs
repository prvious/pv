use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use config::ProjectConfigFile;
use daemon::{DaemonError, block_on};
use resources::{
    ManagedResourceCommandError, ManagedResourceTrack, ManagedResourceUninstallOptions,
    ResourceAdapter, ResourceName, TrackName, TrackSelector,
};
use serde::Serialize;
use state::{Database, PortAssignment, RuntimeObservedStatus, RuntimeSubject};

use super::{
    PhpAction, current_dir, daemon_is_unavailable, download_resource, php, pv_paths,
    resource_commands,
};
use crate::args::{ListArgs, ServiceAction};
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark, Table, display_resource};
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
        context: &mut CommandContext<'_>,
    ) -> ExecuteResult<()> {
        match action {
            ServiceAction::Install(track) => self.install(track, context),
            ServiceAction::Update => self.update(context),
            ServiceAction::Restart(track) => restart(
                self.name(),
                match self {
                    Self::Php => "PHP worker",
                    Self::Composer | Self::Backing(..) => self.display_name(),
                },
                track,
                context,
            ),
            ServiceAction::Uninstall {
                track,
                prune,
                force,
            } => self.uninstall(&track, prune, force, context),
            ServiceAction::List(args) => self.list(args, context),
        }
    }

    pub(super) fn install(
        self,
        track: Option<String>,
        context: &mut CommandContext<'_>,
    ) -> ExecuteResult<()> {
        let paths = pv_paths(context.environment)?;
        let selector = match track {
            Some(track) => TrackSelector::parse(track)?,
            None => TrackSelector::Latest,
        };
        let (php_pair, resource) = download_resource(
            &paths,
            context.environment,
            &mut context.err,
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
            super::write_php_install(&pair, PhpAction::Install, context)?;
        }
        if let Some(installed) = resource {
            super::write_track_install(self.display_name(), &installed, context)?;
        }
        super::request_system_reconciliation(&paths, context)?;

        Ok(())
    }

    pub(super) fn update(self, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
        let paths = pv_paths(context.environment)?;
        if matches!(self, Self::Php) {
            return php::update(&paths, context);
        }

        let updated = download_resource(
            &paths,
            context.environment,
            &mut context.err,
            |commands, client, progress| {
                Ok(commands.update(
                    &ResourceAdapter::for_target(self.name(), commands.target_platform)?,
                    client,
                    progress,
                )?)
            },
        )?;
        if matches!(self, Self::Backing(..))
            && context.out.surface.decorated
            && updated.installs.is_empty()
        {
            context
                .out
                .success(format!("{} is up to date.", self.display_name()))?;
        } else {
            super::write_track_update(self.display_name(), &updated.installs, context)?;
        }
        super::request_system_reconciliation(&paths, context)?;

        Ok(())
    }

    pub(super) fn uninstall(
        self,
        track: &str,
        prune: bool,
        force: bool,
        context: &mut CommandContext<'_>,
    ) -> ExecuteResult<()> {
        let paths = pv_paths(context.environment)?;
        let resource_name = ResourceName::new(self.name())?;
        let track = TrackName::new(track)?;
        let commands = resource_commands(&paths, context.environment)?;
        let label = match self {
            Self::Php => {
                if !force {
                    php::require_unused(&paths, &track)?;
                }
                "PHP/FrankenPHP"
            }
            Self::Composer | Self::Backing(..) => self.display_name(),
        };
        // `--force` stands in for the usual confirmation, but not when linked Projects lose their data.
        let dependents = if prune && force {
            let database = Database::open(&paths)?;
            match self {
                Self::Php => php::projects_on_track(&paths, &database, track.as_str())?,
                Self::Composer | Self::Backing(..) => database
                    .projects_demanding_managed_resource_track(self.name(), track.as_str())?,
            }
        } else {
            Vec::new()
        };
        if prune && (!force || !dependents.is_empty()) {
            let projects = dependents
                .iter()
                .map(super::project_display_name)
                .collect::<Vec<_>>()
                .join(", ");
            let (refusal, message) = match self {
                _ if !dependents.is_empty() => {
                    let message = format!(
                        "Linked Projects still use {label} track {track}: {projects}. Prune its data?"
                    );
                    let refusal = CliError::ResourcePruneInUseRequiresTerminal {
                        label: label.to_owned(),
                        track: track.to_string(),
                        projects,
                    };
                    (refusal, message)
                }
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
            if !prompt::confirm_or(context, refusal, &message, false)? {
                super::write_cancelled(&mut context.out, "Prune")?;
                return Ok(());
            }
        }
        let options = ManagedResourceUninstallOptions { prune, force };
        let output = &mut context.out;
        let decorated = output.surface.decorated;
        let summary = if decorated {
            format!("Removal requested for {label} track ")
        } else {
            format!("Queued removal for {} track ", self.display_name())
        };
        commands.uninstall(&resource_name, &track, options)?;
        let displayed = output.success(Line::field(&summary, &track));
        if matches!(self, Self::Php) {
            displayed?;
            if !decorated {
                output.success(Line::field("Queued removal for FrankenPHP track ", &track))?;
            }
            return super::request_system_reconciliation(&paths, context);
        }
        let displayed = displayed.and_then(|()| {
            let prefix = if decorated { "·  " } else { "" };
            match (self, prune) {
                (Self::Composer, true) => {}
                (Self::Composer, false) => {
                    output.detail(format!("{prefix}home and cache preserved"))?
                }
                (_, true) => output.detail(format!("{prefix}data will be pruned"))?,
                (_, false) => {
                    let data_path = paths.resource_data_dir(self.name(), track.as_str());
                    if data_path.exists() {
                        output.detail(Line::field(
                            &format!("{prefix}data preserved under "),
                            data_path,
                        ))?;
                    }
                }
            }
            Ok(())
        });
        super::request_system_reconciliation(&paths, context)?;
        displayed?;
        Ok(())
    }

    fn list(self, args: ListArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
        let paths = pv_paths(context.environment)?;
        let adapter =
            ResourceAdapter::for_target(self.name(), context.environment.target_platform()?)?;
        // PHP reports the full state error chain when opening its project database.
        let database = match self {
            Self::Php => Database::open(&paths)?,
            _ => Database::open(&paths).map_err(ManagedResourceCommandError::from)?,
        };
        let tracks = ManagedResourceTrack::load(&database, Some(adapter.resource_name()))?;
        let output = &mut context.out;
        if let Self::Php = self {
            return php::list(&database, &paths, tracks, args, output);
        }
        if !args.json && tracks.is_empty() {
            output.note(format!("No {} tracks installed", self.display_name()))?;
            if output.surface.decorated {
                output.hint("install one", &format!("pv {}:install", self.name()))?;
            }
            return Ok(());
        }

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
            output.json_list("tracks", rows.collect())?;
            return Ok(());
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
        output.table(table)?;
        Ok(())
    }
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
) -> ExecuteResult<BTreeMap<String, RuntimeObservedStatus>> {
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
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let track = TrackName::new(track)?;
    let mut progress = DownloadProgressRenderer::with_output(&mut context.err);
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
    context.out.success(job.summary)?;
    Ok(())
}

pub(super) fn open_mailpit(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let database = Database::open(&pv_paths(context.environment)?)?;
    let statuses = track_statuses(&database, MAILPIT.name())?;
    let dashboards = database
        .managed_resource_tracks()?
        .into_iter()
        .filter(|track| {
            track.resource_name == MAILPIT.name()
                && track.usage_count != 0
                && statuses.get(&track.track) == Some(&RuntimeObservedStatus::Running)
        })
        .filter_map(|mut track| Some((track.track, track.env.remove("dashboard_url")?)))
        .collect::<BTreeMap<_, _>>();
    // Filtering a Project whose mail isn't tagged would show an empty inbox. When PV can't tell,
    // such as with an invalid Project config, it opens the shared inbox too.
    let url = if let Ok(directory) = current_dir(context.environment)
        && let Ok(Some(project)) = database.nearest_project_for_path(&directory)
        && let Ok(file) = ProjectConfigFile::read_from_root(&project.path)
        && file.config.tags_mail()
        && let Some(dashboard) = database
            .project_managed_resources(&project.id)?
            .iter()
            .find(|resource| resource.resource_name == MAILPIT.name())
            .and_then(|resource| dashboards.get(&resource.track))
    {
        Some(format!("{dashboard}/search?q=tag:{}", project.slug))
    } else {
        dashboards.into_values().next()
    };
    open(MAILPIT, "dashboard", url, context)
}

pub(super) fn open_rustfs(context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let database = Database::open(&pv_paths(context.environment)?)?;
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
    open(RUSTFS, "console", url, context)
}

fn open(
    service: Service,
    page: &str,
    url: Option<String>,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<()> {
    let name = service.display_name();
    let output = &mut context.out;
    if let Some(url) = url {
        context.environment.open_url(&url)?;
        output.success(Line::field(&format!("Opened {name} {page} at "), &url))?;
    } else {
        output.note(format!("{name} is not running for any linked Project"))?;
        if output.surface.decorated {
            output.hint("inspect", "pv status")?;
        }
    }
    Ok(())
}

const CONSOLE_LIVENESS_TIMEOUT: Duration = Duration::from_millis(250);

fn console_port_is_reachable(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));

    TcpStream::connect_timeout(&address, CONSOLE_LIVENESS_TIMEOUT).is_ok()
}
