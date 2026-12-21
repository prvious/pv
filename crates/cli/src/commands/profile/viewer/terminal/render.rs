//! Shared terminal layout and palette.

mod measurements;
mod profile;
mod reports;

use std::ops::Range;

use console::{measure_text_width, truncate_str};
use indicatif::HumanCount;
use ratatui::layout::Constraint::{Fill, Length, Min};
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};

use super::super::{HIDDEN, Summary, clean};
use super::model::{Detail, Order};
use super::{Browser, Confirm, Overlay, TABS, Tab};

pub(super) const BASE: Color = Color::from_u32(0x101319);
pub(super) const PANEL: Color = Color::from_u32(0x181d25);
const BAR: Color = Color::from_u32(0x1e242e);
const SELECT: Color = Color::from_u32(0x3a2b43);
pub(super) const RULE: Color = Color::from_u32(0x374252);
pub(super) const MUTED: Color = Color::from_u32(0xa1b1c5);
pub(super) const TEXT: Color = Color::from_u32(0xc8d4e4);
pub(super) const BRIGHT: Color = Color::from_u32(0xeff4fb);
pub(super) const PINK: Color = Color::from_u32(0xeca7f4);
pub(super) const MINT: Color = Color::from_u32(0x68ded6);
pub(super) const GOLD: Color = Color::from_u32(0xffc17a);
pub(super) const BLUE: Color = Color::from_u32(0x9cbff6);
const LILAC: Color = Color::from_u32(0xc6aff4);
const CORAL: Color = Color::from_u32(0xff9489);

pub(super) fn row(area: Rect, n: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(n),
        area.width,
        u16::from(n < area.height),
    )
}

pub(super) fn inset(area: Rect, x: u16) -> Rect {
    area.inner(Margin::new(x, 0))
}

pub(super) fn clip(text: &str, width: u16) -> String {
    truncate_str(text, usize::from(width), "…").into_owned()
}

pub(super) fn name(text: &str, width: u16) -> String {
    if measure_text_width(text) <= usize::from(width) {
        return text.to_owned();
    }
    let leaf = text.rsplit('\\').next().unwrap_or(text);
    clip(leaf, width)
}

pub(super) fn rule(frame: &mut Frame<'_>, area: Rect, title: &str, caption: &str) {
    let width = usize::from(area.width);
    let caption = if measure_text_width(caption) + 8 < width {
        caption
    } else {
        ""
    };
    let end = measure_text_width(caption);
    let title = clip(title, area.width.saturating_sub(end as u16 + 3));
    let fill = width.saturating_sub(measure_text_width(&title) + end + 2);
    frame.render_widget(
        Line::from(vec![
            title.fg(BRIGHT).bold(),
            " ".into(),
            "─".repeat(fill).fg(RULE),
            " ".into(),
            caption.fg(MUTED),
        ]),
        area,
    );
}

pub(super) fn pair(frame: &mut Frame<'_>, area: Rect, label: &str, value: &str, color: Color) {
    let [left, right] = Layout::horizontal([
        Fill(1),
        Length(measure_text_width(value).min(area.width as usize) as u16),
    ])
    .areas(area);
    frame.render_widget(label.fg(MUTED), left);
    frame.render_widget(value.fg(color).bold(), right);
}

pub(super) fn stat(frame: &mut Frame<'_>, area: Rect, label: &str, value: String, color: Color) {
    frame.render_widget(label.fg(MUTED), row(area, 0));
    frame.render_widget(value.fg(color).bold(), row(area, 1));
}

pub(super) fn visible(len: usize, cursor: usize, height: usize) -> Range<usize> {
    let start = cursor
        .saturating_sub(height / 2)
        .min(len.saturating_sub(height));
    start..(start + height).min(len)
}

fn inset_panel(frame: &mut Frame<'_>, area: Rect) -> Rect {
    frame.buffer_mut().set_style(area, Style::new().bg(PANEL));
    inset(area, 1)
}

fn right<'a>(value: impl Into<Line<'a>>) -> Cell<'a> {
    Cell::from(value.into().right_aligned())
}

fn table(
    frame: &mut Frame<'_>,
    area: Rect,
    head: Row<'_>,
    rows: Vec<Row<'_>>,
    widths: Vec<Constraint>,
    selected: usize,
) {
    let widget = Table::new(rows, widths)
        .header(head.style(Style::new().fg(MUTED)))
        .highlight_symbol("▍ ".fg(PINK).bold())
        .row_highlight_style(Style::new().bg(SELECT).bold());
    frame.render_stateful_widget(widget, area, &mut TableState::new().with_selected(selected));
}

fn bar(ratio: f64, width: u16, color: Color) -> Line<'static> {
    let filled = ratio.clamp(0., 1.) * f64::from(width);
    let mut text = "━".repeat(filled as usize);
    if filled.fract() >= 0.5 || (filled > 0. && text.is_empty()) {
        text.push('╸');
    }
    let remaining = usize::from(width) - text.chars().count();
    Line::from(vec![text.fg(color), "─".repeat(remaining).fg(RULE)])
}

fn count(n: usize, noun: &str) -> String {
    let suffix = if n == 1 { "" } else { "s" };
    format!("{} {noun}{suffix}", HumanCount(n as u64))
}

fn request(summary: &Summary) -> String {
    if summary.method == "CLI" {
        "PHP command".into()
    } else {
        format!("{} {}", summary.method, summary.path)
    }
}

pub(super) fn fits(area: Rect) -> bool {
    area.width >= 64 && area.height >= 18
}

impl Browser<'_> {
    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, color: bool) {
        let area = frame.area();
        if !fits(area) {
            frame.render_widget(
                Paragraph::new("pv  ·  Profiler\nResize to 64 × 18 or larger\nq  Quit").centered(),
                area.centered_vertically(Length(3)),
            );
            return;
        }
        frame
            .buffer_mut()
            .set_style(area, Style::new().bg(BASE).fg(TEXT));
        let spacious = u16::from(area.height >= 30);
        let [header, tabs, _, main, _, footer] = Layout::vertical([
            Length(1),
            Length(1 + spacious),
            Length(1),
            Min(1),
            Length(spacious),
            Length(1),
        ])
        .areas(area);
        let body = inset(main, if area.width >= 100 { 2 } else { 1 });
        self.header(frame, header, tabs);
        match self.tab {
            Tab::Reports => self.reports(frame, body),
            Tab::Capture => self.capture(frame, body),
            tab => {
                let mut warnings = Vec::new();
                let session = self.session();
                if session.refresh_error.is_some() {
                    warnings.push("Status unavailable · 8 Capture for details".to_owned());
                } else if session.progress.interrupted || session.results.failed > 0 {
                    let status = if session.progress.interrupted {
                        "Interrupted · "
                    } else {
                        ""
                    };
                    warnings.push(format!(
                        "{status}{} failed · 8 Capture for details",
                        session.results.failed
                    ));
                }
                let detail = self.detail.as_mut().expect("open report for analysis tabs");
                let aggregate = detail.report.events.is_empty();
                if detail.report.analysis.timing_warning.is_some() {
                    warnings.push("Negative CPU time · repeat the run in isolation".to_owned());
                }
                if aggregate {
                    warnings.push(
                        "Large report · aggregates only · calls and events omitted".to_owned(),
                    );
                }
                let [notice, content] =
                    Layout::vertical([Length(warnings.len() as u16), Min(1)]).areas(body);
                for (line, message) in notice.rows().zip(warnings) {
                    frame.render_widget(message.fg(GOLD), line);
                }
                match tab {
                    Tab::Profile => self.page = detail.profile(frame, content),
                    Tab::Timeline | Tab::Flame | Tab::Events if aggregate => {
                        frame.render_widget(Paragraph::new("This view requires individual calls.\n\n2  Profile    5  Metrics    7  Metadata").centered().fg(MUTED),
                            content.centered_vertically(Length(3)));
                    }
                    Tab::Timeline | Tab::Flame => detail.graph(frame, content, tab == Tab::Flame),
                    Tab::Metrics => self.page = detail.metrics(frame, content),
                    Tab::Events => self.page = detail.events(frame, content),
                    Tab::Metadata => {
                        (self.page, self.scroll_limit) = detail.metadata(frame, content)
                    }
                    _ => unreachable!("handled recording tabs"),
                }
            }
        }
        self.footer(frame, footer);
        if let Some(overlay) = &self.overlay {
            overlay.render(frame, area);
        }
        if !color {
            for cell in &mut frame.buffer_mut().content {
                if matches!(cell.bg, SELECT | PINK | GOLD) {
                    cell.modifier.insert(Modifier::REVERSED);
                }
                cell.fg = Color::Reset;
                cell.bg = Color::Reset;
            }
        }
    }

    fn header(&self, frame: &mut Frame<'_>, area: Rect, tabs: Rect) {
        let narrow = area.width < 105;
        let project = clean(&self.session().project);
        let title = match self.tab {
            Tab::Reports => "Local reports".into(),
            Tab::Capture => "Capture settings".into(),
            _ => self
                .report()
                .map_or_else(String::new, |report| request(&report.summary)),
        };
        let info = if narrow {
            format!("{}  ", self.session().state())
        } else {
            format!("{} UTC   ·   SPX 0.4.22  ", self.session().date())
        };
        let [brand, host, context, stamp] = Layout::horizontal([
            Length(13),
            Length((area.width / 5).min(30)),
            Min(1),
            Length(measure_text_width(&info) as u16),
        ])
        .areas(area);
        frame.buffer_mut().set_style(area, Style::new().bg(BAR));
        frame.render_widget(
            Line::from(vec![
                " pv ".fg(BASE).bg(PINK).bold(),
                " spx ".fg(BRIGHT).bold(),
                "│".fg(RULE),
            ]),
            brand,
        );
        frame.render_widget(
            clip(&project, host.width.saturating_sub(1)).fg(MINT).bold(),
            host,
        );
        frame.render_widget(
            clip(&title, context.width.saturating_sub(1))
                .fg(BRIGHT)
                .bold(),
            context,
        );
        frame.render_widget(info.fg(MUTED), stamp);

        frame.buffer_mut().set_style(tabs, Style::new().bg(PANEL));
        let labels = match tabs.width {
            ..=74 => [
                "List", "View", "Time", "Flame", "Stats", "Log", "Meta", "Rec",
            ],
            75..=86 => [
                "Reports", "Profile", "Timeline", "Flame", "Metrics", "Events", "Meta", "Capture",
            ],
            _ => TABS.map(|(_, label)| label),
        };
        let remaining = tabs.width - labels.iter().map(|s| s.len() as u16 + 2).sum::<u16>();
        let widths = labels.iter().enumerate().map(|(i, s)| {
            Length(s.len() as u16 + 2 + remaining / 8 + u16::from((i as u16) < remaining % 8))
        });
        let cells = Layout::horizontal(widths).split(tabs);
        for (index, &(tab, _)) in TABS.iter().enumerate() {
            let cell = cells[index];
            let active = self.tab == tab;
            let text = format!("{} {}", index + 1, labels[index]);
            let line = Line::from(text).centered();
            frame.render_widget(
                if active {
                    line.fg(PINK).bg(SELECT).bold()
                } else {
                    line
                },
                row(cell, 0),
            );
            if cell.height > 1 {
                let (symbol, color) = if active { ("━", PINK) } else { ("─", RULE) };
                frame.render_widget(
                    symbol.repeat(usize::from(cell.width)).fg(color),
                    row(cell, 1),
                );
            }
        }
    }

    fn footer(&self, frame: &mut Frame<'_>, area: Rect) {
        let hints: &[(&str, &str)] = match self.tab {
            Tab::Reports => &[
                ("↑↓", "Move"),
                ("Enter", "Open"),
                ("8", "Capture"),
                ("Tab", "Views"),
            ],
            Tab::Profile if self.detail.as_ref().is_some_and(|d| d.related.is_some()) => &[
                ("↑↓", "Move"),
                ("Enter", "Follow"),
                ("Esc", "Back"),
                ("t", "Timeline"),
            ],
            Tab::Profile => &[
                ("↑↓", "Move"),
                ("Enter", "Inspect"),
                ("/", "Find"),
                ("s", "Sort"),
                ("m", "Metric"),
                ("t", "Timeline"),
                ("f", "Flame"),
            ],
            Tab::Timeline | Tab::Flame => &[
                ("←→", "Move"),
                ("↑↓", "Depth"),
                ("+−", "Zoom"),
                ("z", "Fit"),
                ("0", "Reset"),
                (
                    "Enter",
                    if self.tab == Tab::Flame {
                        "Timeline"
                    } else {
                        "Events"
                    },
                ),
                ("[]", "Occurrence"),
            ],
            Tab::Metrics => &[
                ("↑↓", "Metric"),
                ("Enter", "Profile"),
                ("e", "Events"),
                ("t", "Timeline"),
            ],
            Tab::Events => &[
                ("↑↓", "Event"),
                ("←→", "Metric"),
                ("Space", "Pair"),
                ("Enter", "Timeline"),
            ],
            Tab::Metadata => &[
                ("↑↓", "Scroll"),
                (
                    "r",
                    if self.detail.as_ref().is_some_and(|d| d.reveal) {
                        "Hide"
                    } else {
                        "Reveal"
                    },
                ),
                ("Esc", "Profile"),
            ],
            Tab::Capture
                if self.session().kind == "web" && self.session().refresh_error.is_none() =>
            {
                &[
                    (
                        "Enter",
                        if self.session().progress.status.active {
                            "Stop recording"
                        } else {
                            "Record again"
                        },
                    ),
                    ("1", "Reports"),
                ]
            }
            Tab::Capture => &[("1", "Reports"), ("2", "Profile")],
        };
        let [left, right] = Layout::horizontal([Fill(1), Length(16)]).areas(inset(area, 1));
        frame.buffer_mut().set_style(area, Style::new().bg(BAR));
        let mut line = Line::default();
        for &(key, title) in hints {
            if line.width() + measure_text_width(key) + title.len() + 1 > usize::from(left.width) {
                break;
            }
            line.push_span(key.fg(if key == "Enter" { PINK } else { MINT }).bold());
            line.push_span(format!(" {title}  "));
        }
        frame.render_widget(line, left);
        frame.render_widget(
            Line::from(vec![
                "?".fg(MINT).bold(),
                " Keys   ".into(),
                "q".fg(MINT).bold(),
                " Quit".into(),
            ])
            .right_aligned(),
            right,
        );
    }
}

impl Overlay {
    fn render(&self, frame: &mut Frame<'_>, area: Rect) {
        if let Self::Input(prefix, value) = self {
            let field = row(area, area.height - 1);
            frame.render_widget(Clear, field);
            frame.buffer_mut().set_style(field, Style::new().bg(SELECT));
            let hint = match prefix {
                '@' => "Call",
                '#' => "Function",
                _ => "Find",
            };
            let line = Line::from(vec![
                format!(" {hint}  {prefix}").fg(PINK).bold(),
                value.as_str().fg(BRIGHT),
                "▏".fg(MINT),
            ]);
            frame.render_widget(line, field);
            return;
        }
        let (title, lines) = match self {
            Self::Keys => {
                let rows = [
                    ("1–8  Tab", "Switch views   ·   Shift-Tab goes back"),
                    ("↑ ↓  j k", "Select a row or change stack depth"),
                    ("PgUp PgDn", "Page through lists   ·   Home / End"),
                    ("/  s", "Find functions   ·   Sort self / total / calls"),
                    ("#  @", "Jump to a function or call by number"),
                    ("Enter", "Inspect a function or follow a caller"),
                    ("t  f  e", "Timeline / flame graph / events"),
                    (
                        "← →  + −",
                        "Move in a graph   ·   Zoom   ·   z fits, 0 resets",
                    ),
                    ("[  ]", "Previous / next call of the same function"),
                    ("m  5", "Cycle metrics or pick one from the list"),
                    ("Space", "Jump between paired entry and exit events"),
                    ("7  r", "Metadata   ·   Reveal or hide private fields"),
                    ("8", "Review, stop or repeat a web recording"),
                    ("Esc  q", "Back / clear filter   ·   Quit"),
                ];
                (
                    " Keyboard ",
                    rows.iter()
                        .map(|&(k, v)| {
                            Line::from(vec![format!("{k:<11}").fg(MINT).bold(), v.into()])
                        })
                        .collect::<Vec<_>>(),
                )
            }
            Self::Confirm(action) => {
                let (title, message) = match action {
                    Confirm::Reveal => (
                        " Reveal private metadata? ",
                        "This can expose command arguments, query strings, local paths and custom data until you leave this tab.",
                    ),
                    Confirm::Stop => (
                        " Stop recording? ",
                        "PV will stop accepting new requests. In-flight requests can still finish.",
                    ),
                    Confirm::Repeat => (
                        " Record again? ",
                        "Start a new web recording with the same route, limit and metrics. This closes the viewer.",
                    ),
                };
                (
                    title,
                    vec![
                        message.into(),
                        Line::default(),
                        Line::from(vec![
                            "y".fg(PINK).bold(),
                            " Confirm     ".into(),
                            "any other key".fg(MINT).bold(),
                            " Cancel".into(),
                        ]),
                    ],
                )
            }
            Self::Error(message) => (
                " Could not open ",
                vec![
                    message.as_str().into(),
                    Line::default(),
                    "Press any key to go back".fg(MINT).into(),
                ],
            ),
            Self::Input(..) => return,
        };
        let height = if matches!(self, Self::Keys) { 18 } else { 9 };
        let popup = area.centered(
            Length(66.min(area.width - 2)),
            Length(height.min(area.height)),
        );
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(PINK))
            .title(title.bold())
            .style(Style::new().bg(PANEL).fg(TEXT));
        let body = block
            .inner(popup)
            .inner(Margin::new(1, u16::from(popup.height >= height)));
        frame.render_widget(Clear, popup);
        frame.render_widget(block, popup);
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
    }
}
