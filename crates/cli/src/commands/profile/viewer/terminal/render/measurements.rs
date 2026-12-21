use super::*;

impl Detail {
    pub(super) fn metrics(&self, frame: &mut Frame<'_>, area: Rect) -> usize {
        let data = &self.report.analysis;
        let call = self.report.calls.get(self.call);
        let wide = area.width >= 100;
        let tall = area.height >= 22;
        let mut catalog = Vec::new();
        for (label, keys) in [
            ("Not recorded", &data.unrecorded_metrics),
            ("Platform unavailable", &data.unavailable_metrics),
        ] {
            let values = if keys.is_empty() {
                "none".to_owned()
            } else {
                keys.join(" ")
            };
            let width = usize::from(area.width) - label.len() - 2;
            for (i, part) in textwrap::wrap(&values, width).into_iter().enumerate() {
                let indent = if i == 0 {
                    format!("{label}  ")
                } else {
                    " ".repeat(label.len() + 2)
                };
                catalog.push(Line::from(vec![
                    indent.fg(MUTED),
                    part.into_owned().fg(TEXT),
                ]));
            }
        }
        let [heading, list, summary, legend] = Layout::vertical([
            Length(if tall { 2 } else { 1 }),
            Min(4),
            Length(if tall { 7 } else { 5 }),
            Length(catalog.len() as u16),
        ])
        .areas(area);
        let caption = if let Some(call) = call {
            format!(
                "@{}   {}",
                self.call,
                name(&data.functions[call.function].name, area.width / 2)
            )
        } else {
            "Function totals".to_owned()
        };
        rule(
            frame,
            row(heading, 0),
            &format!("{} metrics captured", data.metrics.len()),
            &caption,
        );
        let height = list.height.saturating_sub(1) as usize;
        let visible = visible(data.metrics.len(), self.metric, height);
        let mut head = vec![Cell::from("Key"), "Metric".into(), right("Full run")];
        let mut widths = vec![Length(5), Min(10), Length(13)];
        if wide {
            head.extend([right("Min"), right("Max")]);
            widths.extend([Length(13), Length(13)]);
        }
        if call.is_some() {
            head.extend([right("Call"), right("Self")]);
            widths.extend([Length(13), Length(13)]);
        }
        let mut rows = Vec::new();
        for i in visible.clone() {
            let m = &data.metrics[i];
            let ink = if self.metric == i { PINK } else { MINT };
            let mut cells = vec![
                Cell::from(m.key.fg(ink).bold()),
                m.name.into(),
                right(m.display(m.last).fg(BRIGHT)),
            ];
            if wide {
                cells.extend([
                    right(m.display(m.minimum).fg(MUTED)),
                    right(m.display(m.maximum).fg(MUTED)),
                ]);
            }
            if let Some(call) = call {
                cells.extend([
                    right(m.display(self.report.inclusive(self.call, i)).fg(GOLD)),
                    right(m.display(call.self_cost[i])),
                ]);
            }
            rows.push(Row::new(cells));
        }
        table(
            frame,
            list,
            Row::new(head),
            rows,
            widths,
            self.metric - visible.start,
        );
        frame
            .buffer_mut()
            .set_style(summary, Style::new().bg(PANEL));
        let card = inset(summary, 1);
        let metric = self.metric();
        let title = format!("{}   {}", metric.key, metric.name);
        rule(frame, row(card, 0), &title, metric.unit);
        let [left, right] = Layout::horizontal([Fill(1), Fill(1)])
            .spacing(3)
            .areas(card);
        pair(
            frame,
            row(left, 1),
            "Min",
            &metric.minimum.to_string(),
            BLUE,
        );
        pair(
            frame,
            row(left, 2),
            "Max",
            &metric.maximum.to_string(),
            MINT,
        );
        pair(
            frame,
            row(left, 3),
            "Last",
            &metric.last.to_string(),
            BRIGHT,
        );
        if let Some(call) = call {
            let value = |id: usize| self.report.events[id].readings[self.metric].to_string();
            pair(frame, row(right, 1), "Entry", &value(call.start), TEXT);
            pair(frame, row(right, 2), "Exit", &value(call.end), TEXT);
            pair(
                frame,
                row(right, 3),
                "Self",
                &call.self_cost[self.metric].to_string(),
                GOLD,
            );
            if tall {
                let [label, chart] = Layout::horizontal([Length(14), Min(1)]).areas(row(card, 5));
                frame.render_widget(
                    if self.metric == self.report.wall {
                        "Call depth"
                    } else {
                        "Cumulative"
                    }
                    .fg(MUTED),
                    label,
                );
                self.series(frame, chart);
            }
        }
        frame.render_widget(Paragraph::new(catalog), legend);
        height
    }

    pub(super) fn events(&self, frame: &mut Frame<'_>, area: Rect) -> usize {
        let [title, list, _, footer] =
            Layout::vertical([Length(1), Min(3), Length(1), Length(5)]).areas(area);
        let metric = self.metric();
        let events = &self.report.events;
        let caption = format!(
            "{} ({})   ·   {} / {}",
            metric.key,
            metric.unit,
            self.event + 1,
            events.len()
        );
        rule(frame, title, "Raw events", &caption);
        let height = list.height.saturating_sub(1) as usize;
        let visible = visible(events.len(), self.event, height);
        let wide = area.width >= 95;
        let mut header = vec![
            right("Event"),
            right("Call"),
            Cell::from("Edge"),
            right("Depth"),
        ];
        let mut widths = vec![Length(7), Length(8), Length(7), Length(5)];
        if wide {
            header.extend([right("ID"), right("Wall")]);
            widths.extend([Length(6), Length(12)]);
        }
        header.extend([Cell::from("Function"), right(metric.key.fg(MINT))]);
        widths.extend([Min(6), Length(16)]);
        let mut rows = Vec::new();
        for i in visible.clone() {
            let event = &events[i];
            let call = &self.report.calls[event.call];
            let (boundary, ink) = if call.start == i {
                ("↘ Enter", MINT)
            } else {
                ("↗ Exit", GOLD)
            };
            let mut cells = vec![
                right(i.to_string().fg(MUTED)),
                right(format!("@{}", event.call)),
                Cell::from(boundary.fg(ink)),
                right(call.depth.to_string()),
            ];
            if wide {
                let wall = &self.report.analysis.metrics[self.report.wall];
                cells.extend([
                    right(format!("#{}", call.function)),
                    right(wall.display(event.readings[self.report.wall]).fg(MUTED)),
                ]);
            }
            let width = area.width.saturating_sub(if wide { 71 } else { 51 });
            cells.push(name(&self.report.analysis.functions[call.function].name, width).into());
            cells.push(right(event.readings[self.metric].to_string().fg(BRIGHT)));
            rows.push(Row::new(cells));
        }
        table(
            frame,
            list,
            Row::new(header),
            rows,
            widths,
            self.event - visible.start,
        );
        let call = &self.report.calls[self.call];
        let function = &self.report.analysis.functions[call.function];
        let footer = inset_panel(frame, footer);
        rule(
            frame,
            row(footer, 0),
            &format!("#{}  {}", function.id, function.name),
            &format!("Events {} ↔ {}", call.start, call.end),
        );
        let [left, right] = Layout::horizontal([Fill(1), Fill(1)])
            .spacing(2)
            .areas(footer);
        let value = |id: usize| events[id].readings[self.metric].to_string();
        pair(frame, row(left, 1), "Entry", &value(call.start), MINT);
        pair(frame, row(left, 2), "Exit", &value(call.end), GOLD);
        pair(
            frame,
            row(right, 1),
            "Inclusive",
            &self.report.inclusive(self.call, self.metric).to_string(),
            BRIGHT,
        );
        pair(
            frame,
            row(right, 2),
            "Self",
            &call.self_cost[self.metric].to_string(),
            BRIGHT,
        );
        frame.render_widget(
            format!(
                "{}   ·   raw {}   ·   cumulative readings",
                metric.name, metric.unit
            )
            .fg(MUTED),
            row(footer, 4),
        );
        height
    }

    pub(super) fn metadata(&mut self, frame: &mut Frame<'_>, area: Rect) -> (usize, usize) {
        let [header, list, notice] = Layout::vertical([Length(2), Min(1), Length(3)]).areas(area);
        let data = if self.reveal {
            &self.report.private
        } else {
            &self.report.analysis.metadata
        };
        let fields = serde_json::to_value(data).expect("SPX metadata contains only JSON fields");
        let mut lines = Vec::new();
        const LABEL: usize = 24;
        for (key, value) in fields.as_object().expect("metadata object") {
            let value = match value.as_str() {
                Some(text) => clean(text),
                None if key == "enabled_metrics" => data.enabled_metrics.join("  "),
                None => value.to_string(),
            };
            let color = if value.contains(HIDDEN) {
                LILAC
            } else if value == "n/a" || value == "null" {
                MUTED
            } else {
                BRIGHT
            };
            for (i, part) in textwrap::wrap(&value, usize::from(list.width) - LABEL)
                .iter()
                .enumerate()
            {
                let label = if i == 0 { key.as_str() } else { "" };
                lines.push(Line::from(vec![
                    format!("{label:<LABEL$}").fg(MINT),
                    part.to_string().fg(color),
                ]));
            }
        }
        let height = usize::from(list.height);
        let max = lines.len().saturating_sub(height);
        self.metadata_offset = self.metadata_offset.min(max);
        let state = if self.reveal {
            "Private fields visible"
        } else {
            "Private fields hidden"
        };
        rule(
            frame,
            row(header, 0),
            "SPX metadata",
            &format!(
                "{state}   ·   {}–{} / {}",
                self.metadata_offset + 1,
                (self.metadata_offset + height).min(lines.len()),
                lines.len()
            ),
        );
        frame.render_widget(Paragraph::new(lines.split_off(self.metadata_offset)), list);
        let note = inset_panel(frame, notice);
        frame.render_widget(
            "exec_ts is in Unix seconds. wall_time_ms stores microseconds.".fg(MUTED),
            row(note, 0),
        );
        frame.render_widget(
            "peak_memory_usage is the Zend byte count at shutdown.".fg(MUTED),
            row(note, 1),
        );
        frame.render_widget(
            if self.reveal {
                "r   Hide now   ·   Leaving this tab hides private fields.".fg(GOLD)
            } else {
                "r   Reveal command arguments, paths and request details".fg(PINK)
            },
            row(note, 2),
        );
        (height, max)
    }
}
