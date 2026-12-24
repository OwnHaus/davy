//! The logs a query matches grouped by one field: the values with the most
//! logs, over hot and cold days alike, for `count_logs` with `by` and
//! `davy logs --count --by`. See "Aggregations over logs" in
//! docs/design.md.

use super::{
    LogQuery,
    cold::{self, ColdScan, Parts, Scan},
    days, retrying,
};
use anyhow::{Result, ensure};
use serde_json::{Map, Value};
use std::{
    borrow::Cow,
    path::Path,
    time::{Duration, Instant},
};

use tally::Tally;
pub use tally::{Key, Ranked, Top};

/// Values a grouped count keeps at most, and with buckets per value.
pub const MAX_VALUES: usize = 10_000;
pub const MAX_VALUES_PER_BUCKET: usize = 1_000;
/// Values a grouped count lists at most.
pub const MAX_TOP: usize = 100;
/// Characters of a value kept; longer values are cut.
pub const MAX_VALUE_CHARS: usize = 200;
/// Parts and bytes of an attribute path at most.
pub const MAX_PATH_PARTS: usize = 16;
pub const MAX_PATH_BYTES: usize = 256;

/// The field a count groups by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupBy {
    Level,
    Service,
    Pattern,
    Project,
    /// The path of an attribute, its parts split by dots, none empty.
    Attribute(String),
}

impl GroupBy {
    /// `level`, `service`, `pattern`, `project` or `attributes.<path>`,
    /// the path at most [`MAX_PATH_PARTS`] parts and [`MAX_PATH_BYTES`].
    pub fn parse(s: &str) -> Result<Self, String> {
        let by = match s {
            "level" => Self::Level,
            "service" => Self::Service,
            "pattern" => Self::Pattern,
            "project" => Self::Project,
            _ => match s.strip_prefix("attributes.") {
                Some(path) if path.split('.').all(|p| !p.is_empty()) => {
                    let parts = path.split('.').count();
                    if parts > MAX_PATH_PARTS || path.len() > MAX_PATH_BYTES {
                        return Err(format!(
                            "cannot group by an attribute path of {parts} parts and {} bytes: a path has at most {MAX_PATH_PARTS} parts and {MAX_PATH_BYTES} bytes",
                            path.len()
                        ));
                    }
                    Self::Attribute(path.to_owned())
                }
                _ => {
                    return Err(format!(
                        "cannot group by {s:?}: by takes level, service, pattern, project or attributes.<path>, such as attributes.res.statusCode"
                    ));
                }
            },
        };
        Ok(by)
    }

    /// The name `parse` takes.
    pub fn name(&self) -> String {
        match self {
            Self::Level => "level".into(),
            Self::Service => "service".into(),
            Self::Pattern => "pattern".into(),
            Self::Project => "project".into(),
            Self::Attribute(path) => format!("attributes.{path}"),
        }
    }
}

/// What a grouped count groups by and lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grouping {
    pub by: GroupBy,
    /// How many values to list, 1 to [`MAX_TOP`].
    pub top: usize,
    /// Whether each value gets buckets of its own.
    pub per_bucket: bool,
}

impl Grouping {
    /// Values listed when the call names no top.
    pub const TOP: usize = 10;

    /// Groups by the field `by` names, listing `top` values, [`Self::TOP`]
    /// when none, each with its own buckets with `per_bucket`.
    pub fn new(by: &str, top: Option<usize>, per_bucket: bool) -> Result<Self, String> {
        let top = top.unwrap_or(Self::TOP);
        if !(1..=MAX_TOP).contains(&top) {
            return Err(format!("top is 1 to {MAX_TOP}, not {top}"));
        }
        Ok(Self {
            by: GroupBy::parse(by)?,
            top,
            per_bucket,
        })
    }
}

/// The logs a query matched, per bucket and per value of one field.
#[derive(Debug, PartialEq, Eq)]
pub struct Grouped {
    pub by: GroupBy,
    pub from: i64,
    pub step: i64,
    pub counts: Vec<u64>,
    pub top: Top,
    /// What it read of the cold tier, none if it read no cold file.
    pub cold: Option<ColdScan>,
    /// When the budget or the store stopped the read: from the window's
    /// start to here, logs may be missing from every number.
    pub unscanned_to: Option<i64>,
}

/// The counts a pass adds to: per bucket and per value.
pub(super) struct Acc {
    pub(super) from: i64,
    pub(super) step: i64,
    pub(super) counts: Vec<u64>,
    pub(super) tally: Tally,
}

impl Acc {
    /// The bucket of `ts`, if it lies in the window's buckets.
    pub(super) fn bucket(&self, ts: i64) -> Option<usize> {
        let b = ts.checked_sub(self.from)?.checked_div(self.step)?;
        usize::try_from(b).ok().filter(|b| *b < self.counts.len())
    }

    /// Counts `n` logs of bucket `b` with `key`, `None` for no value. Text
    /// is cut to [`MAX_VALUE_CHARS`].
    pub(super) fn add(&mut self, b: usize, key: Option<KeyRef<'_>>, n: u64) {
        self.counts[b] += n;
        match key {
            Some(KeyRef::Num(v)) => self.tally.add_num(v, b, n),
            Some(KeyRef::Text(v)) => self.tally.add_text(cut(v), b, n),
            None => self.tally.add_missing(n),
        }
    }
}

/// A value as a pass finds it, before the tally keeps it.
#[derive(Clone, Copy)]
pub(super) enum KeyRef<'a> {
    Num(u64),
    Text(&'a str),
}

/// When the budget of a grouped count runs out, for the reads it cuts.
#[derive(Clone, Copy)]
pub(super) struct Deadline(Instant);

impl Deadline {
    /// `budget` from `began`; a budget too large to add means none, and a
    /// day from then will do.
    fn new(began: Instant, budget: Duration) -> Self {
        Self(
            began
                .checked_add(budget)
                .unwrap_or_else(|| began + Duration::from_hours(24)),
        )
    }

    /// Whether it passed. Cheap enough to ask before each log read.
    pub(super) fn passed(self) -> bool {
        checks_spent() || Instant::now() >= self.0
    }
}

#[cfg(test)]
thread_local! {
    /// How many looks at a grouped count's deadline on this thread find
    /// it ahead, for a test that needs the cut after a set number of logs.
    pub(super) static CHECKS_LEFT: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Whether a test's [`CHECKS_LEFT`] ran out; never outside tests.
fn checks_spent() -> bool {
    #[cfg(test)]
    if let Some(left) = CHECKS_LEFT.get() {
        CHECKS_LEFT.set(Some(left.saturating_sub(1)));
        return left == 0;
    }
    false
}

/// What `q` matches from `q.since` to `q.until`, grouped as `g` says.
pub fn group(root: &Path, q: &LogQuery, g: &Grouping) -> Result<Grouped> {
    group_for(root, q, g, cold::BUDGET)
}

/// [`group`] with a budget of `budget` for the whole call, a retry after
/// a day changed tier included.
pub fn group_for(root: &Path, q: &LogQuery, g: &Grouping, budget: Duration) -> Result<Grouped> {
    ensure!(
        (1..=MAX_TOP).contains(&g.top),
        "top is 1 to {MAX_TOP}, not {}",
        g.top
    );
    let began = Instant::now();
    retrying(|| group_once(root, q, g, (began, budget)))
}

fn group_once(
    root: &Path,
    q: &LogQuery,
    g: &Grouping,
    (began, budget): (Instant, Duration),
) -> Result<Grouped> {
    ensure!(q.since <= q.until, "the count starts after it ends");
    let deadline = Deadline::new(began, budget);
    let (from, step) = super::histogram::buckets_for(q.since, q.until);
    let len = usize::try_from((q.until - from) / step + 1)?;
    let (cap, per) = if g.per_bucket {
        (MAX_VALUES_PER_BUCKET, len)
    } else {
        (MAX_VALUES, 0)
    };
    let mut acc = Acc {
        from,
        step,
        counts: vec![0; len],
        tally: Tally::new(cap, per),
    };
    let mut scan = Scan::with_clock(q, budget, began);
    let mut cut = None;
    for day in cold::days(root, q.since, q.until)? {
        if scan.out_of_time() {
            break;
        }
        let parts = Parts::of(root, day)?;
        if let Some(d) = parts.hot.then(|| days::one(root, day)).flatten()
            && !hot::day(&d?, q, &g.by, &mut acc, deadline)?
        {
            parts.unchanged(root)?;
            let end = day
                .tomorrow()
                .map_or(i64::MAX, |d| crate::time::midnight(d) - 1);
            cut = Some(end.min(q.until));
            break;
        }
        cold::group(&mut scan, root, &parts, (&g.by, deadline), &mut acc)?;
        parts.unchanged(root)?;
    }
    let total = acc.counts.iter().sum();
    Ok(Grouped {
        by: g.by.clone(),
        from,
        step,
        counts: acc.counts,
        top: acc.tally.top(g.top, total),
        unscanned_to: cut.or(scan.unscanned_to()),
        cold: scan.finish(),
    })
}

/// The value of the attribute at `path` in `attributes` as text, `None`
/// when it is absent or null. At each object the longest run of the
/// remaining parts that is a key wins, so a flat key such as
/// `http.status_code` and a nested one are both found.
pub(crate) fn attribute<'v>(attributes: &'v Value, path: &str) -> Option<Cow<'v, str>> {
    attribute_in(attributes.as_object()?, path)
}

/// [`attribute`] in the object `map`.
pub(crate) fn attribute_in<'v>(map: &'v Map<String, Value>, path: &str) -> Option<Cow<'v, str>> {
    match find(map, path)? {
        Value::Null => None,
        Value::String(s) => Some(Cow::Borrowed(s)),
        other => Some(Cow::Owned(other.to_string())),
    }
}

/// The value at `path`, which is not empty, in the object `map`. At each
/// object the longest leading run of parts that is a key wins, and the
/// rest is looked up in its value, with no going back: each key tried is a
/// slice of `path`, so an object costs at most one lookup per part.
fn find<'v>(mut map: &'v Map<String, Value>, mut path: &str) -> Option<&'v Value> {
    loop {
        let dots = path.rmatch_indices('.').map(|(at, _)| at);
        let (end, inner) = std::iter::once(path.len())
            .chain(dots)
            .find_map(|end| Some((end, map.get(&path[..end])?)))?;
        match path.get(end + 1..) {
            Some(rest) => (map, path) = (inner.as_object()?, rest),
            None => return Some(inner),
        }
    }
}

/// `text` cut to [`MAX_VALUE_CHARS`] characters, on a character boundary.
pub(crate) fn cut(text: &str) -> &str {
    text.char_indices()
        .nth(MAX_VALUE_CHARS)
        .map_or(text, |(at, _)| &text[..at])
}

#[path = "aggregate_counts.rs"]
mod counts;
#[path = "aggregate_hot.rs"]
mod hot;
#[path = "aggregate_tally.rs"]
mod tally;
pub use counts::{Group, GroupedCounts};

#[cfg(test)]
#[path = "aggregate_tests.rs"]
mod tests;
