use super::*;

impl Detail {
    pub(super) fn profile(&self, frame: &mut Frame<'_>, area: Rect) -> usize {
        let wide = area.width >= 104 && area.height >= 20;
        let preview =
            if wide && area.height >= 24 && !self.report.calls.is_empty() && self.related.is_none()
            {
                (area.height / 3).min(13)
            } else {
                0
            };
        let [stats, chart, main] = Layout::vertical([
            Length(if area.height >= 17 { 3 } else { 2 }),
            Length(preview),
            Min(5),
        ])
        .areas(area);
        self.summary(frame, stats);
        if preview > 0 {
            self.mini_graph(frame, chart);
        }
        let (list, detail) = if wide {
            let [list, divider, detail] = Layout::horizontal([
                Fill(1),
                Length(3),
                Length(((u32::from(main.width) * 32 / 100) as u16).clamp(32, 54)),
            ])
            .areas(main);
            for row in divider.rows() {
                frame.render_widget(" │ ".fg(RULE), row);
            }
            (list, detail)
        } else {
            let [list, detail] =
                Layout::vertical([Min(4), Length(if main.height >= 13 { 5 } else { 3 })])
                    .areas(main);
            (list, detail)
        };
        let Some(function) = self.selected() else {
            rule(
                frame,
                row(list, 0),
                "No matching functions",
                "Esc clears the filter",
            );
            frame.render_widget(clip(&self.filter, list.width).fg(PINK), row(list, 2));
            return 1;
        };
        let metric = self.metric();
        let cost = &function.costs[self.metric];
        let calls = count(function.calls, "call");
        let mean = metric.display(cost.self_cost / function.calls as f64);
        let name_label = format!("#{}  {}", function.id, function.name);
        if wide {
            rule(
                frame,
                row(detail, 0),
                &format!("Function #{}", function.id),
                &calls,
            );
            let mut y = 2;
            let (namespace, method) = function
                .name
                .rsplit_once('\\')
                .unwrap_or(("", function.name.as_str()));
            if !namespace.is_empty() {
                frame.render_widget(clip(namespace, detail.width).fg(MUTED), row(detail, y));
                y += 1;
            }
            let lines = textwrap::wrap(method, usize::from(detail.width));
            for part in lines.iter().take(3) {
                frame.render_widget(part.as_ref().fg(GOLD).bold(), row(detail, y));
                y += 1;
            }
            y += 1;
            for (label, value, color) in [
                ("Inclusive", metric.display(cost.inclusive), BRIGHT),
                ("Self", metric.display(cost.self_cost), GOLD),
                ("Self / call", mean, BRIGHT),
                (
                    "Self wall",
                    format!("{:.1}%", function.self_wall_percent),
                    MINT,
                ),
                ("Recursion", function.max_recursion.to_string(), TEXT),
            ] {
                pair(frame, row(detail, y), label, &value, color);
                y += 1;
            }
            if let Some(call) = self.report.calls.get(self.call) {
                y += 1;
                rule(
                    frame,
                    row(detail, y),
                    "Call path",
                    &format!("@{}  ·  depth {}", self.call, call.depth),
                );
                y += 1;
                let mut path = Vec::new();
                let mut next = Some(self.call);
                while let Some(id) = next
                    && path.len() < usize::from(detail.height.saturating_sub(y))
                {
                    let call = &self.report.calls[id];
                    path.push(call.function);
                    next = call.parent;
                }
                for (index, id) in path.into_iter().rev().enumerate() {
                    let label = &self.report.analysis.functions[id].name;
                    let indent = " ".repeat(index.min(5) * 2);
                    let width = detail.width.saturating_sub(indent.len() as u16 + 2);
                    let branch = if index == 0 && next.is_some() {
                        "… "
                    } else {
                        "└ "
                    };
                    let ink = if id == function.id { GOLD } else { TEXT };
                    frame.render_widget(
                        Line::from(vec![
                            format!("{indent}{branch}").fg(RULE),
                            name(label, width).fg(ink),
                        ]),
                        row(detail, y),
                    );
                    y += 1;
                }
            }
        } else {
            frame.buffer_mut().set_style(detail, Style::new().bg(PANEL));
            let text = inset(detail, 1);
            let label = format!("{calls}   ·   {mean} mean");
            pair(
                frame,
                row(text, 0),
                &name(
                    &function.name,
                    text.width.saturating_sub(label.len() as u16 + 2),
                ),
                &label,
                GOLD,
            );
            let recursion = if function.max_recursion > 0 {
                format!("   ·   Recursion {}", function.max_recursion)
            } else {
                String::new()
            };
            let caption = if function.name.contains('\\') {
                format!("{name_label}{recursion}")
            } else {
                format!(
                    "#{}   ·   {} inclusive   ·   {} self{recursion}",
                    function.id,
                    metric.display(cost.inclusive),
                    metric.display(cost.self_cost)
                )
            };
            frame.render_widget(clip(&caption, text.width).fg(TEXT), row(text, 1));
            if let Some(call) = self.report.calls.get(self.call) {
                let (ids, pos) = self.occurrences();
                let path = call.parent.map_or_else(
                    || "Root".into(),
                    |p| {
                        let caller = &self.report.analysis.functions[self.report.calls[p].function];
                        name(&caller.name, text.width.saturating_sub(29))
                    },
                );
                frame.render_widget(
                    format!(
                        "{path}  →  @{}   ·   {} / {}",
                        self.call,
                        pos + 1,
                        ids.len()
                    )
                    .fg(MINT),
                    row(text, 2),
                );
                if detail.height >= 5 {
                    self.occurrence_strip(frame, row(text, 4));
                }
            }
        }
        if let Some(links) = &self.related {
            return self.relationships(frame, list, links);
        }
        self.function_table(frame, list)
    }

    fn summary(&self, frame: &mut Frame<'_>, area: Rect) {
        let data = &self.report.analysis;
        let mut fields = vec![(
            "Wall time",
            data.metrics[self.report.wall].display(data.metrics[self.report.wall].last),
            BRIGHT,
        )];
        let metric = |key: &str| data.metrics.iter().find(|m| m.key == key);
        let cpu = metric("ct").zip(metric("it"));
        let split = area.width >= 108 && cpu.is_some();
        if let Some((cpu, idle)) = cpu
            && !split
            && area.width >= 74
        {
            fields.push(("CPU", cpu.display(cpu.last), MINT));
            fields.push(("Off CPU", idle.display(idle.last), BLUE));
        }
        if let Some(memory) = metric("zm") {
            fields.push(("Zend Δ", memory.display(memory.last), BRIGHT));
        }
        fields.push((
            "Calls",
            HumanCount(data.metadata.recorded_call_count as u64).to_string(),
            BRIGHT,
        ));
        fields.push((
            "Functions",
            HumanCount(data.functions.len() as u64).to_string(),
            BRIGHT,
        ));
        if area.width >= 93 || fields.len() <= 4 {
            fields.push(("Metrics", data.metrics.len().to_string(), MINT));
        }
        let mut widths = vec![Fill(1); fields.len()];
        if split {
            widths.insert(1, Length(36));
        }
        let mut sections = Layout::horizontal(widths).split(area).to_vec();
        if split && let Some((cpu, idle)) = cpu {
            let band = sections.remove(1);
            let left = format!("CPU {}", cpu.display(cpu.last));
            let right = format!("Off {}", idle.display(idle.last));
            frame.render_widget(
                Line::from(vec![
                    left.fg(MINT).bold(),
                    "   ".into(),
                    right.fg(BLUE).bold(),
                ]),
                row(band, 0),
            );
            if cpu.last >= 0. && idle.last >= 0. && cpu.last + idle.last > 0. {
                let cpu_width = (31. * cpu.last / (cpu.last + idle.last)).round() as usize;
                frame.render_widget(
                    Line::from(vec![
                        "▄".repeat(cpu_width).fg(MINT),
                        "▄".repeat(31 - cpu_width).fg(BLUE),
                    ]),
                    row(band, 1),
                );
            }
        }
        for (area, (label, value, color)) in sections.into_iter().zip(fields) {
            stat(frame, area, label, value, color);
        }
    }

    fn function_table(&self, frame: &mut Frame<'_>, list: Rect) -> usize {
        let [title, area] = Layout::vertical([Length(1), Min(2)]).areas(list);
        let height = usize::from(area.height.saturating_sub(1));
        let visible = visible(self.functions.len(), self.selection, height);
        let metric = self.metric();
        let caption = format!(
            "{}  ·  {}–{} of {}",
            metric.key,
            visible.start + 1,
            visible.end,
            HumanCount(self.functions.len() as u64)
        );
        let heading = if self.filter.is_empty() {
            format!("Flat profile   /   {}", metric.name)
        } else {
            format!("Filter   /{}", self.filter)
        };
        rule(frame, title, &heading, &caption);
        let charts = area.width >= 76 && (frame.area().width >= 108 || area.width >= 84);
        let bar_width = if charts { (area.width / 8).min(18) } else { 0 };
        let mut widths = vec![Min(10), Length(7), Length(12), Length(12), Length(7)];
        let label = |title: &'static str, order| {
            if order == self.order {
                right(format!("{title} ↓").fg(PINK).bold())
            } else {
                right(title)
            }
        };
        let mut header = vec![
            "Function".into(),
            label("Calls", Order::Calls),
            label("Inclusive", Order::Inclusive),
            label("Self", Order::Own),
            right("Self wt"),
        ];
        if charts {
            widths.push(Length(bar_width));
            header.push("vs top".into());
        }
        let top = &self.report.analysis.functions[self.functions[0]];
        let peak = self.order.value(top, self.metric).max(f64::MIN_POSITIVE);
        let name_width = area
            .width
            .saturating_sub(44 + bar_width + u16::from(charts));
        let mut rows = Vec::new();
        for i in visible.clone() {
            let f = &self.report.analysis.functions[self.functions[i]];
            let cost = &f.costs[self.metric];
            let active = i == self.selection;
            let color = if active { GOLD } else { BRIGHT };
            let mut cells = vec![
                Cell::from(name(&f.name, name_width).fg(if active { BRIGHT } else { TEXT })),
                right(HumanCount(f.calls as u64).to_string().fg(MUTED)),
                right(metric.display(cost.inclusive)),
                right(metric.display(cost.self_cost).fg(color).bold()),
                right(format!("{:.1}%", f.self_wall_percent).fg(if active { GOLD } else { MUTED })),
            ];
            if charts {
                let ink = if active { GOLD } else { MINT };
                cells.push(Cell::from(bar(
                    self.order.value(f, self.metric) / peak,
                    bar_width,
                    ink,
                )));
            }
            rows.push(Row::new(cells));
        }
        table(
            frame,
            area,
            Row::new(header),
            rows,
            widths,
            self.selection - visible.start,
        );
        height
    }

    fn relationships(&self, frame: &mut Frame<'_>, area: Rect, links: &[usize]) -> usize {
        let Some(f) = self.selected() else {
            return 1;
        };
        let [heading, name_area, list] =
            Layout::vertical([Length(1), Length(2), Min(2)]).areas(area);
        rule(
            frame,
            heading,
            "Callers and callees",
            &format!("{} links", links.len()),
        );
        frame.render_widget(
            Paragraph::new(f.name.as_str())
                .fg(GOLD)
                .wrap(Wrap { trim: false }),
            name_area,
        );
        let height = usize::from(list.height.saturating_sub(1));
        let visible = visible(links.len(), self.relation, height);
        let count = |n: Option<&usize>| right(n.map_or_else(|| "·".into(), |n| n.to_string()));
        let rows = links[visible.clone()]
            .iter()
            .map(|&id| {
                let other = &self.report.analysis.functions[id];
                Row::new(vec![
                    Cell::from(format!("#{id}")),
                    name(&other.name, list.width.saturating_sub(33)).into(),
                    count(f.callers.get(&id)),
                    count(other.callers.get(&f.id)),
                ])
            })
            .collect();
        let head = Row::new(vec![
            Cell::from("ID"),
            "Function".into(),
            right("Calls in"),
            right("Calls out"),
        ]);
        table(
            frame,
            list,
            head,
            rows,
            vec![Length(6), Min(5), Length(10), Length(10)],
            self.relation - visible.start,
        );
        if links.is_empty() {
            frame.render_widget("No callers or callees".fg(MUTED), row(list, 1));
        }
        height
    }
}
