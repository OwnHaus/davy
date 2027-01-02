//! `davy metrics names` and `davy metrics stats`: what the tools
//! `metric_names` and `metric_stats` answer, read from the data directory
//! with their budget and size, printed as a table or as the tool's JSON.
//! See "CLI" under "Metrics" in docs/design.md.

use super::view::{self, NamesAnswer, NamesCall, StatsAnswer, StatsCall, Window, budget};
use crate::text;
use anyhow::Result;
use std::{borrow::Cow, io::Write, path::PathBuf};

/// Metrics are unstable: the commands run with `--unstable-metrics`
/// only, as the server takes them.
#[derive(clap::Args)]
pub struct Metrics {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Lists the metric names a project sent, or with --name one
    /// metric's attribute keys and their most common values.
    Names(Names),
    /// One aggregate of one metric over time, grouped.
    Stats(Stats),
}

#[derive(clap::Args)]
pub struct Names {
    #[arg(long)]
    pub data: PathBuf,
    /// The project's slug.
    #[arg(long)]
    pub project: String,
    /// Only names that hold this text.
    #[arg(long = "match")]
    pub matching: Option<String>,
    /// Exactly this name, with its attribute keys and values.
    #[arg(long)]
    pub name: Option<String>,
    /// A duration back from now (30m, 1h, 2d) or an RFC 3339 timestamp.
    /// Defaults to 24h before --until.
    #[arg(long)]
    pub since: Option<String>,
    /// Like --since. Defaults to now.
    #[arg(long)]
    pub until: Option<String>,
    #[arg(long)]
    pub json: bool,
    /// Reads metrics, which are unstable, as the server takes them.
    #[arg(long, hide = true)]
    pub unstable_metrics: bool,
}

#[derive(clap::Args)]
pub struct Stats {
    /// The metric name, as `davy metrics names` prints it.
    pub name: String,
    #[arg(long)]
    pub data: PathBuf,
    /// The project's slug.
    #[arg(long)]
    pub project: String,
    /// counter: sum or rate; gauge: avg, min, max or last; histogram:
    /// count, rate, sum, avg, min, max, p50, p75, p90, p95 or p99.
    #[arg(long)]
    pub agg: String,
    /// counter, gauge or histogram, when the name was sent as more than one.
    #[arg(long)]
    pub kind: Option<String>,
    /// The unit, when the name was sent with more than one.
    #[arg(long)]
    pub unit: Option<String>,
    /// key=value, key!=value, key=a,b (any of) or key=*, up to 10. The
    /// values split at each comma, so a value with a comma cannot be asked
    /// for here.
    #[arg(long = "where")]
    pub filters: Vec<String>,
    /// An attribute key to group by, up to 3.
    #[arg(long)]
    pub by: Vec<String>,
    /// A duration back from now (30m, 1h, 2d) or an RFC 3339 timestamp.
    /// Defaults to 1h before --until.
    #[arg(long)]
    pub since: Option<String>,
    /// Like --since. Defaults to now.
    #[arg(long)]
    pub until: Option<String>,
    /// 1m, 5m, 15m, 1h, 6h, 1d or none. Left out, the finest that fits.
    #[arg(long)]
    pub step: Option<String>,
    /// Groups, 1 to 50. Default 10.
    #[arg(long, allow_negative_numbers = true)]
    pub limit: Option<i64>,
    #[arg(long)]
    pub json: bool,
    /// Reads metrics, which are unstable, as the server takes them.
    #[arg(long, hide = true)]
    pub unstable_metrics: bool,
}

/// What the flag's absence is told.
pub(super) const UNSTABLE: &str =
    "metrics are unstable: pass --unstable-metrics, as the server takes them";

/// Runs `m`, the table or JSON on `out`, what was cut on `err`.
pub fn run(out: &mut impl Write, err: &mut impl Write, m: &Metrics) -> Result<()> {
    let said = |e: anyhow::Error| anyhow::Error::msg(view::said(&e));
    match &m.command {
        Command::Names(a) => {
            anyhow::ensure!(a.unstable_metrics, UNSTABLE);
            let call = NamesCall {
                project: a.project.clone(),
                matching: a.matching.clone(),
                name: a.name.clone(),
                window: window(a.since.as_ref(), a.until.as_ref()),
            };
            let answer = view::names(&a.data, &call, view::now_ns(), &budget()).map_err(said)?;
            print_names(out, err, &answer, a.json)
        }
        Command::Stats(a) => {
            anyhow::ensure!(a.unstable_metrics, UNSTABLE);
            let filters = a.filters.iter().map(|f| view::where_arg(f));
            let call = StatsCall {
                project: a.project.clone(),
                name: a.name.clone(),
                kind: a.kind.clone(),
                unit: a.unit.clone(),
                filters: filters.collect::<Result<_>>().map_err(said)?,
                agg: a.agg.clone(),
                by: a.by.clone(),
                window: window(a.since.as_ref(), a.until.as_ref()),
                step: a.step.clone(),
                limit: a.limit,
            };
            let answer = view::stats(&a.data, &call, view::now_ns(), &budget()).map_err(said)?;
            print_stats(out, err, &answer, a.json)
        }
    }
}

fn window(since: Option<&String>, until: Option<&String>) -> Window {
    Window {
        since: since.cloned(),
        until: until.cloned(),
    }
}

/// Text from ingest with every control character and bidi mark replaced.
fn safe(s: &str) -> Cow<'_, str> {
    text::printable(s, char::REPLACEMENT_CHARACTER)
}

/// What a cut read left out, on `err`: whenever it is `partial`, and
/// the segments or rows it `skipped`.
fn cut(
    err: &mut impl Write,
    partial: bool,
    unscanned_to: Option<&String>,
    skipped: u64,
) -> Result<()> {
    match (partial, unscanned_to) {
        (_, Some(to)) => writeln!(
            err,
            "partial: the 5 s budget cut the read, nothing before {to} was read"
        )?,
        (true, None) => writeln!(
            err,
            "partial: the 5 s budget cut the read, so the answer may leave some out"
        )?,
        (false, None) => {}
    }
    if skipped > 0 {
        writeln!(
            err,
            "{skipped} segments or rows did not read and are left out"
        )?;
    }
    Ok(())
}

fn print_names(
    out: &mut impl Write,
    err: &mut impl Write,
    a: &NamesAnswer,
    json: bool,
) -> Result<()> {
    if json {
        writeln!(out, "{}", text::json(a, false)?)?;
        return cut(err, a.partial, a.unscanned_to.as_ref(), a.skipped);
    }
    writeln!(out, "{} to {}: {} metrics", a.from, a.to, a.metrics.len())?;
    for m in &a.metrics {
        let mut marks = Vec::new();
        for (on, mark) in [
            (m.noisy, "noisy"),
            (m.shared == Some(true), "shared"),
            (m.kind == "gauge" && m.shared.is_none(), "shared?"),
            (m.overflow, "overflow"),
        ] {
            if on {
                marks.push(mark);
            }
        }
        writeln!(
            out,
            "{}\t{}\t{}\t{} series\t{}\t{}",
            safe(&m.name),
            m.kind,
            safe(&m.unit),
            m.series,
            m.last_seen,
            marks.join(",")
        )?;
        for k in m.keys.iter().flatten() {
            let top: Vec<String> = (k.top.iter())
                .map(|v| format!("{} ({})", safe(&v.value), v.series))
                .collect();
            writeln!(
                out,
                "  {}\t{} values\t{}",
                safe(&k.key),
                k.values,
                top.join(", ")
            )?;
        }
    }
    if a.more > 0 {
        writeln!(out, "{} more names", a.more)?;
    }
    cut(err, a.partial, a.unscanned_to.as_ref(), a.skipped)
}

/// A value as the table prints it, as ingest writes a double, `-` for
/// none, with the mark of its bound: `≥ 2500` at least, `≤ 10` at most,
/// `~2500` either way.
fn number(v: Option<f64>, bound: Option<&str>) -> String {
    let Some(v) = v.map(super::series::text) else {
        return "-".to_owned();
    };
    match bound {
        Some("at_least") => format!("≥ {v}"),
        Some("at_most") => format!("≤ {v}"),
        Some("unbounded") => format!("~{v}"),
        _ => v,
    }
}

/// One `[time, value]` or `[time, value, bound]` of a group as cells.
fn step_cells(v: &serde_json::Value) -> String {
    let cells = v.as_array().map_or(&[][..], Vec::as_slice);
    let time = cells.first().and_then(|t| t.as_str()).unwrap_or("-");
    let value = cells.get(1).and_then(serde_json::Value::as_f64);
    let bound = cells.get(2).and_then(|b| b.as_str());
    format!("{time}\t{}", number(value, bound))
}

fn print_stats(
    out: &mut impl Write,
    err: &mut impl Write,
    a: &StatsAnswer,
    json: bool,
) -> Result<()> {
    if json {
        writeln!(out, "{}", text::json(a, false)?)?;
        return cut(err, a.partial, a.unscanned_to.as_ref(), a.skipped);
    }
    writeln!(
        out,
        "{} {} {} {} from {} to {}, step {}: {} series, {} rows",
        safe(&a.name),
        a.kind.unwrap_or("-"),
        safe(&a.unit),
        a.agg,
        a.from,
        a.to,
        a.step,
        a.series,
        a.rows
    )?;
    let other = a.other.iter().map(|g| (true, g));
    for (is_other, g) in a.groups.iter().map(|g| (false, g)).chain(other) {
        let key: Vec<String> = if is_other {
            vec!["other".to_owned()]
        } else if g.key.is_empty() {
            vec!["total".to_owned()]
        } else {
            (g.key.iter())
                .map(|(k, v)| format!("{}={}", safe(k), safe(v.as_str().unwrap_or("-"))))
                .collect()
        };
        let total = number(g.total, g.total_bound);
        writeln!(out, "{}\t{total}", key.join(" "))?;
        for v in &g.values {
            writeln!(out, "  {}", step_cells(v))?;
        }
    }
    cut(err, a.partial, a.unscanned_to.as_ref(), a.skipped)
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
