//! What spans add to the disk: spans a day times the bytes a span takes
//! on disk, until the longest trace retention balances. See "Retention,
//! usage and backup" under "Traces" in docs/design.md.
//!
//! Spans of all projects share one index per day, as logs do, so the
//! forecast takes them as one part kept the longest trace retention of
//! any project. The closed days within `--hot-days` take the hot bytes
//! per span, and the older ones turn into cold span files that take
//! [`PRIOR_COLD`] bytes per span.

use super::{DAYS, ErrorBasis, fill::Part, median};
use crate::time::DAY_NS;
use jiff::{ToSpan as _, civil::Date};

/// Bytes a span takes in a hot day index where the server has not
/// measured it, from `examples/span_ingest.rs` ("Measured" under
/// "Traces").
pub const PRIOR_HOT: u64 = 190;
/// Bytes a span takes in a cold span file, from the benchmark of
/// "Measured" under "Traces"; Davy's own writer took 20.7 on spans with
/// fewer attributes.
pub const PRIOR_COLD: u64 = 36;
/// Spans a closed day must hold to measure bytes per span: fewer leave
/// the fixed size of an index above what the spans take.
pub const MIN_SPANS: u64 = 100_000;

/// What `trace_days` counted on one index day, all projects together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceDay {
    pub day: Date,
    pub spans: u64,
    /// Whether retention cut a project on it.
    pub cut: bool,
}

/// What the trace part of the forecast reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceInput {
    /// `trace_days` of the newest [`super::LOOK_BACK`] days and on, oldest
    /// first.
    pub days: Vec<TraceDay>,
    /// Each closed trace day on disk and the size of its index, oldest
    /// first.
    pub closed: Vec<(Date, u64)>,
    /// What the trace days take now.
    pub now: u64,
    /// The longest trace retention of any project.
    pub longest_days: u32,
}

/// The growth of spans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Traces {
    pub spans_per_day: u64,
    pub bytes_per_span: u64,
    /// Closed days, up to [`DAYS`], that measured bytes per span.
    pub own_days: usize,
    pub basis: ErrorBasis,
    /// Bytes on disk a day.
    pub growth: u64,
    pub longest_days: u32,
    /// What the trace days take once retention deletes as much as
    /// arrives: today and the hot closed days at the hot bytes per span,
    /// the longest retention's other closed days at [`PRIOR_COLD`].
    pub steady_state: u64,
}

impl Traces {
    /// What spans add until retention balances.
    pub fn part(&self, now: u64) -> Part {
        Part {
            growth: self.growth,
            room: self.steady_state.saturating_sub(now),
        }
    }
}

/// The growth of spans on `today` at `now_ns` with `hot_days` closed days
/// kept hot (all when `None`), `None` where no span was counted or is on
/// the disk.
pub fn traces(
    input: &TraceInput,
    hot_days: Option<u32>,
    today: Date,
    now_ns: i64,
) -> Option<Traces> {
    if input.days.is_empty() && input.now == 0 {
        return None;
    }
    // A late span gives a day already cold a small hot index again, while
    // its count holds the whole day: only the closed days within
    // `--hot-days` measure.
    let first_hot = hot_days.and_then(|h| today.checked_sub(i64::from(h).days()).ok());
    let own: Vec<u64> = input
        .closed
        .iter()
        .rev()
        .filter(|(day, _)| *day < today && first_hot.is_none_or(|f| *day >= f))
        .filter_map(|(day, bytes)| {
            let counted = input.days.iter().filter(|d| d.day == *day);
            let (spans, cut) = counted.fold((0, false), |(n, c), d| (n + d.spans, c || d.cut));
            (spans >= MIN_SPANS && !cut).then(|| bytes / spans)
        })
        .take(DAYS)
        .collect();
    // The day counting began can also hold spans a 0.5.x server stored
    // uncounted, and then measures too many bytes a span. Only that one
    // day can, and the blend with the prior below damps it, so it is
    // kept: a fresh install's first day measures as well as any.
    let own_days = own.len();
    let days = u64::try_from(DAYS).unwrap_or(7);
    let mine = u64::try_from(own_days).unwrap_or(0);
    let bytes_per_span = median(&own).map_or(PRIOR_HOT, |m| {
        (m.saturating_mul(mine) + PRIOR_HOT * (days - mine)) / days
    });
    let spans_per_day = spans_per_day(&input.days, today, now_ns);
    let growth = spans_per_day.saturating_mul(bytes_per_span);
    Some(Traces {
        spans_per_day,
        bytes_per_span,
        own_days,
        basis: match own_days {
            0 => ErrorBasis::Footprint,
            n if n >= DAYS => ErrorBasis::Measured,
            _ => ErrorBasis::Blended,
        },
        growth,
        longest_days: input.longest_days,
        steady_state: steady(spans_per_day, bytes_per_span, input.longest_days, hot_days),
    })
}

/// What `spans` a day at `bytes` a span hot take kept `days` closed days
/// and today, of which `hot_days` closed days stay hot and the rest take
/// [`PRIOR_COLD`] a span, never more than hot.
fn steady(spans: u64, bytes: u64, days: u32, hot_days: Option<u32>) -> u64 {
    let hot = hot_days.map_or(days, |h| h.min(days));
    let cold = PRIOR_COLD.min(bytes);
    spans
        .saturating_mul(bytes)
        .saturating_mul(u64::from(hot) + 1)
        .saturating_add(
            spans
                .saturating_mul(cold)
                .saturating_mul(u64::from(days - hot)),
        )
}

/// The mean spans a day over the closed days of the last [`DAYS`], from
/// the first day counted on. In the first [`DAYS`] days, the larger of that
/// and today's spans so far scaled to a day, from the first hour on: rows
/// are keyed by the day a span ended, so one late span can date the first
/// day counted days before counting began, and a first day counted from
/// its last hour is averaged as a whole one. Spans dated after today, by a
/// client clock within the late window, count as today's.
fn spans_per_day(days: &[TraceDay], today: Date, now_ns: i64) -> u64 {
    let Some(first) = days.first().map(|d| d.day) else {
        return 0;
    };
    let week = today
        .checked_sub(i64::try_from(DAYS).unwrap_or(7).days())
        .unwrap_or(Date::MIN);
    let from = first.max(week);
    let closed: u64 = days
        .iter()
        .filter(|d| d.day >= from && d.day < today)
        .map(|d| d.spans)
        .sum();
    let n = u64::try_from((today - from).get_days()).unwrap_or(0);
    let mean = closed.checked_div(n).unwrap_or(0);
    if first <= week {
        return mean;
    }
    let today_spans: u64 = days
        .iter()
        .filter(|d| d.day >= today)
        .map(|d| d.spans)
        .sum();
    let since_midnight = now_ns.rem_euclid(DAY_NS).max(DAY_NS / 24);
    let scaled = u128::from(today_spans) * u128::from(DAY_NS.unsigned_abs())
        / u128::from(since_midnight.unsigned_abs());
    mean.max(u64::try_from(scaled).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[path = "traces_tests.rs"]
mod tests;
