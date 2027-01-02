//! What a `metric_stats` call asks for, `agg` and `step`, and the plan
//! of its read: the range and step it answers, minute or hour rows, and
//! the size it is refused past. See "Size" and "Minute or hour rows"
//! under "Queries" in docs/design.md.

use super::{
    Cond, MAX_BY, MAX_LIMIT, MAX_VALUES, MAX_WHERE, MAX_WHERE_VALUES, NARROW, StatsQuery, ceil,
};
use crate::metrics::{
    Kind,
    read::{DAY, HOUR, MINUTE, Part, Refused, closed_end, day_of, minute_start, refuse},
};
use anyhow::Result;

/// An aggregate a call asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agg {
    Sum,
    Rate,
    Count,
    Avg,
    Min,
    Max,
    Last,
    P50,
    P75,
    P90,
    P95,
    P99,
}

impl Agg {
    pub const ALL: [Self; 12] = [
        Self::Sum,
        Self::Rate,
        Self::Count,
        Self::Avg,
        Self::Min,
        Self::Max,
        Self::Last,
        Self::P50,
        Self::P75,
        Self::P90,
        Self::P95,
        Self::P99,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sum => "sum",
            Self::Rate => "rate",
            Self::Count => "count",
            Self::Avg => "avg",
            Self::Min => "min",
            Self::Max => "max",
            Self::Last => "last",
            Self::P50 => "p50",
            Self::P75 => "p75",
            Self::P90 => "p90",
            Self::P95 => "p95",
            Self::P99 => "p99",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.as_str() == s)
    }

    /// The aggregates of `kind`, in the order the tools list them.
    pub fn of(kind: Kind) -> &'static [Self] {
        match kind {
            Kind::Counter => &[Self::Sum, Self::Rate],
            Kind::Gauge => &[Self::Avg, Self::Min, Self::Max, Self::Last],
            Kind::Histogram => &[
                Self::Count,
                Self::Rate,
                Self::Sum,
                Self::Avg,
                Self::Min,
                Self::Max,
                Self::P50,
                Self::P75,
                Self::P90,
                Self::P95,
                Self::P99,
            ],
        }
    }

    /// The quantile of a percentile.
    pub fn quantile(self) -> Option<f64> {
        match self {
            Self::P50 => Some(0.5),
            Self::P75 => Some(0.75),
            Self::P90 => Some(0.9),
            Self::P95 => Some(0.95),
            Self::P99 => Some(0.99),
            _ => None,
        }
    }
}

/// The steps a call may ask for, seconds, finest first.
pub const STEPS: [(i64, &str); 6] = [
    (MINUTE, "1m"),
    (5 * MINUTE, "5m"),
    (15 * MINUTE, "15m"),
    (HOUR, "1h"),
    (6 * HOUR, "6h"),
    (DAY, "1d"),
];

/// The most values a group a picked step gives.
const PICK_VALUES: i64 = 120;

/// The step a call asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Left out: the finest that fits, see "Size".
    Pick,
    /// One of [`STEPS`], seconds.
    Every(i64),
    /// `none`: one number a group.
    Whole,
}

impl Step {
    /// `1m`, `5m`, `15m`, `1h`, `6h`, `1d` or `none`.
    pub fn parse(s: &str) -> Option<Self> {
        if s == "none" {
            return Some(Self::Whole);
        }
        STEPS
            .iter()
            .find(|(_, name)| *name == s)
            .map(|(secs, _)| Self::Every(*secs))
    }
}

/// The most cells a stepped read folds: steps times groups, or times
/// series for `last`, which walks each series' steps.
pub const CELLS: i64 = 500_000;

/// What a read answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Unix seconds; `to - from` is a whole number of steps.
    pub from: i64,
    pub to: i64,
    /// Seconds, `None` for one number a group.
    pub step: Option<i64>,
    /// Whether hour rows are read.
    pub hours: bool,
    /// The first second of minute detail: before it no minute row is
    /// left to read.
    pub minutes_from: i64,
}

/// Whether `q` over `[since, until)` at `now` reads hour rows whatever
/// its groups: a step of an hour or more, `none` over more than a day or
/// from before minute detail, or a picked step that no step under an
/// hour can fit, whatever the groups, as its steps start before minute
/// detail or are more than [`PICK_VALUES`].
pub fn hours_only(q: &StatsQuery, (since, until): (i64, i64), now: i64) -> bool {
    match q.step {
        Step::Every(step) => step >= HOUR,
        Step::Whole => until - since > DAY || since < minute_start(now),
        Step::Pick => !STEPS.iter().any(|&(s, _)| {
            let (from, n) = window((since, until), now, s);
            s < HOUR && from >= minute_start(now) && n <= PICK_VALUES
        }),
    }
}

/// The start and the number of whole steps of `step` over `[since,
/// until)` at `now`: rounded to its unit, an hour for a step of an hour
/// or more, else a minute, and ended at the newest closed minute.
fn window((since, until): (i64, i64), now: i64, step: i64) -> (i64, i64) {
    let unit = if step >= HOUR { HOUR } else { MINUTE };
    let end = ceil(until, unit).min(closed_end(now));
    let from = since.div_euclid(unit).saturating_mul(unit).min(end);
    (from, (end - from).div_euclid(step).max(0))
}

/// Refuses a call past the limits of `where`, `by`, `limit` and `step`.
pub fn check(q: &StatsQuery) -> Result<()> {
    if q.filters.len() > MAX_WHERE {
        return refuse(format!(
            "a where of {} keys: at most {MAX_WHERE}",
            q.filters.len()
        ));
    }
    for f in &q.filters {
        if let Cond::AnyOf(v) | Cond::NoneOf(v) = &f.cond
            && v.len() > MAX_WHERE_VALUES
        {
            return Err(Refused(vec![
                Part::Text("a where of ".into()),
                Part::Sent(f.key.clone()),
                Part::Text(format!(
                    " with {} values: at most {MAX_WHERE_VALUES}",
                    v.len()
                )),
            ])
            .into());
        }
    }
    if q.by.len() > MAX_BY {
        return refuse(format!("a by of {} keys: at most {MAX_BY}", q.by.len()));
    }
    if let Some(limit) = q.limit.filter(|l| !(1..=MAX_LIMIT).contains(l)) {
        return refuse(format!("a limit of {limit}: from 1 to {MAX_LIMIT}"));
    }
    if let Step::Every(step) = q.step
        && !STEPS.iter().any(|(s, _)| *s == step)
    {
        return refuse(format!(
            "a step of {step} seconds: use 1m, 5m, 15m, 1h, 6h, 1d or none"
        ));
    }
    Ok(())
}

/// The plan of `q` over `[since, until)` at `now` for `groups` groups of
/// `series` series, refused past [`MAX_VALUES`] or [`CELLS`] or before
/// minute detail.
pub fn plan(
    q: &StatsQuery,
    (since, until): (i64, i64),
    now: i64,
    (groups, series): (usize, usize),
) -> Result<Plan> {
    let limit = q.limit.unwrap_or(super::LIMIT);
    let shown = i64::try_from(groups.min(limit) + usize::from(groups > limit))?;
    let cells = i64::try_from(if q.agg == Agg::Last { series } else { groups })?;
    let minutes_from = minute_start(now);
    let window = |step: i64| window((since, until), now, step);
    let made = |from: i64, n: i64, step: i64| Plan {
        from,
        to: from + n * step,
        step: Some(step),
        hours: step >= HOUR,
        minutes_from,
    };
    let (from, n, step) = match q.step {
        Step::Whole => {
            let hours = hours_only(q, (since, until), now);
            let unit = if hours { HOUR } else { MINUTE };
            let (from, n) = window(unit);
            return Ok(Plan {
                step: None,
                hours,
                ..made(from, n, unit)
            });
        }
        Step::Every(step) => {
            let (from, n) = window(step);
            if step < HOUR && from < minutes_from {
                return refuse(format!(
                    "minute detail starts on {}: use a step of 1h or more",
                    day_of(minutes_from)
                ));
            }
            (from, n, step)
        }
        Step::Pick => {
            let max = i64::try_from(MAX_VALUES)?;
            let fits = STEPS.iter().map(|(s, _)| *s).find(|&s| {
                let (from, n) = window(s);
                (s >= HOUR || from >= minutes_from)
                    && n <= PICK_VALUES
                    && n * shown <= max
                    && n.saturating_mul(cells) <= CELLS
            });
            // None fits: 1d, the coarsest, which the checks below refuse
            // when it is too large as well.
            let step = fits.unwrap_or(DAY);
            let (from, n) = window(step);
            (from, n, step)
        }
    };
    let values = n * shown;
    if values > i64::try_from(MAX_VALUES)? {
        return refuse(format!("{values} values, past {MAX_VALUES}: {NARROW}"));
    }
    if n.saturating_mul(cells) > CELLS {
        let what = if q.agg == Agg::Last {
            "series"
        } else {
            "groups"
        };
        return refuse(format!(
            "{n} steps × {cells} {what} = {} cells, past {CELLS}: a coarser step, a shorter range or a where",
            n.saturating_mul(cells)
        ));
    }
    Ok(made(from, n, step))
}
