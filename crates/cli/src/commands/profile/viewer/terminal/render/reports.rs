use time::{OffsetDateTime, macros::format_description};

use super::*;

impl Browser<'_> {
    pub(super) fn reports(&mut self, frame: &mut Frame<'_>, body: Rect) {
        let wide = body.width >= 98;
        let roomy = body.height >= 22;
        let heading_height = if roomy { 2 } else { 1 };
        let summary_height = if roomy { 7 } else { 4 };
        let available = body.height - heading_height - summary_height - 1;
        let rows = (self.rows.len() + 1).min(usize::from(available)) as u16;
        let [heading, list, _, summary, _] = Layout::vertical([
            Length(heading_height),
            Length(rows),
            Length(1),
            Length(summary_height),
            Min(0),
        ])
        .areas(body);
        let reports = self
            .recordings
            .iter()
            .map(|s| s.results.reports.len())
            .sum::<usize>();
        let live = self
            .recordings
            .iter()
            .filter(|s| !s.complete && s.refresh_error.is_none())
            .count();
        let mut title = format!(
            "{}   ·   {}",
            count(reports, "report"),
            count(self.recordings.len(), "recording")
        );
        if live > 0 {
            title.push_str(&format!("   ·   {live} live"));
        }
        rule(frame, row(heading, 0), &title, "UTC  ·  By recording");

        let peak = self
            .recordings
            .iter()
            .flat_map(|s| &s.results.reports)
            .map(|r| r.summary.wall_time_us)
            .max()
            .unwrap_or(0)
            .max(1);
        let mut widths = vec![
            Length(if wide { 19 } else { 8 }),
            Length(6),
            Min(6),
            Length(9),
        ];
        let mut header = vec![
            Cell::from("Time".fg(PINK)),
            "Kind".into(),
            "Request / command".into(),
            right("Wall ms"),
        ];
        let chart_width = (list.width / 7).min(23);
        if wide {
            widths.push(Length(chart_width));
            header.push(Cell::from(""));
        }
        widths.extend([Length(9), Length(8)]);
        header.extend([right("Close MiB"), right("Calls")]);
        if wide {
            widths.push(Length(7));
            header.push(right("Metrics"));
        }
        self.page = usize::from(list.height.saturating_sub(1));
        let visible = visible(self.rows.len(), self.position, self.page);
        let mut rows = Vec::new();
        for i in visible.clone() {
            let (session, report) = self.rows[i];
            let session = &self.recordings[session];
            let summary = report.map(|r| &session.results.reports[r].summary);
            let date = summary
                .and_then(|s| i64::try_from(s.timestamp).ok())
                .and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok())
                .and_then(|ts| {
                    ts.format(format_description!(
                        "[year]-[month]-[day] [hour]:[minute]:[second]"
                    ))
                    .ok()
                })
                .unwrap_or_else(|| session.date());
            let date = if wide {
                date.as_str()
            } else {
                date.rsplit(' ').next().unwrap_or_default()
            };
            let mut cells = vec![Cell::from(date.to_owned().fg(MUTED))];
            if let Some(r) = summary {
                let kind = match r.method.as_str() {
                    "CLI" => LILAC,
                    "GET" => MINT,
                    _ => GOLD,
                };
                let label = if r.method == "CLI" {
                    "PHP command"
                } else {
                    &r.path
                };
                let active = self.position == i;
                let ink = if active { GOLD } else { BRIGHT };
                cells.extend([
                    r.method.clone().fg(kind).bold().into(),
                    label.to_owned().into(),
                    right(format!("{:.2}", r.wall_time_us as f64 / 1000.).fg(ink)),
                ]);
                if wide {
                    cells.push(Cell::from(bar(
                        r.wall_time_us as f64 / peak as f64,
                        chart_width,
                        if active { GOLD } else { BLUE },
                    )));
                }
                cells.push(right(format!(
                    "{:.2}",
                    r.memory_at_close_bytes as f64 / 1_048_576.
                )));
                cells.push(right(HumanCount(r.calls).to_string()));
                if wide {
                    cells.push(right(r.enabled_metrics.len().to_string()));
                }
            } else {
                let color = if session.complete { GOLD } else { MINT };
                cells.push(session.kind.to_uppercase().fg(color).into());
                cells.push(
                    format!("{} · {}", session.state(), clean(session.scope()))
                        .fg(color)
                        .into(),
                );
            }
            rows.push(Row::new(cells));
        }
        table(
            frame,
            list,
            Row::new(header),
            rows,
            widths,
            self.position - visible.start,
        );

        let session = self.session();
        let inner = inset_panel(frame, summary);
        let name = self
            .report()
            .map_or_else(|| clean(session.scope()), |r| request(&r.summary));
        let caption = format!(
            "{} of {}   ·   {}",
            self.position + 1,
            self.rows.len(),
            session.state()
        );
        rule(frame, row(inner, 0), &name, &caption);
        let label = if let Some(r) = self.report() {
            format!(
                "#{}   ·   {}   /   {}",
                r.index,
                count(r.summary.enabled_metrics.len(), "metric"),
                r.summary.enabled_metrics.join(" ")
            )
        } else {
            "No saved requests   ·   8 Capture for details".into()
        };
        frame.render_widget(
            clip(&label, inner.width).fg(MINT),
            row(inner, heading_height),
        );
        let id = &session.progress.status.id;
        let failed = session.results.failed;
        let (state, color) = if session.refresh_error.is_some() {
            ("Unavailable · 8 Details".into(), CORAL)
        } else if failed > 0 {
            (format!("{failed} failed · 8 Details"), CORAL)
        } else if session.progress.interrupted {
            ("Interrupted · 8 Details".into(), CORAL)
        } else {
            (format!("{} saved", session.results.reports.len()), TEXT)
        };
        pair(
            frame,
            row(inner, heading_height + 1),
            &format!("ID  {id}"),
            &state,
            color,
        );
        if roomy {
            pair(
                frame,
                row(inner, 4),
                &format!("Scope  {}", clean(session.scope())),
                "8  Capture",
                MINT,
            );
            frame.render_widget(
                "Profiled times are estimates. Memory is measured at shutdown.".fg(MUTED),
                row(inner, 5),
            );
        }
    }

    pub(super) fn capture(&mut self, frame: &mut Frame<'_>, body: Rect) {
        let roomy = body.height >= 19;
        let [heading, stats, info, _, diagnostics, action, _] = Layout::vertical([
            Length(2),
            Length(if roomy { 4 } else { 3 }),
            Length(if roomy { 7 } else { 5 }),
            Length(1),
            Length(
                body.height
                    .saturating_sub(if roomy { 17 } else { 13 })
                    .clamp(1, 8),
            ),
            Length(if roomy { 3 } else { 1 }),
            Min(0),
        ])
        .areas(body);
        let session = self.session();
        let status = &session.progress.status;
        let web = session.kind == "web";
        let title = if web { "Web recording" } else { "PHP command" };
        rule(frame, row(heading, 0), title, session.state());
        let columns = Layout::horizontal([Fill(1); 4]).split(stats);
        for (&column, (label, value, color)) in columns.iter().zip([
            ("Admitted", u64::from(status.admitted), BRIGHT),
            ("In flight", u64::from(status.pending), BLUE),
            ("Saved", session.results.reports.len() as u64, MINT),
            (
                "Failed",
                session.results.failed as u64,
                if session.results.failed == 0 {
                    MUTED
                } else {
                    CORAL
                },
            ),
        ]) {
            stat(frame, column, label, HumanCount(value).to_string(), color);
        }
        let limit = session.next.map_or_else(
            || "5 min".into(),
            |n| format!("{} or 5 min", count(n as usize, "matching request")),
        );
        let metrics = match session.metrics {
            protocol::ProfileMetrics::All => "All supported metrics and built-ins",
            protocol::ProfileMetrics::Default => "Wall time and Zend memory",
        };
        let rows = [
            ("Recording", status.id.clone()),
            ("Started", format!("{} UTC", session.date())),
            ("Scope", clean(session.scope())),
            ("Limit", if web { limit } else { "One invocation".into() }),
            ("Metrics", metrics.into()),
        ];
        let info = inset_panel(frame, info).inner(Margin::new(0, u16::from(roomy)));
        for (line, (label, value)) in info.rows().zip(rows) {
            frame.render_widget(
                Line::from(vec![
                    format!("{label:<13}").fg(MUTED),
                    clip(&value, info.width.saturating_sub(13)).fg(BRIGHT),
                ]),
                line,
            );
        }
        let mut lines = Vec::new();
        if let Some(error) = &session.refresh_error {
            for line in textwrap::wrap(error, usize::from(diagnostics.width)) {
                lines.push(line.into_owned().fg(CORAL).into());
            }
        }
        if session.progress.interrupted {
            lines.push(
                "Recording interrupted. Some requests may be missing."
                    .fg(CORAL)
                    .into(),
            );
        }
        for failure in &session.results.failures {
            lines.push(
                format!("#{}   {}", failure.index, clean(&failure.error))
                    .fg(CORAL)
                    .into(),
            );
        }
        if lines.is_empty() {
            lines.push(
                if session.complete {
                    "Profiled time is an estimate. Verify changes with profiling off."
                } else if !web {
                    "Waiting for the PHP command to finish."
                } else if status.active {
                    "Waiting for matching PHP requests. Static files use no slots."
                } else {
                    "Finishing in-flight profiles."
                }
                .fg(MUTED)
                .into(),
            );
        }
        let (key, button) = if session.refresh_error.is_some() {
            (" ! ", "Status unavailable · showing last known counts")
        } else if !web {
            (" CLI ", "pv profile -- php …")
        } else if status.active {
            (" Enter ", "Stop admission and finish in-flight requests")
        } else {
            (" Enter ", "Record again with these settings")
        };
        frame.render_widget(
            Line::from(vec![
                key.fg(BASE).bg(PINK).bold(),
                "  ".into(),
                button.fg(BRIGHT),
            ]),
            row(action, 0),
        );
        self.page = usize::from(diagnostics.height);
        self.scroll_limit = lines.len().saturating_sub(self.page);
        self.capture_scroll = self.capture_scroll.min(self.scroll_limit);
        frame.render_widget(
            Paragraph::new(lines.split_off(self.capture_scroll)),
            diagnostics,
        );
    }
}
