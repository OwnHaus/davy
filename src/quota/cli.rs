//! `davy project quota`: shows or sets a project's daily quotas and spike
//! rate. A running server reads the change within
//! [`super::RELOAD_EVERY`].

use super::{Settings, SpanQuota, Spike, settings, status};
use crate::{store, time};
use clap::Parser;
use std::{io::Write, path::PathBuf};

/// The largest log quota, 1 PB: more than any disk Davy runs on.
const MAX_SIZE: u64 = 1_000_000_000_000_000;

#[derive(Parser)]
pub struct Args {
    /// Project slug.
    pub slug: String,
    #[arg(long)]
    pub data: PathBuf,
    /// Error events a UTC day, or `off` for no quota.
    #[arg(long, value_name = "N", value_parser = count, allow_hyphen_values = true)]
    pub errors: Option<Limit>,
    /// Log bytes a UTC day as received, decompressed, with a unit: B, KB,
    /// MB, GB or TB in powers of 1000, such as 2GB or 500MB, at most 1 PB,
    /// or `off` for no quota.
    #[arg(long, value_name = "SIZE", value_parser = size, allow_hyphen_values = true)]
    pub logs: Option<Limit>,
    /// The percent of a quota at which an alert warns, 1 to 100.
    #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(1..=100))]
    pub warn: Option<u8>,
    /// Error events a second the project may send, with a burst of 10
    /// seconds of them: a rate, `off` for no limit, or `default` (4000).
    #[arg(long, value_name = "RATE", value_parser = spike)]
    pub spike: Option<Spike>,
    /// Log records a second the project may send, with a burst of 10
    /// seconds of them: a rate, or `off` (the default) for no limit.
    #[arg(long, value_name = "RATE", value_parser = spike)]
    pub spike_logs: Option<Spike>,
    /// Spans a UTC day, `off` for no quota, or `default`, the server's
    /// `--span-quota-default`.
    #[arg(long, value_name = "N", value_parser = span_quota)]
    pub spans: Option<SpanQuota>,
    /// Spans a second the project may send, with a burst of 10 seconds of
    /// them: a rate, `off` for no limit, or `default`.
    #[arg(long, value_name = "RATE", value_parser = spike)]
    pub spike_spans: Option<Spike>,
    /// New metric series the project may start a UTC day, 100 to
    /// 100,000, or `default`, the server's `--metric-series`. Hidden
    /// until metrics are done.
    #[arg(long, hide = true, value_name = "N", value_parser = metric_series)]
    pub metric_series: Option<SeriesCap>,
    /// Metric points a UTC day, `off` for no quota, or `default`, the
    /// server's `--metric-quota-default`. Hidden until metrics are done.
    #[arg(long, hide = true, value_name = "N", value_parser = metric_quota)]
    pub metrics: Option<SpanQuota>,
    /// Metric points a second the project may send, with a burst of 10
    /// seconds of them: a rate, `off` for no limit, or `default` (10000).
    /// Hidden until metrics are done.
    #[arg(long, hide = true, value_name = "RATE", value_parser = spike)]
    pub spike_metrics: Option<Spike>,
    /// Removes the project's own quotas and sets the warning percent and
    /// the spike rates back to their defaults.
    #[arg(
        long,
        conflicts_with_all = [
            "errors", "logs", "warn", "spike", "spike_logs", "spans", "spike_spans",
            "metric_series", "metrics", "spike_metrics",
        ]
    )]
    pub clear: bool,
    /// Prints the same as JSON, numbers only.
    #[arg(long)]
    pub json: bool,
}

/// A series cap, or `None` for the server's default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeriesCap(pub Option<u32>);

/// A quota, or `None` for none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit(pub Option<u64>);

/// Applies `args` and prints the project's quotas and today's use.
pub fn run(out: &mut impl Write, args: &Args) -> anyhow::Result<()> {
    let c = store::open(&args.data)?;
    let id = store::project_by_slug(&c, &args.slug)?;
    let mut s = settings::of(&c, id)?;
    if args.clear {
        s = Settings {
            keep: s.keep,
            ..Settings::default()
        };
    }
    if let Some(Limit(n)) = args.errors {
        s.errors = n;
    }
    if let Some(Limit(n)) = args.logs {
        s.logs = n;
    }
    if let Some(warn) = args.warn {
        s.warn = warn;
    }
    if let Some(spike) = args.spike {
        s.spike = spike;
    }
    if let Some(spike) = args.spike_logs {
        s.spike_logs = spike;
    }
    if let Some(spans) = args.spans {
        s.spans = spans;
    }
    if let Some(spike) = args.spike_spans {
        s.spike_spans = spike;
    }
    if let Some(metrics) = args.metrics {
        s.metrics = metrics;
    }
    if let Some(spike) = args.spike_metrics {
        s.spike_metrics = spike;
    }
    if s != settings::of(&c, id)? {
        settings::store(&c, id, &s)?;
    }
    let series = series(&c, id, args)?;
    let now = time::now_ns();
    let status = status::of(&c, id, now)?;
    if args.json {
        writeln!(out, "{}", status.json(now))?;
    } else {
        write!(
            out,
            "project: {}\n{}{}A running server applies a change within {} s.\n",
            args.slug,
            status.text(now),
            series.unwrap_or_default(),
            super::RELOAD_EVERY.as_secs(),
        )?;
    }
    Ok(())
}

/// Applies `--metric-series`, and `--clear` to it, and gives the line
/// that shows the project's series cap: only once it has one of its own
/// or the flag was given, as metrics are hidden until done.
fn series(c: &rusqlite::Connection, id: i64, args: &Args) -> anyhow::Result<Option<String>> {
    use crate::metrics::cap::thousands;
    use crate::metrics::cap_store;
    let own = cap_store::project(c, id)?;
    let wanted = if args.clear {
        Some(None)
    } else {
        args.metric_series.map(|s| s.0)
    };
    if let Some(cap) = wanted.filter(|cap| *cap != own) {
        cap_store::set(c, id, cap)?;
    }
    if own.is_none() && args.metric_series.is_none() {
        return Ok(None);
    }
    let line = match wanted.unwrap_or(own) {
        Some(n) => format!("metric series: {} new a day\n", thousands(n.into())),
        None => format!(
            "metric series: default, {} new a day\n",
            thousands(cap_store::default(c)?.into())
        ),
    };
    Ok(Some(line))
}

/// New series a day from 100 to 100,000, or `default`.
pub fn metric_series(s: &str) -> Result<SeriesCap, String> {
    match s {
        "default" => Ok(SeriesCap(None)),
        _ => crate::metrics::cap::parse_series(s)
            .map(|n| SeriesCap(Some(n)))
            .map_err(|e| format!("{e}, or default")),
    }
}

/// A positive whole number, or `off`.
pub fn count(s: &str) -> Result<Limit, String> {
    if s == "off" {
        return Ok(Limit(None));
    }
    match s.parse::<u64>() {
        Ok(n) if n > 0 && i64::try_from(n).is_ok() => Ok(Limit(Some(n))),
        _ => Err(format!("expected a whole number over 0 or off, got {s:?}")),
    }
}

/// Spans a day over 0, `off` or `default`.
pub fn span_quota(s: &str) -> Result<SpanQuota, String> {
    match s {
        "off" => Ok(SpanQuota::Off),
        "default" => Ok(SpanQuota::Default),
        _ => match count(s) {
            Ok(Limit(Some(n))) => Ok(SpanQuota::Count(n)),
            _ => Err(format!(
                "expected spans a day over 0, off or default, got {s:?}"
            )),
        },
    }
}

/// Metric points a day over 0, `off` or `default`.
pub fn metric_quota(s: &str) -> Result<SpanQuota, String> {
    span_quota(s)
        .map_err(|_spans| format!("expected points a day over 0, off or default, got {s:?}"))
}

/// Items a second over 0, `off` or `default`.
pub fn spike(s: &str) -> Result<Spike, String> {
    match s {
        "off" => Ok(Spike::Off),
        "default" => Ok(Spike::Default),
        _ => match count(s) {
            Ok(Limit(Some(n))) => Ok(Spike::Rate(n)),
            _ => Err(format!(
                "expected items a second over 0, off or default, got {s:?}"
            )),
        },
    }
}

/// A size with its unit such as `2GB`, `1.5 GB`, `500MB` or `1000B`, in
/// powers of 1000 as Davy prints sizes, at most [`MAX_SIZE`], or `off`.
/// A bare number is refused, as `--logs 2` meaning 2 bytes is a typo.
pub fn size(s: &str) -> Result<Limit, String> {
    if s == "off" {
        return Ok(Limit(None));
    }
    let bad = || {
        format!(
            "expected a size over 0 with a unit, B, KB, MB, GB or TB in powers of 1000, \
             such as 2GB or 500MB, at most 1 PB, or off, got {s:?}"
        )
    };
    let t = s.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (number, unit) = t.split_at(split);
    let scale: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "B" => 1,
        "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        _ => return Err(bad()),
    };
    let (whole, tenths) = decimal(number).ok_or_else(bad)?;
    let bytes = whole
        .checked_mul(scale)
        .and_then(|b| b.checked_add(tenths.checked_mul(scale)? / 1_000_000))
        .filter(|b| (1..=MAX_SIZE).contains(b))
        .ok_or_else(bad)?;
    Ok(Limit(Some(bytes)))
}

/// `n` as its whole part and its fraction in millionths, at most six
/// digits after the point.
fn decimal(n: &str) -> Option<(u64, u64)> {
    let (whole, fraction) = n.split_once('.').unwrap_or((n, ""));
    if whole.is_empty() || fraction.len() > 6 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let millionths = format!("{fraction:0<6}").parse().ok()?;
    Some((whole.parse().ok()?, millionths))
}
