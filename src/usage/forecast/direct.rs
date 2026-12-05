//! The direct method: the growth of logs as the median size on disk of
//! the newest closed log days.

use super::{DAYS, Input, NoForecast};
use jiff::{ToSpan as _, civil::Date};

/// The first day no retention has cut: within the `shortest` retention of
/// any project.
pub(super) fn first_uncut(input: &Input, shortest: u32) -> Date {
    input
        .today
        .checked_sub(i64::from(shortest).days())
        .unwrap_or(Date::MIN)
}

/// What the disk sizes of the closed days measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Direct {
    /// Their median size.
    pub growth: u64,
    /// How many closed days the median is of.
    pub days: usize,
    /// The oldest of them.
    pub oldest: Date,
}

/// The median size of the newest closed days, at most [`DAYS`], that no
/// retention has cut yet: those within the `shortest` retention of any
/// project. An older day lost the logs of the projects that keep fewer
/// days, and would make the growth look smaller than it is.
pub(super) fn measured(input: &Input, shortest: u32) -> Result<Direct, NoForecast> {
    let first = first_uncut(input, shortest);
    let days: Vec<&(Date, u64)> = input
        .closed
        .iter()
        .rev()
        .filter(|(day, _)| *day >= first && *day < input.today)
        .take(DAYS)
        .collect();
    let sizes: Vec<u64> = days.iter().map(|(_, bytes)| *bytes).collect();
    // With 1 day of retention, yesterday is the only day not cut, and
    // with 1 hot day the only one not cold.
    let hot = input.hot_days.map_or(shortest, |h| h.min(shortest));
    let need = if hot >= 2 { 2 } else { 1 };
    match (median(&sizes), days.last()) {
        (Some(m), Some((oldest, _))) if sizes.len() >= need => Ok(Direct {
            growth: m,
            days: sizes.len(),
            oldest: *oldest,
        }),
        _ => Err(NoForecast::History(format!(
            "closed log days since {first}, the first day no retention has cut: the disk has {}, a forecast needs {need}",
            sizes.len()
        ))),
    }
}

/// The middle value, or the mean of the two middle ones.
pub(super) fn median(sizes: &[u64]) -> Option<u64> {
    let mut sorted = sizes.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        n if n % 2 == 1 => Some(sorted[mid]),
        _ => {
            let sum = u128::from(sorted[mid - 1]) + u128::from(sorted[mid]);
            u64::try_from(sum / 2).ok()
        }
    }
}
