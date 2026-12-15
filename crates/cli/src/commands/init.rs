use camino::{Utf8Path, Utf8PathBuf};
use config::{
    ProjectConfig, ProjectInitResourceName, ProjectInitSelection, detect_project_init,
    write_project_config,
};
use resources::TrackSelector;

use super::resolve_project_path;
use crate::args::InitArgs;
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::output::{CommandContext, Line, Mark, Output};
use crate::prompt::{self, Choice};

const VITE_NOTE: &str = "Vite HTTPS: configure the app's Vite config to read VITE_DEV_SERVER_CERT and VITE_DEV_SERVER_KEY.";

pub(crate) fn run(args: InitArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let project_root = resolve_project_path(args.path.as_deref(), context.environment)?;
    let selection = detect_project_init(&project_root)?;
    let config = selection.render()?;
    let output = &mut context.out;
    if args.print {
        write!(output.writer(), "{}", config.to_yaml()?)?;
        return Ok(());
    }
    if args.yes {
        let written = write_project_config(&project_root, &config)?;
        if output.surface.decorated {
            output.success(Line::from("Wrote Project config: ").value(written.path.as_str()))?;
            output.hint("Link this Project:", "pv link")?;
            write_detection_summary(output, &selection, true)?;
            if selection.include_vite_tls {
                output.follow_up(VITE_NOTE)?;
            }
            return Ok(());
        }
        output.flow_start("init", "PV init", project_root.file_name())?;
        write_detection_summary(output, &selection, false)?;
        finish_written(output, &written.path, selection.include_vite_tls)?;
        return Ok(());
    }

    if !context.interactive {
        return Err(CliError::InitRequiresTerminal.into());
    }

    output.flow_start("init", "PV init", project_root.file_name())?;
    write_detection_summary(output, &selection, false)?;
    write_resource_checklist(output, &selection)?;

    let choices = [
        Choice::new("Yes", "preview the config"),
        Choice::new("No", "cancel"),
        Choice::new("Edit", "change selections"),
    ];
    let include_vite_tls = selection.include_vite_tls;
    let config = match prompt::select(context, "Use these selections?", &choices)? {
        0 => config,
        1 => return cancelled(&mut context.out),
        _ => edit(selection, context)?,
    };

    context
        .out
        .flow_step(Mark::Done, "Project config preview:")?;
    for line in config.to_yaml()?.lines() {
        context.out.quote(line)?;
    }
    if !prompt::confirm(context, "Write Project config?", true)? {
        return cancelled(&mut context.out);
    }

    let written = write_project_config(&project_root, &config)?;
    finish_written(&mut context.out, &written.path, include_vite_tls)?;

    Ok(())
}

fn finish_written(
    output: &mut Output<'_>,
    path: &Utf8Path,
    include_vite_tls: bool,
) -> ExecuteResult<()> {
    if output.surface.decorated {
        output.flow_end(
            Mark::Done,
            format!("Wrote {}", path.file_name().unwrap_or("Project config")),
        )?;
        output.detail(Line::default().value(path.as_str()))?;
        output.hint("Link this Project:", "pv link")?;
        if include_vite_tls {
            output.status(Mark::Warning, VITE_NOTE)?;
        }
    } else {
        if include_vite_tls {
            output.status(Mark::Warning, VITE_NOTE)?;
        }
        output.flow_end(
            Mark::Done,
            Line::from("Wrote Project config: ").value(path.as_str()),
        )?;
    }
    Ok(())
}

fn cancelled(output: &mut Output<'_>) -> ExecuteResult<()> {
    output.flow_end(Mark::Failure, "pv init cancelled; no files changed.")?;
    Err(ExecuteError::Reported)
}

fn write_resource_checklist(
    output: &mut Output<'_>,
    selection: &ProjectInitSelection,
) -> ExecuteResult<()> {
    output.flow_step(
        Mark::Done,
        if output.surface.decorated {
            "Suggested resources"
        } else {
            "Resource checklist:"
        },
    )?;
    for (name, label) in RESOURCE_CHOICES {
        let marker = if selection.resources[&name].selected {
            "[x]"
        } else {
            "[ ]"
        };
        output.detail(format!("{marker} {label}"))?;
    }

    Ok(())
}

fn edit(
    mut selection: ProjectInitSelection,
    context: &CommandContext<'_>,
) -> ExecuteResult<ProjectConfig> {
    if selection.config_file.config.proxy_port.is_none() {
        selection.php = prompt::text(context, "PHP track", &selection.php, validate_track)?;

        let root = selection.root.as_ref().map_or(".", |path| path.as_str());
        let candidate = selection.clone();
        let validate_root = move |value: &str| {
            candidate
                .render_with_root(Some(Utf8PathBuf::from(value)))
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        let answer = prompt::text(context, "Document root", root, validate_root)?;
        if answer != root {
            selection.root = Some(Utf8PathBuf::from(answer));
        }
    }

    edit_resources(&mut selection, context)?;
    Ok(selection.render()?)
}

fn edit_resources(
    selection: &mut ProjectInitSelection,
    context: &CommandContext<'_>,
) -> ExecuteResult<()> {
    let choices = RESOURCE_CHOICES
        .iter()
        .map(|(_, label)| Choice::new(label, ""))
        .collect::<Vec<_>>();
    let selected = RESOURCE_CHOICES
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| selection.resources[name].selected)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let chosen = prompt::multiselect(context, "Select Project resources", &choices, &selected)?;
    for (index, (name, label)) in RESOURCE_CHOICES.into_iter().enumerate() {
        let resource = selection
            .resources
            .get_mut(&name)
            .expect("detection includes every resource choice");
        resource.selected = chosen.contains(&index);
        if !resource.selected {
            continue;
        }
        resource.track = prompt::text(
            context,
            &format!("{label} track"),
            &resource.track,
            validate_track,
        )?;

        if name == ProjectInitResourceName::Mailpit {
            continue;
        }
        let answer = prompt::text(
            context,
            &format!("{label} allocations"),
            &resource.allocations.join(","),
            validate_allocations,
        )?;
        let allocations = parse_csv(&answer);
        if allocations != resource.allocations {
            if let Some(existing) = selection
                .config_file
                .config
                .resources
                .get_mut(name.config_key())
            {
                existing
                    .allocations
                    .retain(|key, _| allocations.contains(key));
            }
            resource.allocations = allocations;
        }
    }
    Ok(())
}

fn validate_allocations(value: &str) -> Result<(), String> {
    parse_csv(value)
        .iter()
        .try_for_each(|allocation| config::validate_allocation_name(allocation))
        .map_err(|error| {
            format!("{error}; start with a lowercase letter and use only a-z, 0-9, _, or -")
        })
}

fn validate_track(value: &str) -> Result<(), String> {
    TrackSelector::parse(value.to_string())
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn parse_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

const RESOURCE_CHOICES: [(ProjectInitResourceName, &str); 5] = [
    (ProjectInitResourceName::Mysql, "MySQL"),
    (ProjectInitResourceName::Postgres, "Postgres"),
    (ProjectInitResourceName::Redis, "Redis"),
    (ProjectInitResourceName::Mailpit, "Mailpit"),
    (ProjectInitResourceName::Rustfs, "RustFS/S3"),
];

fn write_detection_summary(
    output: &mut Output<'_>,
    selection: &ProjectInitSelection,
    brief: bool,
) -> ExecuteResult<()> {
    if !brief {
        let summary = if selection.signals.is_empty() {
            "No framework-specific Project signals detected.".to_owned()
        } else if output.surface.decorated {
            let detected = selection
                .signals
                .iter()
                .map(|signal| signal.label)
                .collect::<Vec<_>>()
                .join(" · ");
            format!("Detected {detected}")
        } else {
            "Detected Project signals:".to_owned()
        };
        output.flow_step(Mark::Done, summary)?;
    }
    for signal in &selection.signals {
        output.detail(format!("{}: {}", signal.label, signal.detail))?;
    }
    let selected_resources = selection
        .resources
        .iter()
        .filter(|(_, resource)| resource.detected && resource.selected);
    for (index, (name, resource)) in selected_resources.enumerate() {
        if index == 0 {
            if brief {
                output.detail("Selected Project resources:")?;
            } else {
                output.flow_step(Mark::Done, "Selected Project resources:")?;
            }
        }
        output.detail(format!("{}: {}", name.config_key(), resource.reason))?;
    }
    Ok(())
}
