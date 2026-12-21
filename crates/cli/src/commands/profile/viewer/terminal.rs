use std::collections::HashMap;
use std::io;

use console::{measure_text_width, truncate_str};

use super::{Metric, Report, clean};
use crate::error::ExecuteResult;
use crate::output::{CommandContext, Line, Output, Table};
use crate::prompt;

const PAGE_SIZE: usize = 10;

enum View {
    Functions,
    Related(usize),
    Timeline,
    Flame,
    Events,
}

struct Selection {
    view: View,
    metric: usize,
    page: usize,
    visible: Vec<bool>,
    filter: String,
    inclusive: bool,
}

impl Report {
    /// Each choice appends a durable result in scrollback. Even with a terminal
    /// on stdin and stderr, piping stdout must never start a conversation.
    pub(in super::super) fn render(&self, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
        let functions = &self.analysis.functions;
        let mut selection = Selection {
            view: View::Functions,
            metric: self.wall,
            page: 0,
            visible: vec![true; functions.len()],
            filter: String::new(),
            inclusive: false,
        };
        let wall = &self.analysis.metrics[self.wall];
        context.out.section(&format!(
            "Profile   {}   {} calls   {} functions",
            wall.display(wall.last),
            self.analysis.metadata.recorded_call_count,
            functions.len()
        ))?;
        context.out.detail(
            Line::from("Recorded  ").text(self.analysis.metadata.enabled_metrics.join(", ")),
        )?;
        if let Some(warning) = self.analysis.timing_warning {
            context.err.warning(warning)?;
        }
        let aggregate_only = self.events.is_empty();
        if aggregate_only {
            context.out.detail("Large report. Function totals and metrics are available without individual calls or events.")?;
        }
        self.draw(&mut context.out, &mut selection)?;
        if !context.interactive || !context.out.surface.decorated {
            if functions.len() > PAGE_SIZE {
                context
                    .out
                    .detail("Use --json for the full function list.")?;
            }
            return Ok(());
        }

        loop {
            if aggregate_only {
                context.err.detail(
                    "2 Functions   5 Metrics   7 Metadata   /search   n/p page   ? help   q done",
                )?;
            } else {
                context.err.detail(
                    "2 Functions   3 Timeline   4 Flame   5 Metrics   6 Events   7 Metadata",
                )?;
                context.err.detail(
                    "/search   #function   @call   metric key   n/p page   ? help   q done",
                )?;
            }
            let input = prompt::text(context, "Explore report", "q", |_| Ok(()))?;
            let command = input.as_str();
            let mut page = 0;
            match command {
                "q" => return Ok(()),
                "3" | "4" | "6" if aggregate_only => {
                    context
                        .err
                        .warning("Per-call views are unavailable for this large report.")?;
                    continue;
                }
                "?" => {
                    context.err.detail(
                        "Use /text to filter names, #12 for callers and callees, or / to clear.",
                    )?;
                    if !aggregate_only {
                        context.err.detail("Use @12 for call 12 and both events.")?;
                    }
                    context
                        .err
                        .detail("Enter a recorded key such as zm to change metric.")?;
                    context
                        .err
                        .detail("Use n or p to page, or g42 to jump to page 42.")?;
                    context
                        .err
                        .detail("Use s to switch self/inclusive order and r to reveal metadata.")?;
                    continue;
                }
                "r" => {
                    if prompt::confirm(
                        context,
                        "Reveal private report details in terminal history?",
                        false,
                    )? {
                        self.metadata(&mut context.out, true)?;
                    }
                    continue;
                }
                command if command.starts_with('@') => {
                    if let Some(id) = parse_index(&command[1..], self.calls.len()) {
                        self.inspect(&mut context.out, id)?;
                    } else {
                        context.err.warning("No such call.")?;
                    }
                    continue;
                }
                "n" => page = selection.page + 1,
                "p" => page = selection.page.saturating_sub(1),
                command if command.starts_with('g') => {
                    let Some(target) = command[1..]
                        .parse::<usize>()
                        .ok()
                        .and_then(|page| page.checked_sub(1))
                    else {
                        context
                            .err
                            .warning("Enter a page number, for example g42.")?;
                        continue;
                    };
                    page = target;
                }
                "2" => selection.view = View::Functions,
                "3" => selection.view = View::Timeline,
                "4" => selection.view = View::Flame,
                "5" => {
                    self.metrics(&mut context.out)?;
                    continue;
                }
                "6" => selection.view = View::Events,
                "7" => {
                    self.metadata(&mut context.out, false)?;
                    continue;
                }
                "s" => {
                    selection.inclusive = !selection.inclusive;
                    selection.view = View::Functions;
                }
                command if command.starts_with('/') => {
                    let query = command[1..].to_lowercase();
                    selection.filter = clean(&query);
                    selection.visible = functions
                        .iter()
                        .map(|function| function.name.to_lowercase().contains(&query))
                        .collect();
                    selection.view = View::Functions;
                }
                command if command.starts_with('#') => {
                    let Some(id) = parse_index(&command[1..], functions.len()) else {
                        context.err.warning("No such function.")?;
                        continue;
                    };
                    selection.visible.fill(false);
                    selection.visible[id] = true;
                    selection.filter = format!("#{id} {}", functions[id].name);
                    selection.view = View::Related(id);
                }
                key => {
                    let Some(column) = self
                        .analysis
                        .metrics
                        .iter()
                        .position(|metric| metric.key == key)
                    else {
                        context
                            .err
                            .warning("Unknown action or unrecorded metric. Use ? for help.")?;
                        continue;
                    };
                    selection.metric = column;
                }
            }
            selection.page = page;
            self.draw(&mut context.out, &mut selection)?;
        }
    }

    fn draw(&self, out: &mut Output<'_>, selection: &mut Selection) -> ExecuteResult<()> {
        let column = selection.metric;
        let metric = &self.analysis.metrics[column];
        let functions = &self.analysis.functions;
        // Keep identifiers in the table so a compact name always has a
        // route to the full, sanitized function name and its callers.
        let reserved = match selection.view {
            View::Functions | View::Events => 51,
            View::Related(_) => 39,
            View::Timeline | View::Flame => 61,
        };
        let width = if out.surface.decorated {
            out.surface.width.saturating_sub(reserved).max(14)
        } else {
            usize::MAX
        };
        let name = |id: usize| {
            let name = functions[id].name.as_str();
            if measure_text_width(name) <= width {
                return name.to_owned();
            }
            let leaf = name.rsplit('\\').next().unwrap_or(name);
            truncate_str(leaf, width, "…").into_owned()
        };
        let mut paths = Vec::new();
        let (title, mut table, rows): (_, _, Vec<usize>) = match selection.view {
            View::Functions => {
                let mut rows = (0..functions.len())
                    .filter(|id| selection.visible[*id])
                    .collect::<Vec<_>>();
                let cost = |id: usize| {
                    let cost = &functions[id].costs[column];
                    if selection.inclusive {
                        cost.inclusive
                    } else {
                        cost.self_cost
                    }
                    .abs()
                };
                rows.sort_by(|left, right| cost(*right).total_cmp(&cost(*left)));
                (
                    if selection.inclusive {
                        "Functions by inclusive cost"
                    } else {
                        "Functions by self cost"
                    },
                    Table::new(&["#", "Function", "Calls", "Inclusive", "Self", "Self wt"]),
                    rows,
                )
            }
            View::Related(selected) => {
                let callers = &functions[selected].callers;
                let mut rows = (0..functions.len())
                    .filter(|id| {
                        callers.contains_key(id) || functions[*id].callers.contains_key(&selected)
                    })
                    .collect::<Vec<_>>();
                rows.sort_by_key(|id| {
                    std::cmp::Reverse(
                        callers.get(id).copied().unwrap_or(0)
                            + functions[*id].callers.get(&selected).copied().unwrap_or(0),
                    )
                });
                (
                    "Callers and callees",
                    Table::new(&["#", "Function", "Calls in", "Calls out"]),
                    rows,
                )
            }
            View::Timeline => (
                "Timeline",
                Table::new(&["@", "Function", "Depth", "Start", "End", "Incl.", "Self"]),
                (0..self.calls.len())
                    .filter(|index| selection.visible[self.calls[*index].function])
                    .collect(),
            ),
            View::Flame => {
                paths = self.paths(column);
                (
                    "Flame paths by wall time",
                    Table::new(&["@", "Parent", "Function", "Calls", "Inclusive", "Wall span"]),
                    (0..paths.len())
                        .filter(|index| selection.visible[paths[*index].function])
                        .collect(),
                )
            }
            View::Events => (
                "Events",
                Table::new(&[
                    "Event",
                    "@",
                    "Boundary",
                    "Depth",
                    "#",
                    "Function",
                    "Cumulative",
                ]),
                (0..self.events.len())
                    .filter(|index| {
                        selection.visible[self.calls[self.events[*index].call].function]
                    })
                    .collect(),
            ),
        };
        let pages = rows.len().div_ceil(PAGE_SIZE).max(1);
        selection.page = selection.page.min(pages - 1);
        let page = selection.page;
        out.section(&format!(
            "{title}   {} ({})   page {}/{}",
            metric.key,
            metric.unit,
            page + 1,
            pages
        ))?;
        if !selection.filter.is_empty() {
            out.detail(Line::field("Filter  ", &selection.filter).text("   / clears"))?;
        }
        if rows.is_empty() {
            return Ok(out.detail("No matches.")?);
        }
        for &id in rows.iter().skip(page * PAGE_SIZE).take(PAGE_SIZE) {
            match selection.view {
                View::Functions => {
                    let function = &functions[id];
                    let cost = &function.costs[column];
                    table.row(vec![
                        id.to_string().into(),
                        name(id).into(),
                        function.calls.to_string().into(),
                        metric.display(cost.inclusive).into(),
                        Line::default().value(metric.display(cost.self_cost)),
                        format!("{:.1}%", function.self_wall_percent).into(),
                    ]);
                    if function.max_recursion > 0 {
                        table.detail(Line::field("Max recursion  ", function.max_recursion));
                    }
                }
                View::Related(selected) => {
                    let count =
                        |calls: Option<&usize>| calls.map_or_else(|| "–".into(), usize::to_string);
                    table.row(vec![
                        id.to_string().into(),
                        name(id).into(),
                        count(functions[selected].callers.get(&id)).into(),
                        count(functions[id].callers.get(&selected)).into(),
                    ]);
                }
                View::Timeline => {
                    let call = &self.calls[id];
                    let wall = &self.analysis.metrics[self.wall];
                    table.row(vec![
                        id.to_string().into(),
                        name(call.function).into(),
                        call.depth.to_string().into(),
                        wall.display(self.events[call.start].readings[self.wall])
                            .into(),
                        wall.display(self.events[call.end].readings[self.wall])
                            .into(),
                        metric.display(self.inclusive(id, column)).into(),
                        Line::default().value(metric.display(call.self_cost[column])),
                    ]);
                }
                View::Flame => {
                    let path = &paths[id];
                    table.row(vec![
                        path.example.to_string().into(),
                        path.parent
                            .map(|parent| format!("@{}", paths[parent].example))
                            .unwrap_or_else(|| "Root".to_owned())
                            .into(),
                        name(path.function).into(),
                        path.calls.to_string().into(),
                        metric.display(path.inclusive).into(),
                        Line::default().value(path.bar(self.analysis.metrics[self.wall].last)),
                    ]);
                }
                View::Events => {
                    let event = &self.events[id];
                    let call = &self.calls[event.call];
                    table.row(vec![
                        id.to_string().into(),
                        event.call.to_string().into(),
                        if call.start == id { "Enter" } else { "Exit" }.into(),
                        call.depth.to_string().into(),
                        call.function.to_string().into(),
                        name(call.function).into(),
                        Line::default().value(event.readings[column].to_string()),
                    ]);
                }
            }
        }
        out.table(table)?;
        if matches!(selection.view, View::Flame) {
            out.detail("Each row merges one stack path. @ opens an example call.")?;
        } else if matches!(selection.view, View::Related(_)) {
            out.detail("Calls in come from a caller. Calls out go to a callee.")?;
        }
        Ok(())
    }

    fn inclusive(&self, call: usize, column: usize) -> f64 {
        let call = &self.calls[call];
        self.events[call.end].readings[column] - self.events[call.start].readings[column]
    }

    fn inspect(&self, out: &mut Output<'_>, id: usize) -> io::Result<()> {
        let call = &self.calls[id];
        out.section(&format!(
            "Call @{id}   depth {}   events {} to {}",
            call.depth, call.start, call.end
        ))?;
        let mut stack = Vec::new();
        let mut cursor = Some(id);
        while let Some(index) = cursor {
            stack.push(index);
            cursor = self.calls[index].parent;
        }
        for index in stack.into_iter().rev() {
            let function = self.calls[index].function;
            out.detail(Line::field(
                &format!("@{index}   #{function}  "),
                &self.analysis.functions[function].name,
            ))?;
        }
        let mut table = Table::new(&["Metric", "Unit", "Enter", "Exit", "Inclusive", "Self"]);
        for (column, metric) in self.analysis.metrics.iter().enumerate() {
            table.row(vec![
                metric.key.into(),
                metric.unit.into(),
                self.events[call.start].readings[column].to_string().into(),
                self.events[call.end].readings[column].to_string().into(),
                delta(self.inclusive(id, column)).into(),
                delta(call.self_cost[column]).into(),
            ]);
        }
        out.table(table)
    }

    fn metrics(&self, out: &mut Output<'_>) -> io::Result<()> {
        out.section("Recorded metrics   cumulative changes")?;
        let mut table = Table::new(&["Key", "Metric", "Min", "Max", "Last"]);
        for metric in &self.analysis.metrics {
            let label = if metric.name.contains(metric.unit) {
                metric.name.to_owned()
            } else {
                let unit = if metric.unit == "definitions" {
                    "defs"
                } else {
                    metric.unit
                };
                format!("{} ({unit})", metric.name)
            };
            table.row(vec![
                Line::default().value(metric.key),
                label.into(),
                metric.minimum.to_string().into(),
                metric.maximum.to_string().into(),
                metric.last.to_string().into(),
            ]);
        }
        out.table(table)?;
        out.detail("Extrema are observed at call boundaries.")?;
        if !self.analysis.unrecorded_metrics.is_empty() {
            out.detail(
                Line::from("Not recorded  ").text(self.analysis.unrecorded_metrics.join(", ")),
            )?;
        }
        if !self.analysis.unavailable_metrics.is_empty() {
            out.detail(
                Line::from("Unavailable on this platform  ")
                    .text(self.analysis.unavailable_metrics.join(", ")),
            )?;
        }
        Ok(())
    }

    fn metadata(&self, out: &mut Output<'_>, reveal: bool) -> ExecuteResult<()> {
        let metadata = if reveal {
            &self.private
        } else {
            &self.analysis.metadata
        };
        let fields = serde_json::to_value(metadata)?;
        out.section("SPX metadata")?;
        for (key, value) in fields
            .as_object()
            .expect("metadata serializes as an object")
        {
            let text = match value.as_str() {
                Some(text) => clean(text),
                None if key == "enabled_metrics" => metadata.enabled_metrics.join(", "),
                None => value.to_string(),
            };
            out.detail(Line::from(format!("{key:<24} ")).text(text))?;
        }
        out.detail("exec_ts is in Unix seconds. SPX 0.4.22 stores wall_time_ms in microseconds and peak_memory_usage as bytes at close.")?;
        if !reveal {
            out.detail("Use r to reveal private details.")?;
        }
        Ok(())
    }
}

fn parse_index(value: &str, len: usize) -> Option<usize> {
    value.parse().ok().filter(|index| *index < len)
}

impl Metric {
    fn display(&self, value: f64) -> String {
        match self.unit {
            "ns" if value.abs() >= 1_000_000. => format!("{:.2} ms", value / 1_000_000.),
            "ns" if value.abs() >= 1_000. => format!("{:.2} us", value / 1_000.),
            "ns" => format!("{value:.0} ns"),
            _ => delta(value),
        }
    }
}

fn delta(value: f64) -> String {
    format!("{value:+.4}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

struct Path {
    function: usize,
    parent: Option<usize>,
    example: usize,
    calls: usize,
    inclusive: f64,
    wall: f64,
    left: f64,
    children_width: f64,
}

impl Report {
    fn paths(&self, column: usize) -> Vec<Path> {
        // First visits put parents before children. Subsequent visits with the
        // same function and fully merged parent contribute to the same bar.
        let mut ids = HashMap::new();
        let mut parents = Vec::new();
        let mut paths = Vec::<Path>::new();
        for (example, call) in self.calls.iter().enumerate() {
            parents.truncate(call.depth);
            let parent = parents.last().copied();
            let id = *ids.entry((parent, call.function)).or_insert_with(|| {
                paths.push(Path {
                    function: call.function,
                    parent,
                    example,
                    calls: 0,
                    inclusive: 0.,
                    wall: 0.,
                    left: 0.,
                    children_width: 0.,
                });
                paths.len() - 1
            });
            parents.push(id);
            paths[id].calls += 1;
            paths[id].inclusive += self.inclusive(example, column);
            paths[id].wall += self.inclusive(example, self.wall);
        }

        let mut root_width = 0.;
        for index in 0..paths.len() {
            let width = paths[index].wall;
            paths[index].left = if let Some(parent) = paths[index].parent {
                let start = paths[parent].left + paths[parent].children_width;
                paths[parent].children_width += width;
                start
            } else {
                root_width += width;
                root_width - width
            };
        }
        paths
    }
}

impl Path {
    fn bar(&self, total: f64) -> String {
        const WIDTH: usize = 18;
        if total <= 0. || self.wall <= 0. {
            return String::new();
        }
        let scale = WIDTH as f64 / total;
        let start = (self.left * scale).floor() as usize;
        let end = ((self.left + self.wall) * scale).ceil() as usize;
        format!(
            "{}{}",
            " ".repeat(start.min(WIDTH)),
            "█".repeat(end.saturating_sub(start).min(WIDTH))
        )
    }
}
