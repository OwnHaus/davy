//! Each project's part of the report as JSON.

use super::{Count, Project, Report, Signal, bytes_per_day, per_day};
use serde_json::{Map, Value, json};

impl Report {
    pub(super) fn project(&self, p: &Project, size: &impl Fn(u64) -> Value) -> Value {
        let count = |n: Count| {
            json!({
                "records": n.records,
                "bytes": size(n.bytes),
                "records_per_day": per_day(n.records, self.days),
                "bytes_per_day": size(bytes_per_day(n.bytes, self.days)),
            })
        };
        let signals: Map<String, Value> = Signal::ALL
            .iter()
            .zip(p.counts)
            .map(|(s, n)| (s.name().to_owned(), count(n)))
            .collect();
        json!({
            "project": p.slug,
            "logs_days": p.logs_days,
            "errors_days": p.errors_days,
            "traces_days": p.traces_days,
            "signals": signals,
            "logs_stored": count(p.stored),
            "logs_filtered": count(p.filtered),
            "spans_stored": count(p.spans_stored),
            "errors_discarded": p.discarded,
            "limits": self.limits(p, size),
        })
    }

    /// `p`'s limits as [`crate::quota::status::Status::json`] has them,
    /// with log sizes through `size`.
    fn limits(&self, p: &Project, size: &impl Fn(u64) -> Value) -> Value {
        let mut out = p.limits.json(self.now);
        for key in ["quota", "today"] {
            if let Some(b) = out["logs"][key].as_u64() {
                out["logs"][key] = size(b);
            }
        }
        out
    }
}
