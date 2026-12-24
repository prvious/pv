//! Full-screen interaction is confined to profile:show on an attached terminal.

mod charts;
mod model;
mod render;

use std::io::{self, BufWriter, Write};
use std::os::fd::OwnedFd;
use std::time::Instant;

use crossterm::cursor::{Hide, Show};
use crossterm::event::KeyCode::{
    BackTab, Backspace, Char, Down, End, Enter, Esc, Home, Left, PageDown, PageUp, Right, Up,
};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use daemon::profile;
use libc::_POSIX_VDISABLE;
use platform::clock;
use protocol::WebProfile;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::getpgrp;
use rustix::termios::{
    LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcgetpgrp, tcgetwinsize, tcsetattr,
};
use signal_hook::iterator::Signals;
use state::PvPaths;

use self::model::{Detail, Order, advance};
use super::super::{REFRESH, Report, Snapshot, check_tracking, invalid, snapshot, stop_recording};
use super::clean;
use crate::error::{CliError, ExecuteResult};
use crate::output::CommandContext;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Reports,
    Profile,
    Timeline,
    Flame,
    Metrics,
    Events,
    Metadata,
    Capture,
}

const TABS: [(Tab, &str); 8] = [
    (Tab::Reports, "Reports"),
    (Tab::Profile, "Profile"),
    (Tab::Timeline, "Timeline"),
    (Tab::Flame, "Flame"),
    (Tab::Metrics, "Metrics"),
    (Tab::Events, "Events"),
    (Tab::Metadata, "Metadata"),
    (Tab::Capture, "Capture"),
];

#[derive(Clone, Copy)]
enum Confirm {
    Reveal,
    Stop,
    Repeat,
}

enum Overlay {
    Keys,
    Confirm(Confirm),
    Input(char, String),
    Error(String),
}

struct Browser<'a> {
    paths: &'a PvPaths,
    started: Instant,
    project: &'a str,
    recordings: Vec<Snapshot>,
    // One row per request or command, including an empty recording waiting
    // for its first request. The second index is local to that recording.
    rows: Vec<(usize, Option<usize>)>,
    position: usize,
    tab: Tab,
    overlay: Option<Overlay>,
    detail: Option<Detail>,
    pin: Option<OwnedFd>,
    page: usize,
    scroll_limit: usize,
    capture_scroll: usize,
}

struct Screen<'a> {
    writer: BufWriter<&'a mut dyn Write>,
    active: bool,
}

impl Screen<'_> {
    fn enter(&mut self) -> io::Result<()> {
        // Crossterm saves the original termios when enabling raw mode.
        // A partial paste or escape sequence must not block its next read.
        let stdin = io::stdin();
        let mut settings = tcgetattr(&stdin)?;
        settings.special_codes[SpecialCodeIndex::VMIN] = 0;
        settings.special_codes[SpecialCodeIndex::VTIME] = 0;
        // A truncated paste can keep the parser waiting for its end marker.
        // Let the foreground tty deliver Ctrl-C to our signal handler even then.
        if tcgetpgrp(&stdin) == Ok(getpgrp()) {
            settings.local_modes.insert(LocalModes::ISIG);
            settings.special_codes[SpecialCodeIndex::VINTR] = 3;
            settings.special_codes[SpecialCodeIndex::VQUIT] = _POSIX_VDISABLE;
            settings.special_codes[SpecialCodeIndex::VSUSP] = _POSIX_VDISABLE;
            #[cfg(target_os = "macos")]
            {
                settings.special_codes[SpecialCodeIndex::VDSUSP] = _POSIX_VDISABLE;
            }
        }
        tcsetattr(&stdin, OptionalActions::Now, &settings)?;
        execute!(
            self.writer,
            EnterAlternateScreen,
            Hide,
            EnableBracketedPaste
        )
    }

    fn area() -> io::Result<Rect> {
        // The display can be a different PTY from Crossterm's /dev/tty.
        let size = tcgetwinsize(io::stderr())?;
        Ok(Rect::new(0, 0, size.ws_col, size.ws_row))
    }

    fn poll(signals: &mut Signals) -> ExecuteResult<bool> {
        let ready = event::poll(REFRESH.duration())?;
        if signals.pending().next().is_some() {
            return Err(CliError::PromptCancelled.into());
        }
        // Closing a PTY which isn't the controlling terminal sends no SIGHUP.
        // Crossterm only reports input and resize, so check for a disconnect.
        if !ready {
            let stdin = io::stdin();
            let mut input = [PollFd::new(&stdin, PollFlags::IN)];
            poll(&mut input, Some(&Timespec::default())).map_err(io::Error::from)?;
            if input[0]
                .revents()
                .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL)
            {
                return Err(
                    io::Error::new(io::ErrorKind::UnexpectedEof, "terminal disconnected").into(),
                );
            }
        }
        Ok(ready)
    }

    fn restore(&mut self) -> io::Result<()> {
        let raw = disable_raw_mode();
        let screen = execute!(
            self.writer,
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen
        );
        match (raw, screen) {
            (Err(raw), Err(screen)) => {
                return Err(io::Error::other(format!(
                    "raw mode ({raw}), screen ({screen})"
                )));
            }
            (Err(error), _) | (_, Err(error)) => return Err(error),
            _ => {}
        }
        self.active = false;
        Ok(())
    }
}

impl Drop for Screen<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.restore();
        }
    }
}

pub(in super::super) fn browse(
    paths: &PvPaths,
    project: &str,
    recordings: Vec<Snapshot>,
    direct: bool,
    context: &mut CommandContext<'_>,
    signals: &mut Signals,
) -> ExecuteResult<Option<WebProfile>> {
    let mut browser = Browser {
        paths,
        started: clock::now(),
        project,
        recordings,
        rows: Vec::new(),
        position: 0,
        tab: Tab::Reports,
        overlay: None,
        detail: None,
        pin: None,
        page: 1,
        scroll_limit: 0,
        capture_scroll: 0,
    };
    browser.index();
    let color = context.err.surface.color;
    enable_raw_mode()?;
    let mut screen = Screen {
        writer: BufWriter::new(context.err.writer()),
        active: true,
    };
    let result = browser.run(&mut screen, signals, color, direct);
    let cleanup = screen.restore();
    if let Err(error) = cleanup {
        let cause = result.err().map_or_else(String::new, |e| format!("{e}. "));
        return Err(invalid(format!(
            "{cause}Could not restore the terminal ({error}). Run `reset`."
        )));
    }
    result
}

impl Browser<'_> {
    fn run(
        &mut self,
        screen: &mut Screen<'_>,
        signals: &mut Signals,
        color: bool,
        direct: bool,
    ) -> ExecuteResult<Option<WebProfile>> {
        screen.enter()?;
        let mut terminal = Terminal::new(CrosstermBackend::new(&mut screen.writer))?;
        if direct && self.rows.len() == 1 {
            self.open(Tab::Profile);
        }
        let mut refreshed = clock::now();
        'draw: loop {
            // Screen owns the cursor for the whole session. Ratatui's automatic
            // cursor restoration can panic writing to a disconnected stderr.
            let area = Screen::area()?;
            if terminal.get_frame().area() != area {
                terminal.resize(area)?;
            }
            let mut frame = terminal.get_frame();
            let usable = render::fits(area);
            if !usable {
                self.overlay = None;
                if let Some(detail) = &mut self.detail {
                    detail.reveal = false;
                }
            }
            self.draw(&mut frame, color);
            terminal.flush()?;
            terminal.swap_buffers();
            terminal.backend_mut().flush()?;

            let event = loop {
                let ready = Screen::poll(signals)?;
                let refresh_due = self.is_live() && clock::elapsed(refreshed) >= REFRESH.duration();
                if refresh_due {
                    self.refresh();
                    refreshed = clock::now();
                }
                if ready {
                    break event::read()?;
                }
                if refresh_due || Screen::area()? != area {
                    continue 'draw;
                }
            };
            // A key can arrive ahead of the resize event. A confirmation
            // requires both the displayed frame and the current size to fit.
            let usable = usable && render::fits(Screen::area()?);
            if !usable {
                self.overlay = None;
            }
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == Char('c') {
                        return Err(CliError::PromptCancelled.into());
                    }
                    if key.code == Char('q') && !matches!(self.overlay, Some(Overlay::Input(..))) {
                        return Ok(None);
                    }
                    if matches!(self.overlay, Some(Overlay::Confirm(_)))
                        && !key.modifiers.is_empty()
                    {
                        self.overlay = None;
                        continue;
                    }
                    if usable
                        && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
                        && let Some(settings) = self.key(key.code)?
                    {
                        return Ok(Some(settings));
                    }
                }
                Event::Paste(text) if usable => self.input(&clean(&text)),
                _ => {}
            }
        }
    }

    fn index(&mut self) {
        self.rows.clear();
        for (i, session) in self.recordings.iter().enumerate() {
            if session.results.reports.is_empty() {
                self.rows.push((i, None));
            } else {
                self.rows
                    .extend((0..session.results.reports.len()).map(|j| (i, Some(j))));
            }
        }
    }

    fn session(&self) -> &Snapshot {
        &self.recordings[self.rows[self.position].0]
    }

    fn report(&self) -> Option<&Report> {
        Some(&self.session().results.reports[self.rows[self.position].1?])
    }

    fn is_live(&self) -> bool {
        self.overlay.is_none()
            && matches!(self.tab, Tab::Reports | Tab::Capture)
            && self.recordings.iter().any(|row| !row.complete)
    }

    fn refresh(&mut self) {
        let session = self.rows[self.position].0;
        let selected = self.report().map(|report| report.index);
        for row in &mut self.recordings {
            if row.complete {
                continue;
            }
            let read = || -> ExecuteResult<_> {
                let recording = profile::find(self.paths, self.project, &row.progress.status.id)?;
                let _guard = recording.inspect(self.paths)?;
                let mut snapshot = snapshot(self.paths, &recording, false)?;
                if !snapshot.complete
                    && let Err(error) = check_tracking(self.paths, &recording, self.started)
                {
                    snapshot.refresh_error = Some(clean(&error.to_string()));
                }
                Ok(snapshot)
            };
            match read() {
                Ok(updated) => *row = updated,
                Err(error) => row.refresh_error = Some(clean(&error.to_string())),
            }
        }
        self.index();
        self.position = self
            .rows
            .iter()
            .position(|&(i, index)| {
                i == session
                    && (selected.is_none()
                        || index.map(|j| self.recordings[i].results.reports[j].index) == selected)
            })
            .unwrap_or_else(|| {
                self.rows
                    .iter()
                    .position(|&(i, _)| i == session)
                    .expect("recording always has a row")
            });
        if self.report().map(|report| report.index) != selected {
            self.detail = None;
        }
    }

    fn open(&mut self, tab: Tab) {
        if let Some(detail) = &mut self.detail {
            detail.reveal = false;
            detail.metadata_offset = 0;
            detail.related = None;
        }
        self.capture_scroll = 0;
        if tab == Tab::Reports {
            self.tab = tab;
            return;
        }
        if self.pin.is_none() {
            let id = &self.session().progress.status.id;
            match profile::find(self.paths, self.project, id)
                .and_then(|recording| recording.inspect(self.paths))
            {
                Ok(pin) => self.pin = Some(pin),
                Err(error) => {
                    self.overlay = Some(Overlay::Error(clean(&error.to_string())));
                    return;
                }
            }
        }
        if tab == Tab::Capture || self.report().is_none() {
            self.tab = Tab::Capture;
            return;
        }
        if self.detail.is_none() {
            let report = self.report().expect("selected report");
            match super::read(&report.path) {
                Ok(report) => self.detail = Some(Detail::new(report)),
                Err(error) => {
                    self.overlay = Some(Overlay::Error(clean(&error.to_string())));
                    return;
                }
            }
        }
        self.tab = tab;
    }

    fn confirm(&mut self, action: Confirm) -> ExecuteResult<Option<WebProfile>> {
        match action {
            Confirm::Reveal => {
                if let Some(detail) = &mut self.detail {
                    detail.reveal = true;
                }
            }
            Confirm::Stop => {
                stop_recording(self.paths, self.project, &self.session().progress.status.id)?;
                self.refresh();
            }
            Confirm::Repeat => {
                let recording =
                    profile::find(self.paths, self.project, &self.session().progress.status.id)?;
                return Ok(recording.web().cloned());
            }
        }
        Ok(None)
    }

    fn input(&mut self, text: &str) {
        if let Some(Overlay::Input(prefix, value)) = &mut self.overlay
            && value.len() + text.len() <= 256
        {
            value.push_str(text);
            if *prefix == '/'
                && let Some(detail) = &mut self.detail
            {
                detail.filter.clone_from(value);
                detail.rank(None);
            }
        }
    }

    fn finish_input(&mut self, prefix: char, value: &str) {
        let Some(detail) = &mut self.detail else {
            return;
        };
        match (prefix, value.parse::<usize>()) {
            ('/', _) => {}
            ('#', Ok(id)) if id < detail.report.analysis.functions.len() => {
                detail.focus_function(id);
                detail.inspect();
            }
            ('@', Ok(id)) if id < detail.report.calls.len() => {
                detail.select_call(id);
                self.open(Tab::Timeline);
            }
            _ => {
                self.overlay = Some(Overlay::Error(format!(
                    "No such {} in this report.",
                    if prefix == '#' { "function" } else { "call" }
                )))
            }
        }
    }

    fn key(&mut self, key: KeyCode) -> ExecuteResult<Option<WebProfile>> {
        if let Some(overlay) = self.overlay.take() {
            match (overlay, key) {
                (Overlay::Confirm(action), Char('y')) => return self.confirm(action),
                (Overlay::Input(prefix, value), Enter) => self.finish_input(prefix, &value),
                (Overlay::Input('/', _), Esc) => self.clear_filter(),
                (Overlay::Input(_, _), Esc) => {}
                (Overlay::Input(prefix, mut value), key) => {
                    if key == Backspace {
                        value.pop();
                    }
                    self.overlay = Some(Overlay::Input(prefix, value));
                    match key {
                        Char(ch) if !ch.is_control() => self.input(&ch.to_string()),
                        Backspace => self.input(""),
                        _ => {}
                    }
                }
                _ => {}
            }
            return Ok(None);
        }
        let delta = match key {
            Up | Char('k') => -1,
            Down | Char('j') => 1,
            Home => isize::MIN,
            End => isize::MAX,
            PageUp => -(self.page as isize),
            PageDown => self.page as isize,
            _ => 0,
        };
        match key {
            Char(c @ '1'..='8') => self.open(TABS[(c as u8 - b'1') as usize].0),
            KeyCode::Tab | BackTab => {
                let index = TABS
                    .iter()
                    .position(|(tab, _)| self.tab == *tab)
                    .expect("tab");
                let next = cycle(index, TABS.len(), key == BackTab);
                self.open(TABS[next].0);
            }
            Char('?') => self.overlay = Some(Overlay::Keys),
            Esc => {
                if self.tab == Tab::Profile
                    && let Some(detail) = &mut self.detail
                {
                    if detail.related.take().is_some() {
                        return Ok(None);
                    }
                    if !detail.filter.is_empty() {
                        self.clear_filter();
                        return Ok(None);
                    }
                }
                self.open(match self.tab {
                    Tab::Reports | Tab::Profile | Tab::Capture => Tab::Reports,
                    _ => Tab::Profile,
                });
            }
            _ if self.tab == Tab::Reports => {
                if key == Enter {
                    self.open(Tab::Profile);
                } else if delta != 0 {
                    let next = advance(self.position, delta, self.rows.len());
                    if next != self.position {
                        self.position = next;
                        self.detail = None;
                        self.pin = None;
                    }
                }
            }
            _ if self.tab == Tab::Capture => {
                if key == Enter
                    && self.session().kind == "web"
                    && self.session().refresh_error.is_none()
                {
                    self.overlay =
                        Some(Overlay::Confirm(if self.session().progress.status.active {
                            Confirm::Stop
                        } else {
                            Confirm::Repeat
                        }));
                } else {
                    self.capture_scroll =
                        advance(self.capture_scroll, delta, self.scroll_limit + 1);
                }
            }
            Char('r') if self.tab == Tab::Metadata => {
                if let Some(detail) = &mut self.detail
                    && detail.reveal
                {
                    detail.reveal = false;
                } else {
                    self.overlay = Some(Overlay::Confirm(Confirm::Reveal));
                }
            }
            Char(prefix @ ('/' | '#' | '@')) => {
                if prefix != '@' {
                    self.open(Tab::Profile);
                }
                self.overlay = Some(Overlay::Input(prefix, String::new()));
                self.input("");
            }
            Char('t') => self.open(Tab::Timeline),
            Char('f') => self.open(Tab::Flame),
            Char('e') => self.open(Tab::Events),
            _ => {
                if let Some(detail) = &mut self.detail
                    && let Some(tab) = detail.key(self.tab, key, delta, self.scroll_limit)
                {
                    self.open(tab);
                }
            }
        }
        Ok(None)
    }

    fn clear_filter(&mut self) {
        if let Some(detail) = &mut self.detail {
            detail.filter.clear();
            detail.rank_keeping_selection();
        }
    }
}

fn cycle(index: usize, len: usize, backwards: bool) -> usize {
    let step = if backwards { len - 1 } else { 1 };
    (index + step) % len
}

impl Detail {
    fn rank_keeping_selection(&mut self) {
        self.rank(self.selected().map(|function| function.id));
    }

    fn key(&mut self, tab: Tab, key: KeyCode, delta: isize, scroll_limit: usize) -> Option<Tab> {
        let has_calls = !self.report.calls.is_empty();
        let metric_count = self.report.analysis.metrics.len();
        if key == Char('m') || (tab == Tab::Events && matches!(key, Left | Right)) {
            self.metric = cycle(self.metric, metric_count, key == Left);
            self.rank_keeping_selection();
        } else if has_calls && matches!(key, Char('[' | ']')) {
            self.occurrence(if key == Char('[') { -1 } else { 1 });
        } else {
            match tab {
                Tab::Profile => {
                    if let Some(links) = &self.related {
                        if key == Enter
                            && let Some(&id) = links.get(self.relation)
                        {
                            self.focus_function(id);
                        } else {
                            self.relation = advance(self.relation, delta, links.len());
                        }
                    } else if key == Enter {
                        self.inspect();
                    } else if key == Char('s') {
                        self.order = match self.order {
                            Order::Own => Order::Inclusive,
                            Order::Inclusive => Order::Calls,
                            Order::Calls => Order::Own,
                        };
                        self.rank_keeping_selection();
                    } else if delta != 0 {
                        let next = advance(self.selection, delta, self.functions.len());
                        if next != self.selection {
                            self.select_function(next);
                        }
                    }
                }
                Tab::Timeline | Tab::Flame if has_calls => {
                    let flame = tab == Tab::Flame;
                    match key {
                        Left | Char('h') => self.neighbor(-1, flame),
                        Right | Char('l') => self.neighbor(1, flame),
                        Char('+' | '=') => self.zoom = (self.zoom * 2.).min(1_048_576.),
                        Char('-') => self.zoom = (self.zoom / 2.).max(1.),
                        Char('0') => self.zoom = 1.,
                        Char('z') => self.fit(flame),
                        Enter => return Some(if flame { Tab::Timeline } else { Tab::Events }),
                        _ if delta != 0 => self.level((delta < 0) != flame, flame),
                        _ => {}
                    }
                }
                Tab::Metrics => {
                    if key == Enter {
                        return Some(Tab::Profile);
                    }
                    if delta != 0 {
                        self.metric = advance(self.metric, delta, metric_count);
                        self.rank_keeping_selection();
                    }
                }
                Tab::Events if has_calls => {
                    if key == Enter {
                        return Some(Tab::Timeline);
                    }
                    let event = if key == Char(' ') {
                        let call = &self.report.calls[self.call];
                        if self.event == call.start {
                            call.end
                        } else {
                            call.start
                        }
                    } else {
                        advance(self.event, delta, self.report.events.len())
                    };
                    self.select_call(self.report.events[event].call);
                    self.event = event;
                }
                Tab::Metadata => {
                    self.metadata_offset = advance(self.metadata_offset, delta, scroll_limit + 1)
                }
                _ => {}
            }
        }
        None
    }
}
