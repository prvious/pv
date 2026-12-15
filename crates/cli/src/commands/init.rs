use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use config::{
    ProjectConfig, ProjectInitDetection, ProjectInitResourceName, ProjectInitSelection,
    default_project_init_selection, detect_project_init, render_project_init_config,
    write_project_config,
};
use resources::TrackSelector;

use super::resolve_project_path;
use crate::args::InitArgs;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Line, Mark, Output, Streams};
use crate::prompt::{self, Choice};

const VITE_NOTE: &str = "Vite HTTPS: configure the app's Vite config to read VITE_DEV_SERVER_CERT and VITE_DEV_SERVER_KEY.";

pub(crate) fn run(
    args: InitArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let project_root = resolve_project_path(args.path.as_deref(), environment)?;
    let detection = detect_project_init(&project_root)?;
    let selection = default_project_init_selection(&detection);
    let config = render_project_init_config(&detection, &selection)?;
    let output = &mut streams.out;
    if args.print {
        write!(output.writer(), "{}", config.to_yaml()?)?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.yes {
        let written = write_project_config(&project_root, &config)?;
        if output.surface.decorated {
            output.success(Line::from("Wrote Project config: ").value(written.path.as_str()))?;
            output.hint("Link this Project:", "pv link")?;
            write_detection_summary(output, &detection, &selection, true)?;
            if selection.include_vite_tls {
                output.follow_up(VITE_NOTE)?;
            }
            return Ok(ExitCode::SUCCESS);
        }
        output.flow_start("init", "PV init", project_root.file_name())?;
        write_detection_summary(output, &detection, &selection, false)?;
        finish_written(output, &written.path, selection.include_vite_tls)?;
        return Ok(ExitCode::SUCCESS);
    }

    if !streams.interactive {
        return Err(CliError::InitRequiresTerminal.into());
    }

    output.flow_start("init", "PV init", project_root.file_name())?;
    write_detection_summary(output, &detection, &selection, false)?;
    write_resource_checklist(output, &selection)?;

    let choices = [
        Choice::new("Yes", "preview the config"),
        Choice::new("No", "cancel"),
        Choice::new("Edit", "change selections"),
    ];
    let include_vite_tls = selection.include_vite_tls;
    let config = match prompt::select(environment, output, "Use these selections?", &choices)? {
        0 => config,
        1 => return cancelled(output),
        _ => edit(detection, selection, environment, output)?,
    };

    output.flow_step(Mark::Done, "Project config preview:")?;
    for line in config.to_yaml()?.lines() {
        output.quote(line)?;
    }
    if !prompt::confirm(environment, output, "Write Project config?", true)? {
        return cancelled(output);
    }

    let written = write_project_config(&project_root, &config)?;
    finish_written(output, &written.path, include_vite_tls)?;

    Ok(ExitCode::SUCCESS)
}

fn finish_written(
    output: &mut Output<'_>,
    path: &Utf8Path,
    include_vite_tls: bool,
) -> Result<(), ExecuteError> {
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

fn cancelled(output: &mut Output<'_>) -> Result<ExitCode, ExecuteError> {
    output.flow_end(Mark::Failure, "pv init cancelled; no files changed.")?;
    Ok(ExitCode::FAILURE)
}

fn write_resource_checklist(
    output: &mut Output<'_>,
    selection: &ProjectInitSelection,
) -> Result<(), ExecuteError> {
    output.flow_step(
        Mark::Done,
        if output.surface.decorated {
            "Suggested resources"
        } else {
            "Resource checklist:"
        },
    )?;
    for (name, label) in available_resources(selection) {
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
    mut detection: ProjectInitDetection,
    mut selection: ProjectInitSelection,
    environment: &impl Environment,
    output: &Output<'_>,
) -> Result<ProjectConfig, ExecuteError> {
    if detection.config_file.config.proxy_port.is_none() {
        selection.php = prompt::text(
            environment,
            output,
            "PHP track",
            &selection.php,
            validate_track,
        )?;

        let root = selection.root.as_ref().map_or(".", |path| path.as_str());
        let root_detection = detection.clone();
        let root_selection = selection.clone();
        let validate_root = move |value: &str| {
            let mut candidate = root_selection.clone();
            candidate.root = Some(Utf8PathBuf::from(value));
            render_project_init_config(&root_detection, &candidate)
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        let answer = prompt::text(environment, output, "Document root", root, validate_root)?;
        if answer != root {
            selection.root = Some(Utf8PathBuf::from(answer));
        }
    }

    edit_resources(&mut detection, &mut selection, environment, output)?;
    Ok(render_project_init_config(&detection, &selection)?)
}

fn edit_resources(
    detection: &mut ProjectInitDetection,
    selection: &mut ProjectInitSelection,
    environment: &impl Environment,
    output: &Output<'_>,
) -> Result<(), ExecuteError> {
    let available = available_resources(selection);
    let choices = available
        .iter()
        .map(|(_, label)| Choice::new(label, ""))
        .collect::<Vec<_>>();
    let selected = available
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| selection.resources[name].selected)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let chosen = prompt::multiselect(
        environment,
        output,
        "Select Project resources",
        &choices,
        &selected,
    )?;
    for (index, (name, label)) in available.into_iter().enumerate() {
        let resource = selection
            .resources
            .get_mut(&name)
            .expect("only available resources are offered");
        resource.selected = chosen.contains(&index);
        if !resource.selected {
            continue;
        }
        resource.track = prompt::text(
            environment,
            output,
            &format!("{label} track"),
            &resource.track,
            validate_track,
        )?;

        if name == ProjectInitResourceName::Mailpit {
            continue;
        }
        let answer = prompt::text(
            environment,
            output,
            &format!("{label} allocations"),
            &resource.allocations.join(","),
            validate_allocations,
        )?;
        let allocations = parse_csv(&answer);
        if allocations != resource.allocations {
            if let Some(existing) = detection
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

fn available_resources(
    selection: &ProjectInitSelection,
) -> Vec<(ProjectInitResourceName, &'static str)> {
    [
        (ProjectInitResourceName::Mysql, "MySQL"),
        (ProjectInitResourceName::Postgres, "Postgres"),
        (ProjectInitResourceName::Redis, "Redis"),
        (ProjectInitResourceName::Mailpit, "Mailpit"),
        (ProjectInitResourceName::Rustfs, "RustFS/S3"),
    ]
    .into_iter()
    .filter(|(name, _)| selection.resources.contains_key(name))
    .collect()
}

fn write_detection_summary(
    output: &mut Output<'_>,
    detection: &ProjectInitDetection,
    selection: &ProjectInitSelection,
    brief: bool,
) -> Result<(), ExecuteError> {
    if !brief {
        let summary = if detection.signals.is_empty() {
            "No framework-specific Project signals detected.".to_owned()
        } else if output.surface.decorated {
            let detected = detection
                .signals
                .iter()
                .map(|signal| signal.label.as_str())
                .collect::<Vec<_>>()
                .join(" · ");
            format!("Detected {detected}")
        } else {
            "Detected Project signals:".to_owned()
        };
        output.flow_step(Mark::Done, summary)?;
    }
    for signal in &detection.signals {
        output.detail(format!("{}: {}", signal.label, signal.detail))?;
    }
    let selected_resources = detection.resources.iter().filter(|(name, resource)| {
        resource.selected
            && selection
                .resources
                .get(name)
                .is_some_and(|selected| selected.selected)
    });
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
