//! A chronological call chart and a bottom-up drawing of merged stack paths.
//! Width shows wall time, and each row is one level of the call stack.

use ratatui::layout::Constraint::{Fill, Length, Min};
use ratatui::prelude::*;
use ratatui::widgets::{Sparkline, SparklineBar};

use super::model::{Detail, Flames};
use super::render::{
    BASE, BLUE, BRIGHT, GOLD, MINT, MUTED, PANEL, PINK, inset, name, row, rule, stat, visible,
};

const COLORS: [(Color, Color); 5] = [
    (Color::from_u32(0x293a53), BLUE),
    (Color::from_u32(0x255654), Color::from_u32(0xabeeea)),
    (Color::from_u32(0x483b61), Color::from_u32(0xe2d4ff)),
    (Color::from_u32(0x31516b), Color::from_u32(0xd8eeff)),
    (Color::from_u32(0x66462d), Color::from_u32(0xffdbad)),
];

struct Graph<'a> {
    detail: &'a Detail,
    merged: Option<&'a Flames>,
    selected: usize,
    start: f64,
    span: f64,
}

impl<'a> Graph<'a> {
    fn new(detail: &'a Detail, flame: bool, zoom: f64) -> Self {
        let merged = flame.then(|| detail.flames());
        let selected = merged.map_or(detail.call, |paths| paths.by_call[detail.call]);
        let duration = detail.report.analysis.metrics[detail.report.wall]
            .last
            .max(1.);
        let span = duration / zoom;
        let mut graph = Self {
            detail,
            merged,
            selected,
            start: 0.,
            span,
        };
        let (left, right) = graph.bounds(selected);
        graph.start = ((left + right - span) / 2.).clamp(0., duration - span);
        graph
    }

    fn levels(&self) -> &[Vec<usize>] {
        self.merged
            .map_or(&self.detail.levels, |graph| &graph.levels)
    }

    fn bounds(&self, id: usize) -> (f64, f64) {
        if let Some(graph) = self.merged {
            let path = &graph.bars[id];
            (path.left, path.left + path.width)
        } else {
            let report = &self.detail.report;
            let call = &report.calls[id];
            (
                report.events[call.start].readings[report.wall],
                report.events[call.end].readings[report.wall],
            )
        }
    }

    fn draw(&self, frame: &mut Frame<'_>, area: Rect, overview: bool) {
        let [rows, axis] = Layout::vertical([Min(1), Length(1)]).areas(area);
        let levels = self.levels();
        let report = &self.detail.report;
        let focus = report.calls[self.detail.call].depth;
        let count = usize::from(rows.height);
        let first = if overview {
            0
        } else {
            focus
                .saturating_sub(count * 2 / 3)
                .min(levels.len().saturating_sub(count))
        };
        let gutter = if first + count > 100 { 5 } else { 3 };
        for (i, depth) in (first..levels.len()).take(count).enumerate() {
            let y = if self.merged.is_some() {
                rows.height - 1 - i as u16
            } else {
                i as u16
            };
            let line = row(rows, y);
            let [label, track] = Layout::horizontal([Length(gutter), Min(1)]).areas(line);
            let color = if depth == focus { PINK } else { MUTED };
            frame.render_widget(format!("{depth:02}").fg(color), label);
            self.track(frame, track, &levels[depth], depth == focus);
            if overview && depth + 1 == count && focus >= count {
                let (left, right) = self.bounds(self.selected);
                let fraction = (left + right) / (2. * self.span);
                let offset = ((fraction * f64::from(track.width)) as u16).min(track.width - 1);
                frame.render_widget(
                    "◆".fg(BASE).bg(GOLD),
                    Rect::new(track.x + offset, track.y, 1, 1),
                );
            }
        }
        let [_, axis] = Layout::horizontal([Length(gutter), Min(1)]).areas(axis);
        let ticks: u16 = match axis.width {
            116.. => 8,
            78.. => 4,
            _ => 2,
        };
        let duration = report.analysis.metrics[report.wall].last.max(1.);
        let (scale, unit, minimum) = if self.merged.is_some() {
            (duration / 100., "%", 1)
        } else if duration >= 1_000_000. {
            (1_000_000., " ms", 2)
        } else if duration >= 1_000. {
            (1_000., " us", 2)
        } else {
            (1., " ns", 0)
        };
        // Adjacent ticks must stay distinct when zoomed in to a short call.
        let step = self.span / f64::from(ticks) / scale;
        let precision = minimum.max((-step.log10()).ceil() as usize);
        for i in 0..=ticks {
            let value = self.start / scale + f64::from(i) * step;
            let label = format!("{value:.precision$}{unit}");
            let len = label.len() as u16;
            let tick = u32::from(axis.width) * u32::from(i) / u32::from(ticks);
            let pos = (tick as u16)
                .saturating_sub(len / 2)
                .min(axis.width.saturating_sub(len));
            frame.render_widget(label.fg(MUTED), Rect::new(axis.x + pos, axis.y, len, 1));
        }
    }

    fn track(&self, frame: &mut Frame<'_>, area: Rect, ids: &[usize], focus: bool) {
        let report = &self.detail.report;
        // Binary-search this depth at each visible cell's midpoint.
        // Keep even a sub-cell selection visible.
        let at = |x: u16| {
            let t = self.start + self.span * (f64::from(x) + 0.5) / f64::from(area.width);
            if focus {
                let (left, right) = self.bounds(self.selected);
                let center = ((left + right) / 2. - self.start) / self.span;
                if x == ((center * f64::from(area.width)) as u16).min(area.width - 1) {
                    return Some(self.selected);
                }
            }
            let index = ids.partition_point(|&id| self.bounds(id).1 <= t);
            ids.get(index).copied().filter(|&id| self.bounds(id).0 <= t)
        };
        let mut x = 0;
        while x < area.width {
            let id = at(x);
            let start = x;
            x += 1;
            while x < area.width && at(x) == id {
                x += 1;
            }
            let Some(id) = id else {
                continue;
            };
            let active = self.selected == id;
            let call = self.merged.map_or(id, |paths| paths.bars[id].example);
            let function = report.calls[call].function;
            let label = &report.analysis.functions[function].name;
            let (bg, fg) = if active {
                (GOLD, BASE)
            } else {
                COLORS[function % COLORS.len()]
            };
            let width = x - start;
            let block = Rect::new(area.x + start, area.y, width, 1);
            frame
                .buffer_mut()
                .set_style(block, Style::new().bg(bg).fg(fg));
            if width >= 8 {
                let room = width - 1;
                let mut text = name(label, room);
                if text.ends_with('…')
                    && let Some((_, method)) = label.rsplit_once("::")
                {
                    text = name(method, room);
                }
                let (left, right) = self.bounds(id);
                let cost = report.analysis.metrics[report.wall].display(right - left);
                let mut line = Line::from(vec![" ".into(), text.into()]);
                if line.width() + cost.len() + 3 <= usize::from(width) {
                    line.push_span(format!("  {cost}"));
                }
                frame.render_widget(line, block);
            } else if active {
                frame.render_widget("◆".bold(), block);
            } else {
                frame.render_widget("▏".fg(BASE), block);
            }
        }
    }
}

impl Detail {
    pub(super) fn fit(&mut self, flame: bool) {
        let graph = Graph::new(self, flame, 1.);
        let (left, right) = graph.bounds(graph.selected);
        self.zoom = (graph.span / (2. * (right - left).max(1.))).clamp(1., 1_048_576.);
    }

    pub(super) fn mini_graph(&self, frame: &mut Frame<'_>, area: Rect) {
        let [title, chart, _] = Layout::vertical([Length(1), Min(2), Length(1)]).areas(area);
        let caption = format!(
            "{} levels   ·   @{} selected   ·   Full run",
            self.levels.len(),
            self.call
        );
        rule(frame, title, "Call timeline", &caption);
        Graph::new(self, false, 1.).draw(frame, chart, true);
    }

    pub(super) fn graph(&self, frame: &mut Frame<'_>, area: Rect, flame: bool) {
        let [title, graph, _, series, footer] = Layout::vertical([
            Length(2),
            Min(4),
            Length(1),
            Length(if !flame && area.height >= 20 { 3 } else { 0 }),
            Length(if area.height >= 18 { 6 } else { 4 }),
        ])
        .areas(area);
        let report = &self.report;
        let call = &report.calls[self.call];
        let wall = &report.analysis.metrics[report.wall];
        let chart = Graph::new(self, flame, self.zoom);
        let title_text = if flame { "Flame graph" } else { "Timeline" };
        rule(
            frame,
            row(title, 0),
            title_text,
            &format!(
                "Wall time   ·   {} window   ·   {:.1}×",
                wall.display(chart.span),
                self.zoom
            ),
        );
        chart.draw(frame, graph, false);
        if series.height > 0 {
            let label = if self.metric == report.wall {
                "Call depth"
            } else {
                self.metric().name
            };
            rule(
                frame,
                row(series, 0),
                label,
                "Full run   ·   Selected call underlined",
            );
            self.series(frame, row(series, 1));
        }
        frame.buffer_mut().set_style(footer, Style::new().bg(PANEL));
        let footer = inset(footer, 1);
        let function = &report.analysis.functions[call.function];
        let (ids, pos) = self.occurrences();
        let caption = if let Some(merged) = chart.merged {
            format!(
                "{} on path   ·   depth {}",
                merged.bars[chart.selected].count, call.depth
            )
        } else {
            format!(
                "@{}   ·   {} / {}   ·   depth {}",
                self.call,
                pos + 1,
                ids.len(),
                call.depth
            )
        };
        rule(frame, row(footer, 0), &function.name, &caption);
        let (start, end) = chart.bounds(chart.selected);
        let mut stats = Vec::new();
        if let Some(graph) = chart.merged {
            let path = &graph.bars[chart.selected];
            stats.extend([
                ("Inclusive", wall.display(path.width), GOLD),
                ("Self", wall.display(path.own), BRIGHT),
                ("Mean", wall.display(path.width / path.count as f64), MINT),
                (
                    "Wall share",
                    format!("{:.1}%", 100. * path.width / wall.last.max(1.)),
                    BLUE,
                ),
            ]);
        } else {
            let metric = self.metric();
            stats.extend([
                ("Entry", wall.display(start), BRIGHT),
                ("Exit", wall.display(end), BRIGHT),
                (
                    "Inclusive",
                    metric.display(report.inclusive(self.call, self.metric)),
                    GOLD,
                ),
                ("Self", metric.display(call.self_cost[self.metric]), MINT),
            ]);
            if footer.width >= 96 {
                for (i, m) in report.analysis.metrics.iter().enumerate() {
                    if matches!(m.key, "ct" | "it" | "zm") && i != self.metric {
                        stats.push((m.key, m.display(report.inclusive(self.call, i)), BLUE));
                    }
                }
            }
        }
        let fields = Layout::horizontal(stats.iter().map(|_| Fill(1))).split(footer);
        for (&field, (label, value, color)) in fields.iter().zip(stats) {
            stat(
                frame,
                Rect::new(field.x, field.y + 1, field.width, 2),
                label,
                value,
                color,
            );
        }
        if footer.height > 4 {
            let text = if flame {
                "Width is total wall time for one stack path. Enter jumps to its timeline."
                    .to_owned()
            } else {
                format!(
                    "{}   ·   events {} ↔ {}   ·   #{} {}",
                    self.metric().name,
                    call.start,
                    call.end,
                    call.function,
                    function.name
                )
            };
            frame.render_widget(text.fg(MUTED), row(footer, 4));
        }
    }

    pub(super) fn occurrence_strip(&self, frame: &mut Frame<'_>, area: Rect) {
        let (ids, pos) = self.occurrences();
        let range = visible(ids.len(), pos, usize::from(area.width / 2));
        let mut strip = Line::default();
        let count = range.len();
        for (n, i) in range.enumerate() {
            let color = if i == pos { PINK } else { GOLD };
            let end = (n + 1) * usize::from(area.width) / count;
            let width = end.saturating_sub(strip.width() + 1);
            let glyph = if i == pos { "█" } else { "▄" };
            strip.push_span(glyph.repeat(width).fg(color));
            strip.push_span(" ");
        }
        frame.render_widget(strip, area);
    }

    pub(super) fn series(&self, frame: &mut Frame<'_>, area: Rect) {
        let report = &self.report;
        let metric = self.metric();
        let duration = report.analysis.metrics[report.wall].last;
        let spread = metric.maximum - metric.minimum;
        let call = &report.calls[self.call];
        let start = report.events[call.start].readings[report.wall];
        let end = report.events[call.end].readings[report.wall];
        let step = duration / f64::from(area.width);
        let samples = (0..area.width).map(|column| {
            let left = f64::from(column) * step;
            let time = left + 0.5 * step;
            let index = report
                .events
                .partition_point(|event| event.readings[report.wall] <= time);
            let value = if index == 0 {
                0
            } else if self.metric == report.wall {
                // The last boundary tells us the exact number of open calls.
                let call = &report.calls[report.events[index - 1].call];
                let depth = call.depth + usize::from(call.start == index - 1);
                (depth * 8).div_ceil(self.levels.len()) as u64
            } else {
                let reading = report.events[index - 1].readings[self.metric];
                1 + ((reading - metric.minimum) * 7. / spread.max(1.)) as u64
            };
            let style = if left <= end && left + step > start {
                Style::new().fg(GOLD).underlined()
            } else {
                Style::new().fg(MINT)
            };
            SparklineBar::from(value).style(style)
        });
        frame.render_widget(Sparkline::default().data(samples).max(8), area);
    }
}
