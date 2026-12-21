//! Selections are shared across views. Only an explicitly opened report has a
//! decoded trace. The flame graph is indexed on first use, never per frame.

use std::collections::HashMap;
use std::sync::OnceLock;

use super::super::{Function, Metric, Report};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Order {
    Own,
    Inclusive,
    Calls,
}

impl Order {
    pub fn value(self, function: &Function, metric: usize) -> f64 {
        match self {
            Self::Own => function.costs[metric].self_cost.abs(),
            Self::Inclusive => function.costs[metric].inclusive.abs(),
            Self::Calls => function.calls as f64,
        }
    }
}

#[derive(Default)]
pub(super) struct Flames {
    pub bars: Vec<Path>,
    pub levels: Vec<Vec<usize>>,
    pub by_call: Vec<usize>,
}

pub(super) struct Path {
    pub example: usize,
    pub count: usize,
    pub left: f64,
    pub width: f64,
    pub own: f64,
}

fn add_level(levels: &mut Vec<Vec<usize>>, depth: usize, index: usize) {
    if levels.len() == depth {
        levels.push(Vec::new());
    }
    levels[depth].push(index);
}

impl Flames {
    fn from_report(report: &Report) -> Self {
        // Two calls merge only if their entire parent path also matches.
        let mut result = Self::default();
        let mut ids = HashMap::new();
        for (example, call) in report.calls.iter().enumerate() {
            let parent = call.parent.map(|p| result.by_call[p]);
            let index = *ids.entry((parent, call.function)).or_insert_with(|| {
                let id = result.bars.len();
                result.bars.push(Path {
                    example,
                    count: 0,
                    left: 0.,
                    width: 0.,
                    own: 0.,
                });
                id
            });
            result.by_call.push(index);
            let bar = &mut result.bars[index];
            bar.count += 1;
            bar.width += report.inclusive(example, report.wall);
            bar.own += call.self_cost[report.wall];
        }

        // A path can gain new children on a later visit. Sort each level by
        // horizontal position so we can look up visible bars by binary search.
        let mut next = vec![0.; result.bars.len() + 1];
        for (index, path) in result.bars.iter_mut().enumerate() {
            let call = &report.calls[path.example];
            let parent = call.parent.map_or(0, |p| result.by_call[p] + 1);
            path.left = next[parent];
            next[parent] += path.width;
            next[index + 1] = path.left;
            add_level(&mut result.levels, call.depth, index);
        }
        for level in &mut result.levels {
            level.sort_by(|&a, &b| result.bars[a].left.total_cmp(&result.bars[b].left));
        }
        result
    }
}

pub(super) struct Detail {
    pub report: Report,
    pub metric: usize,
    pub order: Order,
    pub filter: String,
    pub functions: Vec<usize>,
    pub selection: usize,
    pub related: Option<Vec<usize>>,
    pub relation: usize,
    pub call: usize,
    pub event: usize,
    pub metadata_offset: usize,
    pub reveal: bool,
    pub levels: Vec<Vec<usize>>,
    pub zoom: f64,
    occurrences: Vec<Vec<usize>>,
    flames: OnceLock<Flames>,
}

pub(super) fn advance(cursor: usize, delta: isize, len: usize) -> usize {
    cursor
        .saturating_add_signed(delta)
        .min(len.saturating_sub(1))
}

impl Detail {
    pub fn new(report: Report) -> Self {
        let mut levels = Vec::new();
        let mut occurrences = vec![Vec::new(); report.analysis.functions.len()];
        for (id, call) in report.calls.iter().enumerate() {
            occurrences[call.function].push(id);
            add_level(&mut levels, call.depth, id);
        }
        let mut detail = Self {
            metric: report.wall,
            report,
            order: Order::Own,
            filter: String::new(),
            functions: Vec::new(),
            selection: 0,
            related: None,
            relation: 0,
            call: 0,
            event: 0,
            metadata_offset: 0,
            reveal: false,
            levels,
            zoom: 1.,
            occurrences,
            flames: OnceLock::new(),
        };
        detail.rank(None);
        detail
    }

    pub fn flames(&self) -> &Flames {
        self.flames
            .get_or_init(|| Flames::from_report(&self.report))
    }

    pub fn metric(&self) -> &Metric {
        &self.report.analysis.metrics[self.metric]
    }

    pub fn selected(&self) -> Option<&Function> {
        self.functions
            .get(self.selection)
            .map(|&id| &self.report.analysis.functions[id])
    }

    pub fn rank(&mut self, keep: Option<usize>) {
        let query = self.filter.to_lowercase();
        let functions = &self.report.analysis.functions;
        self.functions = functions
            .iter()
            .filter(|f| query.is_empty() || f.name.to_lowercase().contains(&query))
            .map(|f| f.id)
            .collect();
        let order = self.order;
        let metric = self.metric;
        self.functions.sort_by(|&a, &b| {
            order
                .value(&functions[b], metric)
                .total_cmp(&order.value(&functions[a], metric))
        });
        self.related = None;
        if let Some(index) = keep.and_then(|id| self.functions.iter().position(|&i| i == id)) {
            self.selection = index;
        } else {
            self.select_function(0);
        }
    }

    pub fn select_function(&mut self, position: usize) {
        self.selection = position;
        if let Some(f) = self.selected()
            && let Some(id) = self.occurrences[f.id]
                .iter()
                .rev()
                .copied()
                .max_by(|&a, &b| {
                    let cost = |index: usize| self.report.calls[index].self_cost[self.metric].abs();
                    cost(a).total_cmp(&cost(b))
                })
        {
            self.call = id;
            self.event = self.report.calls[id].start;
        }
    }

    pub fn focus_function(&mut self, id: usize) {
        self.related = None;
        if !self.functions.contains(&id) {
            self.filter.clear();
            self.rank(Some(id));
        }
        if let Some(index) = self.functions.iter().position(|&i| i == id) {
            self.select_function(index);
        }
    }

    pub fn inspect(&mut self) {
        let Some(f) = self.selected() else { return };
        let count = |other: &Function| {
            f.callers.get(&other.id).copied().unwrap_or(0)
                + other.callers.get(&f.id).copied().unwrap_or(0)
        };
        let all = &self.report.analysis.functions;
        let mut links: Vec<_> = all
            .iter()
            .filter(|other| count(other) != 0)
            .map(|other| other.id)
            .collect();
        links.sort_by_key(|&id| std::cmp::Reverse(count(&all[id])));
        self.related = Some(links);
        self.relation = 0;
    }

    pub fn select_call(&mut self, id: usize) {
        let function = self.report.calls[id].function;
        if self.selected().is_none_or(|f| f.id != function) {
            if let Some(position) = self.functions.iter().position(|&i| i == function) {
                self.selection = position;
            } else {
                self.filter.clear();
                self.rank(Some(function));
            }
        }
        self.related = None;
        self.call = id;
        self.event = self.report.calls[id].start;
    }

    pub fn occurrences(&self) -> (&[usize], usize) {
        let ids = &self.occurrences[self.report.calls[self.call].function];
        (ids, ids.binary_search(&self.call).expect("indexed call"))
    }

    pub fn occurrence(&mut self, delta: isize) {
        let (ids, current) = self.occurrences();
        self.select_call(ids[advance(current, delta, ids.len())]);
    }

    pub fn level(&mut self, parent: bool, flame: bool) {
        let call = &self.report.calls[self.call];
        if parent {
            if let Some(index) = call.parent {
                self.select_call(index);
            }
        } else if flame {
            let graph = self.flames();
            let id = graph.by_call[self.call];
            if let Some(next) = graph.levels.get(call.depth + 1)
                && let Some(child) = next.iter().map(|&i| &graph.bars[i]).find(|path| {
                    self.report.calls[path.example]
                        .parent
                        .is_some_and(|p| graph.by_call[p] == id)
                })
            {
                self.select_call(child.example);
            }
        } else if call.end > call.start + 1 {
            self.select_call(self.call + 1);
        }
    }

    pub fn neighbor(&mut self, delta: isize, flame: bool) {
        let depth = self.report.calls[self.call].depth;
        let next = if flame {
            let graph = self.flames();
            let ids = &graph.levels[depth];
            let id = graph.by_call[self.call];
            let position = ids.iter().position(|&i| i == id).expect("indexed flame");
            let next = ids[advance(position, delta, ids.len())];
            if next == id {
                return;
            }
            graph.bars[next].example
        } else {
            let ids = &self.levels[depth];
            let position = ids.binary_search(&self.call).expect("indexed call");
            ids[advance(position, delta, ids.len())]
        };
        self.select_call(next);
    }
}

#[cfg(test)]
mod tests {
    use camino_tempfile::tempdir;
    use crossterm::event::KeyCode::{Char, Enter};

    use super::super::super::read;
    use super::super::super::tests::{TRACE, fixture};
    use super::super::Tab;
    use super::Detail;

    #[test]
    fn flame_paths_merge_calls_under_the_same_parent_only() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let report = read(&fixture(directory.path(), TRACE)?)?;
        let mut detail = Detail::new(report);
        let graph = detail.flames();
        // The recursive call to the outer function is its own span under lookup.
        assert_eq!(graph.by_call, [0, 1, 2, 1]);
        assert_eq!(graph.levels, [vec![0], vec![1], vec![2]]);
        let bars: Vec<_> = graph
            .bars
            .iter()
            .map(|p| (p.count, p.left, p.width, p.own))
            .collect();
        assert_eq!(
            bars,
            [
                (1, 0., 8000., 3000.),
                (2, 0., 5000., 3000.),
                (1, 0., 2000., 2000.)
            ]
        );
        detail.select_call(3);
        detail.key(Tab::Flame, Char('m'), 0, 0);
        assert_eq!(detail.metric().key, "zm");
        assert_eq!(detail.call, 3);
        assert_eq!(detail.report.inclusive(detail.call, detail.metric), -2.5);
        detail.level(false, true);
        assert_eq!(detail.call, 2);
        detail.level(true, true);
        assert_eq!(detail.call, 1);
        detail.key(Tab::Profile, Enter, 0, 0);
        assert_eq!(detail.related, Some(vec![0]));
        detail.key(Tab::Profile, Enter, 0, 0);
        assert_eq!(detail.selected().unwrap().id, 0);
        Ok(())
    }
}
