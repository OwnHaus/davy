//! What one request's points come to once the quota took them: the points
//! metric drop rules drop or count, and the counts of `metrics` in usage
//! and of `metric_days`. See "Drop rules and scrubbing" and "Quotas,
//! spike protection and refusals" under "Metrics" in docs/design.md.

use crate::{
    drops::{self, ProjectMetricRules},
    metrics::{AttrValue, Point, cap::Day, cumulative::Batch},
    usage::{Count, Counter, Signal},
};
use jiff::civil::Date;
use std::collections::HashMap;

/// The attribute a metric rule's `--service` names.
const SERVICE: &str = "service.name";

/// A request's drops, judged into counts of its own and added to the
/// metric drop counts only once its points were taken.
pub(super) struct Judged<'a> {
    rules: Option<&'a ProjectMetricRules>,
    project: i64,
    day: Date,
    /// Raw bytes of one point, its share of what it was sent in.
    bytes: u64,
    pub(super) counts: HashMap<drops::Key, Count>,
    /// Points a live rule dropped.
    pub(super) dropped: u64,
}

impl<'a> Judged<'a> {
    pub(super) fn new(
        rules: Option<&'a ProjectMetricRules>,
        (project, day): (i64, Date),
        bytes: u64,
    ) -> Self {
        Self {
            rules,
            project,
            day,
            bytes,
            counts: HashMap::new(),
            dropped: 0,
        }
    }

    /// Takes out of `batch` the points a live rule names, keeping the
    /// indexes of its noisy points right, and counts them and what each
    /// shadow rule would drop of the rest.
    pub(super) fn judge(&mut self, batch: &mut Batch) {
        let Some(rules) = self.rules else {
            return;
        };
        let points = std::mem::take(&mut batch.points);
        let mut noisy = std::mem::take(&mut batch.noisy).into_iter().peekable();
        batch.points.reserve(points.len());
        for (i, point) in points.into_iter().enumerate() {
            let was_noisy = noisy.next_if_eq(&i).is_some();
            let (name, service) = (point.series.name(), service(&point));
            let live = rules.judge(name, service, |rule| self.count(rule, false));
            if let Some(rule) = live {
                self.count(rule, true);
                self.dropped += 1;
                continue;
            }
            if was_noisy {
                batch.noisy.push(batch.points.len());
            }
            batch.points.push(point);
        }
    }

    fn count(&mut self, rule: i64, live: bool) {
        let key = drops::Key {
            day: self.day,
            rule,
            live,
            project: self.project,
        };
        let one = Count {
            records: 1,
            bytes: self.bytes,
        };
        self.counts.entry(key).or_default().add(one);
    }
}

/// The service of a point, the value of its `service.name` as stored:
/// scrubbed, masked and cut, as `metric_names` shows it. A rule's
/// `--service` names that value; see design.md, step 6.
fn service(point: &Point) -> Option<&str> {
    point
        .series
        .attrs()
        .as_slice()
        .iter()
        .find_map(|(k, v)| match v {
            AttrValue::Str(s) if k == SERVICE => Some(s.as_str()),
            _ => None,
        })
}

/// `bytes` shared out to `part` of `whole` points, rounded down.
pub(super) fn share(bytes: u64, part: u64, whole: u64) -> u64 {
    if whole == 0 {
        return 0;
    }
    let shared = u128::from(bytes) * u128::from(part) / u128::from(whole);
    u64::try_from(shared).unwrap_or(u64::MAX)
}

/// Counts what a request's points came to once they were taken: `flow`
/// into `metric_days` through the book, its drop counts beside them, and
/// its points and bytes received under `metrics` in usage.
pub(super) fn settle(
    metrics: &super::Metrics,
    usage: &Counter,
    project: i64,
    judged: Judged<'_>,
    flow: Day,
) {
    let day = judged.day;
    metrics.book.add_drops(judged.counts);
    if flow != Day::default() {
        metrics.book.count(day, project, &flow);
    }
    let received = Count {
        records: flow.points,
        bytes: flow.bytes,
    };
    usage.add(project, Signal::Metrics, received);
}
