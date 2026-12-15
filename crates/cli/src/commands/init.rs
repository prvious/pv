use std::process::ExitCode;
use std::sync::Arc;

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
        if output.surface().decorated() {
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
    match prompt::select(environment, output, "Use these selections?", &choices, 0)? {
        0 => preview_and_confirm_write(
            &project_root,
            &config,
            selection.include_vite_tls,
            environment,
            output,
        ),
        1 => cancelled(output),
        _ => run_structured_edit(&project_root, detection, selection, environment, output),
    }
}

fn preview_and_confirm_write(
    project_root: &Utf8Path,
    config: &ProjectConfig,
    include_vite_tls: bool,
    environment: &impl Environment,
    output: &mut Output<'_>,
) -> Result<ExitCode, ExecuteError> {
    output.flow_step(Mark::Done, "Project config preview:")?;
    for line in config.to_yaml()?.lines() {
        output.quote(line)?;
    }
    if !prompt::confirm(environment, output, "Write Project config?", true)? {
        return cancelled(output);
    }

    let written = write_project_config(project_root, config)?;
    finish_written(output, &written.path, include_vite_tls)?;

    Ok(ExitCode::SUCCESS)
}

fn finish_written(
    output: &mut Output<'_>,
    path: &Utf8Path,
    include_vite_tls: bool,
) -> Result<(), ExecuteError> {
    if output.surface().decorated() {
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
        if output.surface().decorated() {
            "Suggested resources"
        } else {
            "Resource checklist:"
        },
    )?;
    for name in available_resources(selection) {
        let marker = if selection.resources[&name].selected {
            "[x]"
        } else {
            "[ ]"
        };
        output.detail(format!("{marker} {}", resource_label(name)))?;
    }

    Ok(())
}

fn run_structured_edit(
    project_root: &Utf8Path,
    mut detection: ProjectInitDetection,
    mut selection: ProjectInitSelection,
    environment: &impl Environment,
    output: &mut Output<'_>,
) -> Result<ExitCode, ExecuteError> {
    if detection.config_file.config.proxy_port.is_none() {
        selection.php = prompt::text(
            environment,
            output,
            "PHP track",
            &selection.php,
            Some(Arc::new(validate_track)),
        )?;

        let root = selection
            .root
            .as_ref()
            .map_or(".", |path| path.as_str())
            .to_string();
        let root_detection = detection.clone();
        let root_selection = selection.clone();
        let validate_root = move |value: &str| {
            let mut candidate = root_selection.clone();
            candidate.root = Some(Utf8PathBuf::from(value));
            render_project_init_config(&root_detection, &candidate)
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        let answer = prompt::text(
            environment,
            output,
            "Document root",
            &root,
            Some(Arc::new(validate_root)),
        )?;
        if answer != root {
            selection.root = Some(Utf8PathBuf::from(answer));
        }
    }

    select_resources(&mut selection, environment, output)?;

    for name in resource_names() {
        prompt_resource_details(name, &mut detection, &mut selection, environment, output)?;
    }

    let config = render_project_init_config(&detection, &selection)?;
    preview_and_confirm_write(
        project_root,
        &config,
        selection.include_vite_tls,
        environment,
        output,
    )
}

fn select_resources(
    selection: &mut ProjectInitSelection,
    environment: &impl Environment,
    output: &Output<'_>,
) -> Result<(), ExecuteError> {
    let available = available_resources(selection);
    let choices = available
        .iter()
        .map(|name| Choice::new(resource_label(*name), ""))
        .collect::<Vec<_>>();
    let selected = available
        .iter()
        .enumerate()
        .filter(|(_, name)| selection.resources[*name].selected)
        .map(|(index, _name)| index)
        .collect::<Vec<_>>();
    let chosen = prompt::multiselect(
        environment,
        output,
        "Select Project resources",
        &choices,
        &selected,
    )?;
    for (index, name) in available.iter().enumerate() {
        if let Some(resource) = selection.resources.get_mut(name) {
            resource.selected = chosen.contains(&index);
        }
    }

    Ok(())
}

fn prompt_resource_details(
    name: ProjectInitResourceName,
    detection: &mut ProjectInitDetection,
    selection: &mut ProjectInitSelection,
    environment: &impl Environment,
    output: &Output<'_>,
) -> Result<(), ExecuteError> {
    let Some(resource) = selection
        .resources
        .get_mut(&name)
        .filter(|resource| resource.selected)
    else {
        return Ok(());
    };
    let label = resource_label(name);
    resource.track = prompt::text(
        environment,
        output,
        &format!("{label} track"),
        &resource.track,
        Some(Arc::new(validate_track)),
    )?;

    if name == ProjectInitResourceName::Mailpit {
        return Ok(());
    }
    let answer = prompt::text(
        environment,
        output,
        &format!("{label} allocations"),
        &resource.allocations.join(","),
        Some(Arc::new(validate_allocations)),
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

fn resource_names() -> [ProjectInitResourceName; 5] {
    [
        ProjectInitResourceName::Mysql,
        ProjectInitResourceName::Postgres,
        ProjectInitResourceName::Redis,
        ProjectInitResourceName::Mailpit,
        ProjectInitResourceName::Rustfs,
    ]
}

fn available_resources(selection: &ProjectInitSelection) -> Vec<ProjectInitResourceName> {
    resource_names()
        .into_iter()
        .filter(|name| selection.resources.contains_key(name))
        .collect()
}

fn resource_label(name: ProjectInitResourceName) -> &'static str {
    match name {
        ProjectInitResourceName::Mailpit => "Mailpit",
        ProjectInitResourceName::Mysql => "MySQL",
        ProjectInitResourceName::Postgres => "Postgres",
        ProjectInitResourceName::Redis => "Redis",
        ProjectInitResourceName::Rustfs => "RustFS/S3",
    }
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
        } else if output.surface().decorated() {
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
