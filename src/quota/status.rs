//! Each project's quotas against what it sent today, and its spike
//! rates, as `davy project quota --json`, `davy usage --json`, the web UI
//! and the MCP tool `usage` show it. Today's use is what the writer
//! stored: the counts of the last few seconds wait in memory for the next
//! flush, so a server may refuse a few seconds before `refusing` says so.
//! Spans show only for a project with a span setting of its own or spans
//! today, as every project has the default span quota: the one the last
//! `davy serve` recorded in `server_defaults`, see
//! [`settings::span_default`].

use super::{BUSY, DEFAULT_SPAN_QUOTA, QUOTA, SPIKE, Settings, Spike, settings};
use crate::{time, usage};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;

/// The reasons a status counts refusals of, in the order of
/// [`Status::refused`].
pub const REASONS: [&str; 2] = [QUOTA, SPIKE];
/// Why each of [`REASONS`] refused, for a person.
const WHY: [&str; 2] = ["past a quota", "past a spike rate"];

/// One project's quotas and its use today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub settings: Settings,
    /// The span quota of a project with the default, `None` for none: the
    /// server's, see [`settings::span_default`].
    pub span_default: Option<u64>,
    /// Error events, log bytes and spans stored today, in the order of
    /// [`super::capped`].
    pub today: [u64; 3],
    /// Items refused today, in the order of [`REASONS`]: error events, log
    /// records and spans, a refused transaction counted once.
    pub refused: [u64; 2],
    /// Log and OTLP trace requests refused today before their body was
    /// read, in the order of [`REASONS`].
    pub requests: [u64; 2],
    /// Requests refused today with a `429` because the body budget or a
    /// queue was full, whatever they carried.
    pub busy: u64,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            span_default: Some(DEFAULT_SPAN_QUOTA),
            today: [0; 3],
            refused: [0; 2],
            requests: [0; 2],
            busy: 0,
        }
    }
}

impl Status {
    /// The quota of the signal in place `i` of [`super::capped`], `None`
    /// for none.
    pub fn cap(&self, i: usize) -> Option<u64> {
        self.settings.cap(i, self.span_default)
    }

    /// The status as JSON at `now_ns`, numbers only: events for errors,
    /// bytes for logs, spans for spans.
    pub fn json(&self, now_ns: i64) -> Value {
        let signal = |i: usize| {
            self.cap(i).map(|quota| {
                json!({
                    "quota": quota,
                    "today": self.today[i],
                    "percent": percent(self.today[i], quota),
                    "refusing": self.refusing(i),
                })
            })
        };
        let by_reason = |counts: [u64; 2]| -> serde_json::Map<String, Value> {
            REASONS
                .iter()
                .zip(counts)
                .map(|(reason, n)| ((*reason).to_owned(), json!(n)))
                .collect()
        };
        let mut out = json!({
            "errors": signal(0),
            "logs": signal(1),
            "warn_percent": self.settings.warn,
            "spike": {
                "errors": spike(self.settings.spike, self.settings.rate(0)),
                "logs": spike(self.settings.spike_logs, self.settings.rate(1)),
            },
            "resets_at": time::rfc3339(time::next_midnight(now_ns)),
            "refused_today": by_reason(self.refused),
            "refused_log_requests_today": by_reason(self.requests),
            "busy_refused_requests_today": self.busy,
        });
        if self.shows_spans() {
            let mut spans = signal(2).unwrap_or(Value::Null);
            if let Some(o) = spans.as_object_mut() {
                o.insert("setting".to_owned(), json!(self.settings.spans.name()));
            }
            out["spans"] = spans;
            out["spike"]["spans"] = spike(self.settings.spike_spans, self.settings.rate(2));
        }
        out
    }

    /// Whether the status shows spans: with a span setting of the
    /// project's own or spans stored today.
    pub fn shows_spans(&self) -> bool {
        self.settings.sets_spans() || self.today[2] > 0
    }

    /// The signals the status shows, with their names.
    fn shown(&self) -> Vec<(usize, &'static str)> {
        let mut shown = vec![(0, "errors"), (1, "logs")];
        if self.shows_spans() {
            shown.push((2, "spans"));
        }
        shown
    }

    /// Whether ingest refuses the signal in place `i` of
    /// [`super::capped`] past its quota, by what is stored today.
    pub fn refusing(&self, i: usize) -> bool {
        self.cap(i).is_some_and(|cap| self.today[i] >= cap)
    }

    /// The status as lines for a person, sizes in powers of 1000.
    pub fn text(&self, now_ns: i64) -> String {
        let mut lines = Vec::new();
        for (i, name) in self.shown() {
            let shown = |n: u64| {
                if i == 1 {
                    usage::human(n)
                } else {
                    n.to_string()
                }
            };
            lines.push(match self.cap(i) {
                None => format!("{name}: no quota"),
                Some(cap) => format!(
                    "{name}: {} of {} today ({}%){}",
                    shown(self.today[i]),
                    shown(cap),
                    percent(self.today[i], cap),
                    if self.refusing(i) { ", refusing" } else { "" },
                ),
            });
        }
        lines.push(format!("warn at: {}%", self.settings.warn));
        for (i, name) in self.shown() {
            let setting = [
                self.settings.spike,
                self.settings.spike_logs,
                self.settings.spike_spans,
            ][i];
            lines.push(match (self.settings.rate(i), setting) {
                (None, _) => format!("spike {name}: off"),
                (Some(n), Spike::Default) => format!("spike {name}: {n} a second, the default"),
                (Some(n), _) => format!("spike {name}: {n} a second"),
            });
        }
        lines.push(format!(
            "resets at: {}",
            time::rfc3339(time::next_midnight(now_ns))
        ));
        for (i, why) in WHY.iter().enumerate() {
            lines.push(format!(
                "refused today {why}: {} items, {} log requests",
                self.refused[i], self.requests[i]
            ));
        }
        lines.push(format!("refused today while busy: {} requests", self.busy));
        lines.push(String::new());
        lines.join("\n")
    }
}

/// Sets `refusing` in `json`, a status as [`Status::json`] gives it, to
/// what the running server's gate says now: past a quota by the stored
/// counts or those still in memory, and per signal past its spike rate,
/// which only the server knows. Spans count only where `json` shows them,
/// and only by the gate, as only the server is sure of its default span
/// quota.
pub fn live(json: &mut Value, gate: &super::Limits) {
    for (i, name) in ["errors", "logs", "spans"].into_iter().enumerate() {
        if let Some(quota) = json.get_mut(name).and_then(Value::as_object_mut) {
            let stored = quota.get("refusing").and_then(Value::as_bool);
            let refusing = (i < 2 && stored.unwrap_or(false)) || gate.quota[i];
            quota.insert("refusing".to_owned(), json!(refusing));
        }
        if let Some(spike) = json["spike"].get_mut(name).and_then(Value::as_object_mut) {
            spike.insert("refusing".to_owned(), json!(gate.spike[i].is_some()));
        }
    }
}

/// A spike setting as JSON: `default`, `off` or `set`, and the rate it
/// gives, `null` for none.
fn spike(setting: Spike, rate: Option<u64>) -> Value {
    let setting = if rate.is_none() {
        "off"
    } else {
        setting.name()
    };
    json!({"setting": setting, "per_second": rate})
}

/// `used` in whole percent of `quota`, rounded down.
pub fn percent(used: u64, quota: u64) -> u64 {
    let p = u128::from(used) * 100 / u128::from(quota.max(1));
    u64::try_from(p).unwrap_or(u64::MAX)
}

/// The status of every project with a setting other than the default, a
/// refusal or spans today, keyed by project. A project not in it has the
/// defaults, refused nothing and sent no spans.
pub fn all(c: &Connection, now_ns: i64) -> Result<HashMap<i64, Status>> {
    let span_default = settings::span_default(c)?;
    let mut out: HashMap<i64, Status> = settings::all(c)?
        .into_iter()
        .map(|(id, settings)| {
            let status = Status {
                settings,
                ..Status::default()
            };
            (id, status)
        })
        .collect();
    let today = time::day_of(now_ns);
    let used = usage::between(c, today, today, None)?;
    // Every project is under the default span quota, so one that sent
    // spans today shows, as one with a quota of its own does.
    for ((project, signal), count) in &used {
        if *signal == usage::Signal::Spans && count.records > 0 {
            out.entry(*project).or_default();
        }
    }
    for ((project, signal), count) in used {
        if let (Some(status), Some(i)) = (out.get_mut(&project), super::capped(signal)) {
            status.today[i] = if i == 1 { count.bytes } else { count.records };
        }
    }
    refused(c, now_ns, &mut out)?;
    requests(c, now_ns, &mut out)?;
    for status in out.values_mut() {
        status.span_default = span_default;
    }
    Ok(out)
}

/// The status of `project`.
pub fn of(c: &Connection, project: i64, now_ns: i64) -> Result<Status> {
    let mut status = all(c, now_ns)?.remove(&project).unwrap_or_default();
    status.settings = settings::of(c, project)?;
    status.span_default = settings::span_default(c)?;
    Ok(status)
}

/// Adds today's refusals per reason to `out`. A refused transaction counts
/// under `transaction` and again under `span`, so only its span counts.
fn refused(c: &Connection, now_ns: i64, out: &mut HashMap<i64, Status>) -> Result<()> {
    let day_ms = time::midnight(time::day_of(now_ns)) / 1_000_000;
    let mut q = c.prepare_cached(
        "SELECT project_id, reason, SUM(quantity) FROM client_reports
         WHERE day=?1 AND category<>'transaction'
         AND reason IN (SELECT value FROM json_each(?2))
         GROUP BY project_id, reason",
    )?;
    let reasons = serde_json::to_string(&REASONS)?;
    let rows = q.query_map((day_ms, reasons), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (project, reason, n) = row?;
        if let Some(i) = REASONS.iter().position(|r| *r == reason) {
            out.entry(project).or_default().refused[i] = u64::try_from(n).unwrap_or(0);
        }
    }
    Ok(())
}

/// Adds today's log and OTLP trace requests refused unread per reason, and the requests
/// refused while busy, to `out`.
fn requests(c: &Connection, now_ns: i64, out: &mut HashMap<i64, Status>) -> Result<()> {
    let day_ms = time::midnight(time::day_of(now_ns)) / 1_000_000;
    let mut q =
        c.prepare_cached("SELECT project_id, reason, quantity FROM refused_requests WHERE day=?1")?;
    let rows = q.query_map([day_ms], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (project, reason, n) = row?;
        let n = u64::try_from(n).unwrap_or(0);
        if reason == BUSY {
            out.entry(project).or_default().busy = n;
        } else if let Some(i) = REASONS.iter().position(|r| *r == reason) {
            out.entry(project).or_default().requests[i] = n;
        }
    }
    Ok(())
}
