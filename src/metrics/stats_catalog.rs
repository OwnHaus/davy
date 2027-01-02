//! The first pass of a `metric_stats` read: the series documents of the
//! name, newest day first, each series told apart by its hash and kept
//! as its metric and group, not its key. A day the budget cuts is left
//! out whole, metrics, groups and series alike, so what was read is the
//! newest days complete. Each segment is closed once its series are read;
//! the rows pass opens the segments that name the series again, one at a
//! time. See "Queries" under "Metrics" in docs/design.md.

use super::{Filter, GroupKey, MAX_GROUPS, Pick, StatsQuery, matches, value};
use crate::metrics::{
    Kind,
    read::{self, Budget, MAX_SERIES, Opened, Part, Refused, refuse},
};
use anyhow::Result;
use jiff::civil::Date;
use std::{collections::HashMap, ops::ControlFlow, path::Path};

/// The most metrics a refusal lists.
const LISTED: usize = 10;

/// One metric of the name: a kind and a unit.
pub struct Metric {
    pub kind: Kind,
    pub unit: String,
    /// Whether the call's kind and unit let it in.
    asked: bool,
    groups: HashMap<GroupKey, u32>,
    /// The groups' keys by index.
    pub keys: Vec<GroupKey>,
}

/// One series as the read keeps it.
#[derive(Debug, Clone, Copy)]
struct Entry {
    metric: u32,
    /// Its group, `None` when the `where` leaves it out.
    group: Option<u32>,
    overflow: bool,
}

/// A segment that names the series, by day and number, with its dense
/// ids and the series they are.
pub struct Segment {
    pub day: Date,
    pub number: u32,
    ids: Vec<(u64, u32)>,
}

/// The series of the name, with the segments that name them.
#[derive(Default)]
pub struct Catalog {
    seen: HashMap<u128, u32>,
    series: Vec<Entry>,
    metrics: Vec<Metric>,
    of: HashMap<(Kind, String), u32>,
    /// Newest day first, each day's oldest segment first.
    pub segments: Vec<Segment>,
    /// The day the budget cut the read in.
    pub cut: Option<Date>,
    /// Segments that did not open and documents that did not read.
    pub skipped: u64,
}

/// Where a catalog was before a day, to go back to.
struct Mark {
    series: usize,
    segments: usize,
    /// Each metric's groups, one entry a metric.
    groups: Vec<usize>,
}

/// What a day's read stopped for.
enum Stop {
    Budget,
    Groups,
}

impl Catalog {
    /// The series documents of `q`'s name in `[from, to)`, newest day
    /// first, until `budget` passes. Refused as soon as a metric the
    /// call asks for has more than [`MAX_GROUPS`] groups.
    pub fn read(
        root: &Path,
        q: &StatsQuery,
        (from, to): (i64, i64),
        budget: &Budget,
    ) -> Result<Self> {
        let mut cat = Self::default();
        for day in read::days(root, from, to)? {
            let mark = cat.mark();
            match cat.day(root, day, q, budget)? {
                None => {}
                Some(Stop::Groups) => {
                    return refuse(format!(
                        "more than {MAX_GROUPS} groups: filter with a where or group by fewer keys"
                    ));
                }
                Some(Stop::Budget) => {
                    cat.back_to(&mark);
                    cat.cut = Some(day);
                    return Ok(cat);
                }
            }
        }
        Ok(cat)
    }

    /// Where the catalog is before a day: its series, segments, metrics
    /// and each metric's groups.
    fn mark(&self) -> Mark {
        Mark {
            series: self.series.len(),
            segments: self.segments.len(),
            groups: self.metrics.iter().map(|m| m.keys.len()).collect(),
        }
    }

    /// Leaves out what a day read after `mark`, so a metric, a group or a
    /// series only the cut day had is not there.
    fn back_to(&mut self, mark: &Mark) {
        let (series, metrics) = (mark.series, mark.groups.len());
        self.series.truncate(series);
        self.seen.retain(|_, at| (*at as usize) < series);
        self.segments.truncate(mark.segments);
        self.metrics.truncate(metrics);
        self.of.retain(|_, at| (*at as usize) < metrics);
        for (m, &groups) in self.metrics.iter_mut().zip(&mark.groups) {
            m.keys.truncate(groups);
            m.groups.retain(|_, g| (*g as usize) < groups);
        }
    }

    /// Reads the series documents of `day`, or stops.
    fn day(
        &mut self,
        root: &Path,
        day: Date,
        q: &StatsQuery,
        budget: &Budget,
    ) -> Result<Option<Stop>> {
        for number in read::segments(root, day)? {
            if budget.passed() {
                return Ok(Some(Stop::Budget));
            }
            let Ok(opened) = Opened::open(root, day, number) else {
                self.skipped += 1;
                continue;
            };
            let (mut ids, mut many) = (Vec::new(), false);
            let (all, skipped) = opened.series(q.project, Some(&q.name), budget, |doc| {
                if ids.len() >= MAX_SERIES {
                    return ControlFlow::Break(());
                }
                let hash = read::series_hash(&doc.key);
                let at = match self.seen.get(&hash) {
                    Some(at) => *at,
                    None if self.series.len() >= MAX_SERIES => return ControlFlow::Break(()),
                    None => {
                        let (entry, too_many) = self.entry(&doc.key, q);
                        if too_many {
                            many = true;
                            return ControlFlow::Break(());
                        }
                        let at = u32::try_from(self.series.len()).unwrap_or(u32::MAX);
                        self.series.push(entry);
                        self.seen.insert(hash, at);
                        at
                    }
                };
                ids.push((doc.id, at));
                ControlFlow::Continue(())
            })?;
            self.skipped += skipped;
            if many {
                return Ok(Some(Stop::Groups));
            }
            if !all {
                return Ok(Some(Stop::Budget));
            }
            if !ids.is_empty() {
                self.segments.push(Segment { day, number, ids });
            }
        }
        Ok(None)
    }

    /// The entry of a new series `key`, and whether its metric now has
    /// more groups than a read may.
    fn entry(&mut self, key: &crate::metrics::SeriesKey, q: &StatsQuery) -> (Entry, bool) {
        let next = u32::try_from(self.metrics.len()).unwrap_or(u32::MAX);
        let (kind, unit) = (key.kind(), key.unit().to_owned());
        let metric = *self.of.entry((kind, unit.clone())).or_insert(next);
        if metric == next {
            let asked =
                q.kind.is_none_or(|k| k == kind) && q.unit.as_deref().is_none_or(|u| u == unit);
            self.metrics.push(Metric {
                kind,
                unit,
                asked,
                groups: HashMap::new(),
                keys: Vec::new(),
            });
        }
        let m = &mut self.metrics[metric as usize];
        let wanted = m.asked && q.filters.iter().all(|f: &Filter| matches(key, f));
        let group = wanted.then(|| {
            let gk: GroupKey = q.by.iter().map(|b| value(key, b)).collect();
            let next = u32::try_from(m.keys.len()).unwrap_or(u32::MAX);
            let g = *m.groups.entry(gk.clone()).or_insert(next);
            if g == next {
                m.keys.push(gk);
            }
            g
        });
        let entry = Entry {
            metric,
            group,
            overflow: key.is_overflow(),
        };
        (entry, m.keys.len() > MAX_GROUPS)
    }

    /// The one metric of the name `q` asks for, `None` without a series,
    /// refused with the list when the name has more than one and `q`
    /// does not say which.
    pub fn metric(&self, q: &StatsQuery) -> Result<Option<u32>> {
        let mut asked: Vec<(u32, &Metric)> = (self.metrics.iter())
            .enumerate()
            .filter(|(_, m)| m.asked)
            .map(|(i, m)| (u32::try_from(i).unwrap_or(u32::MAX), m))
            .collect();
        match asked.len() {
            0 => return Ok(None),
            1 => return Ok(Some(asked[0].0)),
            _ => {}
        }
        asked.sort_by(|a, b| (a.1.kind.as_str(), &a.1.unit).cmp(&(b.1.kind.as_str(), &b.1.unit)));
        let mut parts = vec![
            Part::Sent(q.name.clone()),
            Part::Text(format!(" is {} metrics: ", asked.len())),
        ];
        for (k, (_, m)) in asked.iter().take(LISTED).enumerate() {
            if k > 0 {
                parts.push(Part::Text(", ".into()));
            }
            parts.push(Part::Text(format!("{} in ", m.kind.as_str())));
            parts.push(Part::Sent(m.unit.clone()));
        }
        if asked.len() > LISTED {
            parts.push(Part::Text(format!(" and {} more", asked.len() - LISTED)));
        }
        parts.push(Part::Text("; give its kind and unit".into()));
        Err(Refused(parts).into())
    }

    pub fn of(&self, metric: u32) -> &Metric {
        &self.metrics[metric as usize]
    }

    /// The series of `metric` the `where` matched.
    pub fn matched(&self, metric: u32) -> usize {
        (self.series.iter())
            .filter(|e| e.metric == metric && e.group.is_some())
            .count()
    }

    /// A segment's dense ids with their series and pick, for `metric`:
    /// its matched series, and its overflow series the `where` left out,
    /// read only to count `overflow`.
    pub fn picks(&self, seg: &Segment, metric: u32) -> HashMap<u64, (u32, Pick)> {
        (seg.ids.iter())
            .filter_map(|&(id, at)| {
                let e = self.series[at as usize];
                let pick = Pick {
                    group: e.group,
                    overflow: e.overflow,
                };
                (e.metric == metric && (e.group.is_some() || e.overflow))
                    .then_some((id, (at, pick)))
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "stats_catalog_tests.rs"]
mod tests;
