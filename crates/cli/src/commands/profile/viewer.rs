//! Local reader for SPX 0.4.22 full reports. Only the redacted summary and
//! aggregate analysis cross the JSON boundary. The trace stays in the viewer.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read};

use camino::Utf8Path;
use flate2::read::MultiGzDecoder;
use protocol::ProfileMetrics;
use serde::{Deserialize, Serialize};

use crate::error::ExecuteResult;
use crate::output::{CommandContext, Line, Table};

pub(super) use terminal::browse;

mod terminal;

// SPX's dictionary and stack limits. Bound expanded bytes independently
// from the amount of per-call history retained for interactive navigation.
const MAX_FUNCTIONS: usize = 65_536;
const MAX_DEPTH: usize = 2_048;
const MAX_METADATA: u64 = 128 * 1024;
const MAX_STREAM: u64 = 256 * 1024 * 1024;
const MAX_LINE: u64 = 32 * 1024;
const MAX_CALLS: usize = 1_000_000;
const MAX_READINGS: usize = 12_000_000;
const HIDDEN: &str = "[redacted]";

#[derive(Debug, Clone, Serialize)]
pub(super) struct Summary {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) wall_time_us: u64,
    pub(super) memory_at_close_bytes: u64,
    pub(super) calls: u64,
    pub(super) timestamp: u64,
    pub(super) enabled_metrics: Vec<String>,
}

#[derive(Deserialize, Serialize, Clone)]
struct Metadata {
    key: String,
    exec_ts: u64,
    host_name: String,
    process_pid: u64,
    process_tid: u64,
    process_pwd: String,
    cli: u8,
    cli_command_line: String,
    http_request_uri: String,
    http_method: String,
    http_host: String,
    custom_metadata_str: Option<String>,
    wall_time_ms: u64,
    peak_memory_usage: u64,
    called_function_count: usize,
    call_count: u64,
    recorded_call_count: usize,
    enabled_metrics: Vec<String>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn report_file(path: &Utf8Path) -> io::Result<impl Read + use<>> {
    if !pv_fs::path_is_file(path).map_err(|error| error.source)? {
        return Err(invalid("Missing SPX report file"));
    }
    pv_fs::open_file(path).map_err(|error| error.source)
}

fn clean(value: &str) -> String {
    value.replace(
        |character: char| character.is_control() || matches!(character,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'),
        "�",
    )
}

fn function_label(name: &str) -> String {
    // SPX embeds absolute script paths in closures and anonymous classes too.
    let name = name.split(['?', '#']).next().unwrap_or_default();
    match name.rsplit_once('/') {
        Some((_, basename)) if name.starts_with("{closure:") => {
            format!("{{closure:[path]/{}", clean(basename))
        }
        Some((_, basename)) => format!("[path]/{}", clean(basename)),
        None => clean(name),
    }
}

impl Metadata {
    fn load(path: &Utf8Path) -> io::Result<Self> {
        let mut reader = BufReader::new(report_file(path)?).take(MAX_METADATA + 1);
        let metadata: Self = serde_json::from_reader(&mut reader)
            .map_err(|_| invalid("Invalid SPX report metadata"))?;
        if reader.limit() == 0
            || path.file_stem() != Some(metadata.key.as_str())
            || metadata.cli > 1
            || metadata.called_function_count > MAX_FUNCTIONS
            || metadata.recorded_call_count as u64 > metadata.call_count
            || metadata.called_function_count > metadata.recorded_call_count
        {
            return Err(invalid("Invalid SPX report metadata"));
        }

        let keys = &metadata.enabled_metrics;
        if !keys.iter().any(|key| key == "wt")
            || !keys.iter().any(|key| key == "zm")
            || keys
                .iter()
                .enumerate()
                .any(|(index, key)| Metric::new(key).is_none() || keys[..index].contains(key))
        {
            return Err(invalid("Invalid SPX report metrics"));
        }
        Ok(metadata)
    }

    fn redacted(mut self) -> Self {
        // SPX embeds the machine name (sometimes a private IP) in CLI keys.
        // Keep the Project's HTTP host separate from the machine's identity.
        if !matches!(self.host_name.as_str(), "" | "n/a") {
            self.key = self
                .key
                .replace(&format!("-{}-", self.host_name), &format!("-{HIDDEN}-"));
        }
        for text in [
            &mut self.host_name,
            &mut self.process_pwd,
            &mut self.cli_command_line,
        ]
        .into_iter()
        .chain(&mut self.custom_metadata_str)
        {
            if !matches!(text.as_str(), "" | "n/a") {
                *text = HIDDEN.to_owned();
            }
        }
        self.http_request_uri = match self.http_request_uri.split(['?', '#']).next() {
            Some(path) if path.starts_with('/') || matches!(path, "n/a" | "" | "*") => clean(path),
            _ => HIDDEN.to_owned(),
        };
        for text in [&mut self.key, &mut self.http_method, &mut self.http_host] {
            if text != "n/a" && text.contains(['/', '?', '#', '@']) {
                *text = HIDDEN.to_owned();
            } else {
                *text = clean(text);
            }
        }
        self
    }
}

pub(super) fn summary(metadata_path: &Utf8Path) -> ExecuteResult<Summary> {
    let metadata = Metadata::load(metadata_path)?.redacted();
    let (method, path) = if metadata.cli == 1 {
        ("CLI".to_owned(), HIDDEN.to_owned())
    } else {
        (metadata.http_method, metadata.http_request_uri)
    };
    Ok(Summary {
        method,
        path,
        // Despite the field names, 0.4.22 writes microseconds and *current*
        // Zend memory at finalization. Raw metadata retains the original keys.
        wall_time_us: metadata.wall_time_ms,
        memory_at_close_bytes: metadata.peak_memory_usage,
        calls: metadata.recorded_call_count as u64,
        timestamp: metadata.exec_ts,
        enabled_metrics: metadata.enabled_metrics,
    })
}

#[derive(Serialize)]
pub(super) struct Analysis {
    metadata: Metadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    timing_warning: Option<&'static str>,
    metrics: Vec<Metric>,
    unrecorded_metrics: Vec<&'static str>,
    unavailable_metrics: Vec<&'static str>,
    functions: Vec<Function>,
}

#[derive(Serialize)]
struct Metric {
    key: &'static str,
    name: &'static str,
    unit: &'static str,
    minimum: f64,
    maximum: f64,
    last: f64,
}

// Reports can be inspected on a different platform than the one that
// recorded them. Decode every known key, independent of host support.
const METRICS: &[(&str, &str, &str)] = &[
    ("wt", "Wall time", "ns"),
    ("ct", "Thread CPU time", "ns"),
    ("it", "Off CPU", "ns"),
    ("zm", "Live Zend memory", "bytes"),
    ("zmac", "Zend allocations", "blocks"),
    ("zmab", "Zend bytes allocated", "bytes"),
    ("zmfc", "Zend frees", "blocks"),
    ("zmfb", "Zend bytes freed", "bytes"),
    ("zgr", "GC runs", "runs"),
    ("zgb", "GC roots buffered", "roots"),
    ("zgc", "GC cycles collected", "cycles"),
    ("zif", "Included files", "files"),
    ("zil", "Included lines", "lines"),
    ("zuc", "User classes", "classes"),
    ("zuf", "User functions", "definitions"),
    ("zuo", "User opcodes", "opcodes"),
    ("zo", "Live objects", "objects"),
    ("ze", "PHP errors", "errors"),
    ("mor", "Anonymous RSS", "bytes"),
    ("io", "Logical I/O", "bytes"),
    ("ior", "Read", "bytes"),
    ("iow", "Written", "bytes"),
];

impl Metric {
    fn new(key: &str) -> Option<Self> {
        let &(key, name, unit) = METRICS.iter().find(|item| item.0 == key)?;
        Some(Self {
            key,
            name,
            unit,
            minimum: 0.,
            maximum: 0.,
            last: 0.,
        })
    }

    fn observe(&mut self, value: f64, first: bool) -> io::Result<()> {
        if self.key == "wt" && value < self.last {
            return Err(invalid("SPX wall time went backwards"));
        }
        self.last = value;
        if first {
            self.minimum = value;
            self.maximum = value;
        } else {
            self.minimum = self.minimum.min(value);
            self.maximum = self.maximum.max(value);
        }
        Ok(())
    }
}

#[derive(Default, Serialize)]
struct Function {
    id: usize,
    name: String,
    calls: usize,
    max_recursion: usize,
    self_wall_percent: f64,
    // Caller function id -> number of direct calls. Top-level spans have no caller.
    callers: BTreeMap<usize, usize>,
    costs: Vec<Cost>,
}

#[derive(Serialize)]
struct Cost {
    metric: &'static str,
    inclusive: f64,
    self_cost: f64,
}

struct Event {
    call: usize,
    readings: Box<[f64]>,
}

struct Call {
    function: usize,
    parent: Option<usize>,
    depth: usize,
    start: usize,
    end: usize,
    self_cost: Box<[f64]>,
}

pub(super) struct Report {
    analysis: Analysis,
    private: Metadata,
    wall: usize,
    calls: Vec<Call>,
    events: Vec<Event>,
}

pub(super) fn analysis(metadata_path: &Utf8Path) -> ExecuteResult<Analysis> {
    Ok(decode(metadata_path, false)?.analysis)
}

pub(super) fn read(metadata_path: &Utf8Path) -> ExecuteResult<Report> {
    decode(metadata_path, true)
}

fn decode(metadata_path: &Utf8Path, retain_events: bool) -> ExecuteResult<Report> {
    let metadata = Metadata::load(metadata_path)?;
    let count = metadata.recorded_call_count;
    let keys = &metadata.enabled_metrics;
    if count == 0 {
        return Err(invalid("SPX report contains no calls").into());
    }
    let event_count = count
        .checked_mul(2)
        .ok_or_else(|| invalid("Invalid SPX call count"))?;
    let retain_events =
        retain_events && count <= MAX_CALLS && event_count * keys.len() <= MAX_READINGS;

    // The sibling is determined by the selected file, never by report contents.
    let file = report_file(&metadata_path.with_extension("txt.gz"))?;
    let mut reader = BufReader::new(MultiGzDecoder::new(file).take(MAX_STREAM + 1));
    let mut buffer = String::new();
    if line(&mut reader, &mut buffer)? != "[events]" {
        return Err(invalid("Missing SPX events").into());
    }
    let mut metrics = keys
        .iter()
        .map(|key| Metric::new(key).expect("validated SPX metric"))
        .collect::<Vec<_>>();
    let mut functions = (0..metadata.called_function_count)
        .map(|id| Function {
            id,
            costs: metrics
                .iter()
                .map(|metric| Cost {
                    metric: metric.key,
                    inclusive: 0.,
                    self_cost: 0.,
                })
                .collect(),
            ..Function::default()
        })
        .collect::<Vec<_>>();
    let wall = keys
        .iter()
        .position(|key| key == "wt")
        .expect("validated wall metric");
    let mut calls = Vec::<Call>::new();
    let mut events = Vec::<Event>::new();
    let mut stack = Vec::<usize>::new();
    let mut active = vec![0; functions.len()];

    for index in 0..event_count {
        let row = line(&mut reader, &mut buffer)?;
        let (function_id, entering, readings) = parse_event(row, &mut metrics, index == 0)?;
        let function = functions
            .get_mut(function_id)
            .ok_or_else(|| invalid("Invalid SPX function index"))?;
        let call = if entering {
            if stack.len() == MAX_DEPTH || calls.len() == count {
                return Err(invalid("Invalid SPX call nesting").into());
            }
            let parent = stack.last().copied();
            if let Some(parent) = parent {
                *function.callers.entry(calls[parent].function).or_default() += 1;
            }
            function.calls += 1;
            function.max_recursion = function.max_recursion.max(active[function_id]);
            active[function_id] += 1;
            let call = calls.len();
            calls.push(Call {
                function: function_id,
                parent,
                depth: stack.len(),
                start: events.len(),
                end: 0,
                self_cost: vec![0.; keys.len()].into_boxed_slice(),
            });
            stack.push(call);
            call
        } else {
            let call = stack
                .pop()
                .filter(|call| calls[*call].function == function_id)
                .ok_or_else(|| invalid("Unmatched SPX call exit"))?;
            calls[call].end = index;
            active[function_id] -= 1;
            let start = &events[calls[call].start];
            for (column, cost) in function.costs.iter_mut().enumerate() {
                let inclusive = readings[column] - start.readings[column];
                // A child's inclusive total has already been debited from
                // its parent's self cost, even for recursive calls.
                if let Some(parent) = calls[call].parent {
                    calls[parent].self_cost[column] -= inclusive;
                }
                calls[call].self_cost[column] += inclusive;
                cost.self_cost += calls[call].self_cost[column];
                if active[function_id] == 0 {
                    cost.inclusive += inclusive;
                }
            }
            // For JSON and large reports, keep only the open stack.
            // Once aggregated, both boundary readings can be dropped.
            if !retain_events {
                calls.pop();
                events.pop();
                continue;
            }
            call
        };
        events.push(Event { call, readings });
    }

    if !stack.is_empty() || line(&mut reader, &mut buffer)? != "[functions]" {
        return Err(invalid("Incomplete SPX event stream").into());
    }
    for function in &mut functions {
        function.name = function_label(line(&mut reader, &mut buffer)?);
        if function.name.is_empty() || function.calls == 0 {
            return Err(invalid("Invalid SPX function dictionary").into());
        }
        if metrics[wall].last > 0. {
            function.self_wall_percent = 100. * function.costs[wall].self_cost / metrics[wall].last;
        }
    }
    // Force validation of the gzip trailer, even when every expected row was present.
    if !reader.fill_buf()?.is_empty() || reader.get_ref().limit() == 0 {
        return Err(invalid("Unexpected data after SPX dictionary").into());
    }

    // Before the thread-clock fix, concurrent requests could overcorrect
    // process CPU time. Preserve all readings, including those below zero.
    let timing_warning = metrics
        .iter()
        .any(|metric| metric.key == "ct" && metric.minimum < 0.)
        .then_some("SPX recorded negative CPU time. An older process clock or a damaged report can cause this. Timing estimates are unreliable. Repeat this request or command in isolation and compare wall time with profiling off.");
    let available = ProfileMetrics::All.keys();
    let (unrecorded_metrics, unavailable_metrics) = METRICS
        .iter()
        .map(|&(key, _, _)| key)
        .filter(|key| !keys.iter().any(|recorded| recorded == key))
        .partition(|key| available.split(',').any(|available| available == *key));
    Ok(Report {
        analysis: Analysis {
            metadata: metadata.clone().redacted(),
            timing_warning,
            metrics,
            unrecorded_metrics,
            unavailable_metrics,
            functions,
        },
        private: metadata,
        wall,
        calls,
        events,
    })
}

fn parse_event(
    row: &str,
    metrics: &mut [Metric],
    first: bool,
) -> io::Result<(usize, bool, Box<[f64]>)> {
    let mut fields = row.split_ascii_whitespace();
    let function = fields
        .next()
        .and_then(|field| field.parse().ok())
        .ok_or_else(|| invalid("Invalid SPX function index"))?;
    let entering = match fields.next() {
        Some("1") => true,
        Some("0") => false,
        _ => return Err(invalid("Invalid SPX call boundary")),
    };
    let mut readings = Vec::with_capacity(metrics.len());
    for metric in metrics {
        let value = fields
            .next()
            .and_then(|field| field.parse::<f64>().ok())
            .filter(|value| value.abs() <= u64::MAX as f64)
            .ok_or_else(|| invalid("Invalid SPX measurement"))?;
        metric.observe(value, first)?;
        readings.push(value);
    }
    if fields.next().is_some() {
        return Err(invalid("Unexpected SPX measurement"));
    }
    Ok((function, entering, readings.into_boxed_slice()))
}

fn line<'a>(reader: &mut impl BufRead, buffer: &'a mut String) -> io::Result<&'a str> {
    buffer.clear();
    reader.take(MAX_LINE).read_line(buffer)?;
    buffer
        .strip_suffix('\n')
        .ok_or_else(|| invalid("Truncated or oversized SPX row"))
}

impl Report {
    fn inclusive(&self, call: usize, column: usize) -> f64 {
        let call = &self.calls[call];
        self.events[call.end].readings[column] - self.events[call.start].readings[column]
    }
}

impl Metric {
    fn display(&self, value: f64) -> String {
        match self.unit {
            "ns" if value.abs() >= 1_000_000. => format!("{:.2} ms", value / 1_000_000.),
            "ns" if value.abs() >= 1_000. => format!("{:.2} us", value / 1_000.),
            "ns" => format!("{value:.0} ns"),
            "bytes" if value.abs() >= 1_048_576. => format!("{:+.2} MiB", value / 1_048_576.),
            "bytes" if value.abs() >= 1024. => format!("{:+.2} KiB", value / 1024.),
            "bytes" => format!("{value:+} B"),
            _ => format!("{value:+}"),
        }
    }
}

impl Analysis {
    /// Redirected reports only need the aggregates. Never retain the whole call trace here.
    pub(super) fn render(&self, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
        const LIMIT: usize = 10;
        let wall = self
            .metrics
            .iter()
            .position(|metric| metric.key == "wt")
            .expect("validated wall time");
        let metric = &self.metrics[wall];
        let count = self.metadata.recorded_call_count;
        context.out.section(&format!(
            "Profile   {}   {count} calls   {} functions",
            metric.display(metric.last),
            self.functions.len()
        ))?;
        context
            .out
            .detail(Line::from("Recorded  ").text(self.metadata.enabled_metrics.join(", ")))?;
        if let Some(warning) = self.timing_warning {
            context.err.warning(warning)?;
        }
        if count > MAX_CALLS || count * 2 * self.metrics.len() > MAX_READINGS {
            context.out.detail("Large report. Function totals and metrics are available without individual calls or events.")?;
        }
        context.out.section(&format!(
            "Functions by self cost   wt (ns)   page 1/{}",
            self.functions.len().div_ceil(LIMIT)
        ))?;
        let mut functions = self.functions.iter().collect::<Vec<_>>();
        functions.sort_by(|a, b| b.costs[wall].self_cost.total_cmp(&a.costs[wall].self_cost));
        let mut table = Table::new(&["#", "Function", "Calls", "Inclusive", "Self", "Self wt"]);
        for function in functions.into_iter().take(LIMIT) {
            let cost = &function.costs[wall];
            table.row(vec![
                function.id.to_string().into(),
                function.name.clone().into(),
                function.calls.to_string().into(),
                metric.display(cost.inclusive).into(),
                Line::default().value(metric.display(cost.self_cost)),
                format!("{:.1}%", function.self_wall_percent).into(),
            ]);
            if function.max_recursion > 0 {
                table.detail(Line::field("Max recursion  ", function.max_recursion));
            }
        }
        context.out.table(table)?;
        if self.functions.len() > LIMIT {
            context
                .out
                .detail("Use --json for the full function list.")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
