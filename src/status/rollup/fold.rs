//! The fold of one monitor's day: which milliseconds were unseen, under
//! maintenance, down or up. It reads no table, so the rows the sweep
//! stores and the days the view computes live come from the same code.

use crate::status::Day;

/// A span of time, start inclusive and end exclusive, in Unix ms.
pub type Span = (i64, i64);

/// What the fold knows of the time before the day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Before {
    /// The monitor's last check before the day.
    Check(i64),
    /// The monitor's first check is in the day or later, or it has none:
    /// it was not seen before the day.
    Never,
    /// No check before the day is stored any more, as it was deleted: the
    /// stretch from midnight to the day's first check is judged alone.
    Gone,
}

/// One monitor's day as stored, for the fold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    pub day: Day,
    /// The time of the fold: the day's end for a closed day, or now for
    /// today, which counts only the part that has passed.
    pub now: i64,
    pub created_at: i64,
    /// An HTTP check, whose gaps between checks are unseen; a heartbeat
    /// is judged by its incidents alone.
    pub http: bool,
    pub before: Before,
    /// The times of the checks in the day, in any order.
    pub checks: Vec<i64>,
    /// The first check from the day's end, if one is stored.
    pub next: Option<i64>,
    /// The interval in force from each time, `(since, every_ms)`, by
    /// `since`. A time before the first row takes the first row's.
    pub every: Vec<(i64, i64)>,
    /// The monitor's incidents that touch the day, `(started, resolved)`.
    pub incidents: Vec<(i64, Option<i64>)>,
    /// Each component on the monitor with its published maintenance
    /// windows.
    pub components: Vec<(i64, Vec<Span>)>,
}

/// The fold of a day: the measured values of the monitor, and the
/// maintenance of each component.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rolled {
    pub unseen_ms: i64,
    pub down_ms: i64,
    pub components: Vec<ComponentDay>,
}

/// A component's maintenance in a day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComponentDay {
    pub component: i64,
    /// Whether a maintenance window touches the day, so it has a row.
    pub touched: bool,
    pub maint_ms: i64,
    /// The down time inside the maintenance.
    pub maint_down_ms: i64,
}

/// How many intervals a gap between two HTTP checks passes before it
/// is unseen: Davy was not running.
const GAP_INTERVALS: i64 = 3;

/// Folds `i` into its parts, in this order: unseen, maintenance, down,
/// up. A millisecond belongs to the first part that claims it, and
/// every span is clamped to the day and to `now`, so a clock that stepped
/// back makes no negative span.
pub fn fold(i: &Input) -> Rolled {
    let day = (i.day.start(), i.day.end().min(i.now));
    let unseen = clamp(unseen(i, day), day);
    let down = minus(&clamp(down(i, day), day), &unseen);
    let components = i
        .components
        .iter()
        .map(|(component, windows)| {
            let windows = clamp(windows.clone(), (i.day.start(), i.day.end()));
            let maint = minus(&clamp(windows.clone(), day), &unseen);
            ComponentDay {
                component: *component,
                touched: !windows.is_empty(),
                maint_ms: length(&maint),
                maint_down_ms: length(&both(&maint, &down)),
            }
        })
        .collect();
    Rolled {
        unseen_ms: length(&unseen),
        down_ms: length(&down),
        components,
    }
}

/// The unseen spans: before the monitor existed or was first seen, and
/// for an HTTP check each gap longer than [`GAP_INTERVALS`] times the
/// largest interval in force during it, past its first one.
fn unseen(i: &Input, (start, end): Span) -> Vec<Span> {
    let mut checks = i.checks.clone();
    checks.sort_unstable();
    let first = checks.first().copied();
    let mut out = vec![(start, i.created_at)];
    if i.before == Before::Never {
        out.push((start, first.unwrap_or(end)));
    }
    if !i.http {
        return out;
    }
    let next = i.next.unwrap_or(i.now);
    match i.before {
        Before::Check(at) => checks.insert(0, at),
        Before::Gone => {
            // The gap began before midnight, so its first interval is
            // already past.
            let to = first.unwrap_or(next);
            if to - start > GAP_INTERVALS * every(i, start, to) {
                out.push((start, to));
            }
        }
        Before::Never => {}
    }
    if !checks.is_empty() {
        checks.push(next);
    }
    for pair in checks.windows(2) {
        let [from, to] = [pair[0], pair[1]];
        let every = every(i, from, to);
        if to - from > GAP_INTERVALS * every {
            out.push((from.saturating_add(every), to));
        }
    }
    out
}

/// The largest interval in force from `from` to `to`, in ms. A check is
/// due by the interval in force when it is due, so a gap in which the
/// interval was raised is judged by the raised one.
fn every(i: &Input, from: i64, to: i64) -> i64 {
    let at_from = i
        .every
        .iter()
        .take_while(|(since, _)| *since <= from)
        .last()
        .or(i.every.first())
        .map_or(0, |(_, ms)| *ms);
    i.every
        .iter()
        .filter(|(since, _)| (from..to).contains(since))
        .map(|(_, ms)| *ms)
        .fold(at_from, i64::max)
}

/// The incident spans, an open one counting to the end of what is folded.
fn down(i: &Input, (_, end): Span) -> Vec<Span> {
    i.incidents
        .iter()
        .map(|(from, to)| (*from, to.unwrap_or(end)))
        .collect()
}

/// `spans` cut to `bounds`, empty ones dropped, sorted and merged.
fn clamp(mut spans: Vec<Span>, (start, end): Span) -> Vec<Span> {
    for s in &mut spans {
        *s = (s.0.max(start), s.1.min(end));
    }
    spans.retain(|(a, b)| a < b);
    spans.sort_unstable();
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The parts of `a` outside `b`, both sorted and merged.
fn minus(a: &[Span], b: &[Span]) -> Vec<Span> {
    let mut out = Vec::new();
    for &(mut from, to) in a {
        for &(x, y) in b {
            if y <= from || x >= to {
                continue;
            }
            if x > from {
                out.push((from, x));
            }
            from = from.max(y);
        }
        if from < to {
            out.push((from, to));
        }
    }
    out
}

/// The parts in both `a` and `b`, both sorted and merged.
fn both(a: &[Span], b: &[Span]) -> Vec<Span> {
    let mut out = Vec::new();
    for &(p, q) in a {
        for &(x, y) in b {
            let (from, to) = (p.max(x), q.min(y));
            if from < to {
                out.push((from, to));
            }
        }
    }
    out
}

fn length(spans: &[Span]) -> i64 {
    spans.iter().map(|(a, b)| b - a).sum()
}
