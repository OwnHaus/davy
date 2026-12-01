//! A grouped count as `count_logs` with `by` and `davy logs --count --by`
//! print it.

use super::{
    super::{Histogram, LogCounts, LogLevel, cold::ColdNote, patterns},
    Grouped, Key,
};
use crate::text::printable;
use serde::Serialize;

/// One value of a grouped count.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Group {
    /// The value as text: a level's name, a project's slug, a pattern's id.
    pub value: String,
    /// Logs with the value; all of them unless `up_to` is there.
    pub count: u64,
    /// The most logs the value may have, when the count is a bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub up_to: Option<u64>,
    /// The value's own buckets, with `per_bucket`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buckets: Option<Vec<(String, u64)>>,
}

/// A count of logs with their top values of one field.
#[derive(Debug, Serialize)]
pub struct GroupedCounts {
    #[serde(flatten)]
    pub counts: LogCounts,
    pub by: String,
    pub groups: Vec<Group>,
    /// Logs with a value not listed.
    pub other: u64,
    /// Logs without the field.
    pub missing: u64,
    /// How many values the logs had, absent past the cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distinct: Option<u64>,
    /// The most values a call keeps, when the logs had more.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capped: Option<usize>,
    /// When the budget ran out or the object store failed: logs from the
    /// window's start to here were not all read and may be missing from
    /// every number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unscanned_to: Option<String>,
}

impl GroupedCounts {
    /// `g` with each value named; `slug` names a project by its id.
    pub fn new(g: Grouped, slug: &dyn Fn(i64) -> Option<String>) -> Self {
        let by = g.by.clone();
        let name = |key: Key| match (key, &by) {
            (Key::Num(n), super::GroupBy::Level) => LogLevel::from_code(n).as_str().to_owned(),
            (Key::Num(n), super::GroupBy::Pattern) => patterns::show(n),
            (Key::Num(n), super::GroupBy::Project) => {
                slug(n.cast_signed()).unwrap_or_else(|| n.to_string())
            }
            (Key::Num(n), _) => n.to_string(),
            (Key::Text(t), _) => t.into(),
        };
        let (from, step) = (g.from, g.step);
        let series = |counts: &[u64]| {
            let starts = (0..).map(|i| from + i * step);
            starts
                .zip(counts)
                .filter(|(_, n)| **n > 0)
                .map(|(start, n)| (crate::time::rfc3339(start), *n))
                .collect()
        };
        let groups = (g.top.groups.into_iter())
            .map(|r| Group {
                buckets: (!r.buckets.is_empty()).then(|| series(&r.buckets)),
                value: name(r.key),
                count: r.count,
                up_to: r.up_to,
            })
            .collect();
        let counts = LogCounts::from(Histogram {
            from,
            step,
            counts: g.counts,
            cold: g.cold,
        });
        Self {
            counts,
            by: g.by.name(),
            groups,
            other: g.top.other,
            missing: g.top.missing,
            distinct: g.top.distinct,
            capped: g.top.capped,
            unscanned_to: g.unscanned_to.map(crate::time::rfc3339),
        }
    }

    /// The count for a person: a line, then each value and its count,
    /// one per line. A value from a log shows its control characters and
    /// bidirectional marks as U+FFFD, so it cannot steer the terminal.
    pub fn text(&self) -> String {
        let values = match (self.distinct, self.capped) {
            (Some(1), _) => "1 value".to_owned(),
            (Some(n), _) => format!("{n} values"),
            (None, cap) => format!("over {} values", cap.unwrap_or(0)),
        };
        let safe = |s| printable(s, char::REPLACEMENT_CHARACTER);
        let mut lines = vec![format!(
            "{} logs by {}, {values}",
            self.counts.total,
            safe(&self.by)
        )];
        for g in &self.groups {
            let up_to = g.up_to.map(|u| format!(" (up to {u})")).unwrap_or_default();
            lines.push(format!("{}\t{}{up_to}", safe(&g.value), g.count));
            for (start, n) in g.buckets.iter().flatten() {
                lines.push(format!("  {start}\t{n}"));
            }
        }
        if self.other > 0 {
            lines.push(format!("(other)\t{}", self.other));
        }
        if self.missing > 0 {
            lines.push(format!("(missing)\t{}", self.missing));
        }
        lines.join("\n")
    }

    /// The one line for a person on stderr: what was read of cold days,
    /// and when the read stopped early, why and up to when logs may be
    /// missing. None when there is nothing to say.
    pub fn note(&self) -> Option<String> {
        let cold = self.counts.cold.as_ref();
        // A cut in a cold day is the cold note's to explain; a cut in a hot
        // day is always the budget's.
        let hot_cut = self
            .unscanned_to
            .as_ref()
            .filter(|_| cold.is_none_or(|c| c.unscanned_to.is_none()));
        let hot_cut =
            hot_cut.map(|to| format!("the time budget ran out, so logs up to {to} may be missing"));
        match (cold.map(ColdNote::line), hot_cut) {
            (Some(cold), Some(cut)) => Some(format!("{cold}; {cut}")),
            (cold, cut) => cold.or(cut),
        }
    }
}

#[cfg(test)]
#[path = "aggregate_counts_tests.rs"]
mod tests;
