//! A project's quota and spike settings, and the keep rate ingest reads
//! with them, kept in its row of `projects`.

use crate::traces::Keep;
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::HashMap;

/// The percent of a quota at which an alert warns, when none is set.
pub const DEFAULT_WARN: u8 = 80;

/// Error events a second a project may send when its spike rate is the
/// default. Log records have no default rate.
pub const DEFAULT_SPIKE: u64 = 4_000;

/// Spans a second a project may send when its span spike rate is the
/// default: a burst of 50,000, ten times a busy service at a 10% sample
/// rate (estimated in `docs/design.md`, "Quotas, spike and keep rate").
pub const DEFAULT_SPIKE_SPANS: u64 = 5_000;

/// Spans a project may store a UTC day when neither it nor `davy serve
/// --span-quota-default` says otherwise: about 0.95 GB a day at the 190
/// bytes a span measured in `docs/design.md` ("Disk").
pub const DEFAULT_SPAN_QUOTA: u64 = 5_000_000;

/// Metric points a second a project may send when its metric spike rate
/// is the default, twice the span rate: a point costs a parse and an
/// update in memory, and no row of its own (`docs/design.md`, "Quotas,
/// spike protection and refusals" of "Metrics").
pub const DEFAULT_SPIKE_METRICS: u64 = 10_000;

/// Metric points a project may send a UTC day when neither it nor `davy
/// serve --metric-quota-default` says otherwise, four times the span
/// quota.
pub const DEFAULT_METRIC_QUOTA: u64 = 20_000_000;

/// The quotas of a project with the default: the server's span and
/// metric quotas, `None` for none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defaults {
    pub spans: Option<u64>,
    pub metrics: Option<u64>,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            spans: Some(DEFAULT_SPAN_QUOTA),
            metrics: Some(DEFAULT_METRIC_QUOTA),
        }
    }
}

/// A project's spike rate of one signal, in the column `spike` or
/// `spike_logs`: `NULL` for the default, `0` for off, or the rate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Spike {
    #[default]
    Default,
    Off,
    /// Items a second, over 0.
    Rate(u64),
}

impl Spike {
    /// Items a second the project may send, `None` when nothing limits
    /// it, with `default` the rate of [`Self::Default`].
    pub fn rate(self, default: Option<u64>) -> Option<u64> {
        match self {
            Self::Default => default,
            Self::Off => None,
            Self::Rate(n) => Some(n),
        }
    }
    /// The setting's name in status JSON.
    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Off => "off",
            Self::Rate(_) => "set",
        }
    }
    fn column(self) -> Option<i64> {
        match self {
            Self::Default => None,
            Self::Off => Some(0),
            Self::Rate(n) => Some(i64::try_from(n).unwrap_or(i64::MAX)),
        }
    }
    fn of_column(n: Option<i64>) -> Self {
        match n.map(u64::try_from) {
            None | Some(Err(_)) => Self::Default,
            Some(Ok(0)) => Self::Off,
            Some(Ok(n)) => Self::Rate(n),
        }
    }
}

/// A project's daily span or metric quota, in the column `quota_spans` or
/// `quota_metrics`: `NULL` for the server's default, `0` for none, or the
/// spans or points a day.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpanQuota {
    #[default]
    Default,
    Off,
    /// Spans a UTC day, over 0.
    Count(u64),
}

impl SpanQuota {
    /// Spans a day the project may store, `None` for no quota, with
    /// `default` the quota of [`Self::Default`].
    pub fn quota(self, default: Option<u64>) -> Option<u64> {
        match self {
            Self::Default => default,
            Self::Off => None,
            Self::Count(n) => Some(n),
        }
    }
    /// The setting's name in status JSON.
    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Off => "off",
            Self::Count(_) => "set",
        }
    }
    fn column(self) -> Option<i64> {
        match self {
            Self::Default => None,
            Self::Off => Some(0),
            Self::Count(n) => Some(i64::try_from(n).unwrap_or(i64::MAX)),
        }
    }
    fn of_column(n: Option<i64>) -> Self {
        match n.map(u64::try_from) {
            None | Some(Err(_)) => Self::Default,
            Some(Ok(0)) => Self::Off,
            Some(Ok(n)) => Self::Count(n),
        }
    }
}

/// What a project may send in one UTC day, and in one second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Error events a day, `None` for no quota.
    pub errors: Option<u64>,
    /// Bytes of logs a day as received, decompressed, `None` for no quota.
    pub logs: Option<u64>,
    /// The percent of a quota at which an alert warns, 1 to 100.
    pub warn: u8,
    /// Error events a second, by default [`DEFAULT_SPIKE`].
    pub spike: Spike,
    /// Log records a second, by default off.
    pub spike_logs: Spike,
    /// Spans a UTC day, by default the server's.
    pub spans: SpanQuota,
    /// Spans a second, by default [`DEFAULT_SPIKE_SPANS`].
    pub spike_spans: Spike,
    /// Metric points a UTC day, by default the server's.
    pub metrics: SpanQuota,
    /// Metric points a second, by default [`DEFAULT_SPIKE_METRICS`].
    pub spike_metrics: Spike,
    /// The share of traces kept, `None` for every span. Read with the
    /// quotas, so ingest has it in its [`super::Limits`], and set only by
    /// `davy project traces`: [`store`] leaves it as it is.
    pub keep: Option<Keep>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            errors: None,
            logs: None,
            warn: DEFAULT_WARN,
            spike: Spike::Default,
            spike_logs: Spike::Default,
            spans: SpanQuota::Default,
            spike_spans: Spike::Default,
            metrics: SpanQuota::Default,
            spike_metrics: Spike::Default,
            keep: None,
        }
    }
}

impl Settings {
    /// The quota of the signal in place `i` of [`super::capped`], with
    /// `defaults` the span and metric quotas of a project with the
    /// default: the server's, which [`defaults`] reads outside it.
    pub fn cap(&self, i: usize, defaults: Defaults) -> Option<u64> {
        match i {
            0 => self.errors,
            1 => self.logs,
            2 => self.spans.quota(defaults.spans),
            3 => self.metrics.quota(defaults.metrics),
            _ => None,
        }
    }
    /// The spike rate of the signal in place `i` of [`super::capped`]:
    /// error events, log records, spans or metric points a second, `None`
    /// for none.
    pub fn rate(&self, i: usize) -> Option<u64> {
        match i {
            0 => self.spike.rate(Some(DEFAULT_SPIKE)),
            1 => self.spike_logs.rate(None),
            2 => self.spike_spans.rate(Some(DEFAULT_SPIKE_SPANS)),
            _ => self.spike_metrics.rate(Some(DEFAULT_SPIKE_METRICS)),
        }
    }
    /// The spike setting of the signal in place `i` of [`super::capped`].
    pub fn spike_of(&self, i: usize) -> Spike {
        [
            self.spike,
            self.spike_logs,
            self.spike_spans,
            self.spike_metrics,
        ][i]
    }
    /// Whether a person set the project a daily quota. The default span
    /// and metric quotas every project has are not one.
    pub fn has_quota(&self) -> bool {
        self.errors.is_some()
            || self.logs.is_some()
            || matches!(self.spans, SpanQuota::Count(_))
            || matches!(self.metrics, SpanQuota::Count(_))
    }
    /// Whether a person set the project a span setting other than the
    /// default.
    pub fn sets_spans(&self) -> bool {
        self.spans != SpanQuota::Default || self.spike_spans != Spike::Default
    }
    /// Whether a person set the project a metric setting other than the
    /// default.
    pub fn sets_metrics(&self) -> bool {
        self.metrics != SpanQuota::Default || self.spike_metrics != Spike::Default
    }
}

const COLUMNS: &str = "id, quota_errors, quota_logs, quota_warn, spike, spike_logs, quota_spans,
    spike_spans, traces_keep, quota_metrics, spike_metrics";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, Settings)> {
    let count = |n: Option<i64>| n.and_then(|n| u64::try_from(n).ok());
    Ok((
        r.get(0)?,
        Settings {
            errors: count(r.get(1)?),
            logs: count(r.get(2)?),
            warn: u8::try_from(r.get::<_, i64>(3)?).unwrap_or(DEFAULT_WARN),
            spike: Spike::of_column(r.get(4)?),
            spike_logs: Spike::of_column(r.get(5)?),
            spans: SpanQuota::of_column(r.get(6)?),
            spike_spans: Spike::of_column(r.get(7)?),
            keep: Keep::of_column(r.get(8)?),
            metrics: SpanQuota::of_column(r.get(9)?),
            spike_metrics: Spike::of_column(r.get(10)?),
        },
    ))
}

/// The settings of every project that has any other than the default.
pub fn all(c: &Connection) -> Result<HashMap<i64, Settings>> {
    let mut q = c.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM projects
         WHERE quota_errors IS NOT NULL OR quota_logs IS NOT NULL OR quota_warn<>80
            OR spike IS NOT NULL OR spike_logs IS NOT NULL
            OR quota_spans IS NOT NULL OR spike_spans IS NOT NULL OR traces_keep IS NOT NULL
            OR quota_metrics IS NOT NULL OR spike_metrics IS NOT NULL"
    ))?;
    let rows = q.query_map([], row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The settings of `project`.
pub fn of(c: &Connection, project: i64) -> Result<Settings> {
    let mut q = c.prepare_cached(&format!("SELECT {COLUMNS} FROM projects WHERE id=?1"))?;
    Ok(q.query_row([project], row)?.1)
}

/// Replaces the quota and spike settings of `project`, and leaves its keep
/// rate, which `--clear` does not remove.
pub fn store(c: &Connection, project: i64, s: &Settings) -> Result<()> {
    let narrow = |n: Option<u64>| n.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
    c.execute(
        "UPDATE projects SET quota_errors=?2, quota_logs=?3, quota_warn=?4, spike=?5,
         spike_logs=?6, quota_spans=?7, spike_spans=?8, quota_metrics=?9, spike_metrics=?10
         WHERE id=?1",
        params![
            project,
            narrow(s.errors),
            narrow(s.logs),
            s.warn,
            s.spike.column(),
            s.spike_logs.column(),
            s.spans.column(),
            s.spike_spans.column(),
            s.metrics.column(),
            s.spike_metrics.column()
        ],
    )?;
    Ok(())
}

/// The row of `server_defaults` that holds the default span quota.
const SPAN_DEFAULT: &str = "span_quota";
/// The row of `server_defaults` that holds the default metric quota.
const METRIC_DEFAULT: &str = "metric_quota";

/// Records `quota`, the default span quota `davy serve` started with,
/// `None` for none, so [`span_default`] reads it in another process.
/// `davy serve` calls it before its writers start.
pub fn record_span_default(c: &Connection, quota: Option<u64>) -> Result<()> {
    record(c, SPAN_DEFAULT, quota)
}

/// Records `quota`, the default metric quota `davy serve` started with,
/// as [`record_span_default`] does. `davy serve` records it only with
/// `--unstable-metrics`.
pub fn record_metric_default(c: &Connection, quota: Option<u64>) -> Result<()> {
    record(c, METRIC_DEFAULT, quota)
}

fn record(c: &Connection, name: &str, quota: Option<u64>) -> Result<()> {
    let quota = quota.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
    c.execute(
        "INSERT INTO server_defaults(name, value) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET value=excluded.value",
        params![name, quota],
    )?;
    Ok(())
}

/// The default span quota the last `davy serve` started with, `None` for
/// none, and [`DEFAULT_SPAN_QUOTA`] before any server recorded one.
pub fn span_default(c: &Connection) -> Result<Option<u64>> {
    recorded(c, SPAN_DEFAULT, DEFAULT_SPAN_QUOTA)
}

/// The default span and metric quotas the last `davy serve` recorded,
/// each its default before any server recorded one.
pub fn defaults(c: &Connection) -> Result<Defaults> {
    Ok(Defaults {
        spans: span_default(c)?,
        metrics: recorded(c, METRIC_DEFAULT, DEFAULT_METRIC_QUOTA)?,
    })
}

fn recorded(c: &Connection, name: &str, default: u64) -> Result<Option<u64>> {
    let mut q = c.prepare_cached("SELECT value FROM server_defaults WHERE name=?1")?;
    let mut rows = q.query([name])?;
    Ok(match rows.next()? {
        None => Some(default),
        Some(r) => r
            .get::<_, Option<i64>>(0)?
            .and_then(|n| u64::try_from(n).ok()),
    })
}
