//! `davy trace` and `davy traces`, hidden as `--unstable-traces` is: a
//! trace as a tree, a span search and span stats. Each prints what
//! [`super::view`] builds, as the MCP tools answer it. See "CLI" under
//! "Traces" in docs/design.md.

use super::{
    flags::Flags,
    view::{Filter, Order, Read, Reader, SearchView, Shown, Sort, SpanView, StatsView, TraceView},
};
use crate::{text, time};
use anyhow::{Result, anyhow};
use serde::Serialize;
use std::{borrow::Cow, io::Write, path::PathBuf};

#[derive(clap::Args)]
pub struct Trace {
    /// The trace id, 32 hex digits, as an event or a log gives it.
    pub trace_id: String,
    #[arg(long)]
    pub data: PathBuf,
    /// A time near the trace, an RFC 3339 timestamp or a duration back
    /// from now; its day is read first.
    #[arg(long)]
    pub at: Option<String>,
    /// Prints this span, 16 hex digits, with every attribute instead of
    /// the tree.
    #[arg(long)]
    pub span: Option<String>,
    /// Only the spans of this project slug.
    #[arg(long)]
    pub project: Option<String>,
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub traces: Flags,
}

#[derive(clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent command-line switches"
)]
pub struct Traces {
    /// Span query over name, op, service, status, kind, segment, duration
    /// and attributes.<key>, e.g. `status:error AND duration:>200ms`.
    /// Without it every span matches.
    pub query: Option<String>,
    #[arg(long)]
    pub data: PathBuf,
    /// Only the spans of this project slug.
    #[arg(long)]
    pub project: Option<String>,
    /// Only the spans of this service.
    #[arg(long)]
    pub service: Option<String>,
    /// Only spans with exactly this name, case and all.
    #[arg(long, conflicts_with = "stats")]
    pub name: Option<String>,
    /// Only spans of this status: error, ok or unset.
    #[arg(long, conflicts_with = "stats")]
    pub status: Option<String>,
    /// Only spans this long or longer: 200ms, 2s, or milliseconds alone.
    #[arg(long, value_parser = duration_ms, conflicts_with = "stats")]
    pub min_duration: Option<f64>,
    /// Only segments, the root span of each service's part of a trace.
    #[arg(long, conflicts_with = "stats")]
    pub segments: bool,
    /// A duration back from now (30m, 1h, 2d) or an RFC 3339 timestamp.
    #[arg(long, default_value = "24h")]
    pub since: String,
    /// Like --since. Defaults to now.
    #[arg(long)]
    pub until: Option<String>,
    /// newest (by end) or slowest (by duration) first.
    #[arg(long, value_enum, default_value_t, conflicts_with = "stats")]
    pub order: Order,
    /// At most this many spans, 1 to 500. Default 50.
    #[arg(long, conflicts_with = "stats")]
    pub limit: Option<usize>,
    /// Prints latency and failures per group instead of the spans, of
    /// segments only unless --all-spans.
    #[arg(long)]
    pub stats: bool,
    /// With --stats, group by name (the default), service, op, project or
    /// attributes.<path>.
    #[arg(long, requires = "stats")]
    pub by: Option<String>,
    /// With --stats, what ranks the groups: p95 (the default), count,
    /// error_rate or total.
    #[arg(long, value_enum, requires = "stats")]
    pub sort: Option<Sort>,
    /// With --stats, how many groups to print, 1 to 100. Default 20.
    #[arg(long, requires = "stats")]
    pub top: Option<usize>,
    /// With --stats, count every span, not segments only. Reads far more.
    #[arg(long, requires = "stats")]
    pub all_spans: bool,
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub traces: Flags,
}

/// The reader of `davy trace` and `davy traces`, which read spans only
/// as a server with `--unstable-traces` keeps them.
fn reader(data: &std::path::Path, flags: Flags) -> Result<Reader> {
    let days = flags.days()?.ok_or_else(|| {
        anyhow!("spans are read only with --unstable-traces, as davy serve runs with it")
    })?;
    Reader::open(data, days, time::now_ns())
}

/// `davy trace`: the tree, or one span with `--span`.
pub fn trace(out: &mut impl Write, err: &mut impl Write, args: &Trace) -> Result<()> {
    show_trace(out, err, &reader(&args.data, args.traces)?, args)
}

/// `davy traces`: spans, or their stats with `--stats`.
pub fn traces(out: &mut impl Write, err: &mut impl Write, args: &Traces) -> Result<()> {
    show_traces(out, err, &reader(&args.data, args.traces)?, args)
}

fn show_trace(out: &mut impl Write, err: &mut impl Write, r: &Reader, args: &Trace) -> Result<()> {
    let (at, project) = (args.at.as_deref(), args.project.as_deref());
    if let Some(span) = &args.span {
        let v = r.span(&args.trace_id, span, at, project)?;
        if args.json {
            return json(out, &v);
        }
        print_span(out, &v)?;
        return notes(err, &v.read, v.left_out);
    }
    let t = r.trace(&args.trace_id, at, project)?;
    if args.json {
        return json(out, &t);
    }
    print_tree(out, &t)?;
    if let Some(cut) = &t.truncated {
        let shown = t.spans.len();
        writeln!(
            err,
            "{} spans, the {shown} that started first shown",
            cut.spans
        )?;
    }
    notes(err, &t.read, t.left_out)
}

fn show_traces(
    out: &mut impl Write,
    err: &mut impl Write,
    r: &Reader,
    args: &Traces,
) -> Result<()> {
    let window = (Some(args.since.as_str()), args.until.as_deref());
    let project = args.project.as_deref();
    let mut filter = Filter {
        query: args.query.as_deref(),
        service: args.service.as_deref(),
        ..Filter::default()
    };
    if args.stats {
        filter.segment = (!args.all_spans).then_some(true);
        let by = args.by.as_deref().unwrap_or("name");
        let group = (
            by,
            args.sort.unwrap_or_default(),
            super::view::top(args.top),
        );
        let s = r.stats(project, window, &filter, group)?;
        if args.json {
            return json(out, &s);
        }
        print_stats(out, &s)?;
        if let Some(cap) = s.capped {
            writeln!(
                err,
                "more than {cap} values: a count a..b is at least a and at most b, a partial group counts the spans since it came back"
            )?;
        }
        writeln!(err, "{}", s.note)?;
        return notes(err, &s.read, 0);
    }
    filter.name = args.name.as_deref();
    filter.status = args.status.as_deref();
    filter.min_duration_ms = args.min_duration;
    filter.segment = args.segments.then_some(true);
    let order = (args.order, super::view::limit(args.limit));
    let found = r.search(project, window, &filter, order)?;
    if args.json {
        return json(out, &found);
    }
    print_spans(out, &found)?;
    notes(err, &found.read, 0)
}

fn json(out: &mut impl Write, v: &impl Serialize) -> Result<()> {
    writeln!(out, "{}", serde_json::to_string(v)?)?;
    Ok(())
}

/// A line per span, indented by depth: offset from the trace's start,
/// duration, status, service or project, name.
fn print_tree(out: &mut impl Write, t: &TraceView) -> Result<()> {
    let start = t.start.as_deref().unwrap_or("-");
    writeln!(out, "trace {} from {start}, {} spans", t.trace_id, t.total)?;
    for s in &t.spans {
        let indent = "  ".repeat(s.depth.unwrap_or(0));
        writeln!(
            out,
            "{:>10} {:>10} {:<5} {indent}{} {}",
            millis(s.start_ms.unwrap_or(0.0)),
            millis(s.duration_ms),
            s.status,
            safe(who(s)),
            safe(&s.name)
        )?;
    }
    for e in &t.errors {
        let span = safe(e.span.as_deref().unwrap_or("-"));
        let title = safe(&e.title);
        writeln!(out, "error {} issue {} span {span}: {title}", e.at, e.issue)?;
    }
    for l in &t.logs {
        let message = safe(&l.message);
        writeln!(out, "log {} {:<5} {message}", l.timestamp, l.level.as_str())?;
    }
    Ok(())
}

/// One span: its line, then `key=value` per attribute.
fn print_span(out: &mut impl Write, v: &SpanView) -> Result<()> {
    let s = &v.span;
    let end = s.end.as_deref().unwrap_or("-");
    let parent = s.parent.as_deref().unwrap_or("-");
    writeln!(out, "span {} of trace {} parent {parent}", s.id, v.trace_id)?;
    writeln!(
        out,
        "{end} {} {:<5} {} {}",
        millis(s.duration_ms),
        s.status,
        safe(who(s)),
        safe(&s.name)
    )?;
    for (k, value) in s.attributes.iter().flatten() {
        let value = match value {
            serde_json::Value::String(v) => v.clone(),
            other => other.to_string(),
        };
        writeln!(out, "  {}={}", safe(k), safe(&value))?;
    }
    Ok(())
}

/// A line per span: end, duration, status, project, service, trace id,
/// span id and name.
fn print_spans(out: &mut impl Write, found: &SearchView) -> Result<()> {
    for s in &found.spans {
        writeln!(
            out,
            "{} {:>10} {:<5} {} {} {} {} {}",
            s.end.as_deref().unwrap_or("-"),
            millis(s.duration_ms),
            s.status,
            safe(s.project.as_deref().unwrap_or("-")),
            safe(s.service.as_deref().unwrap_or("-")),
            s.trace_id.as_deref().unwrap_or("-"),
            s.id,
            safe(&s.name)
        )?;
    }
    Ok(())
}

/// A summary line, then a tab-separated row per group under a header.
fn print_stats(out: &mut impl Write, s: &StatsView) -> Result<()> {
    let rate = match s
        .sample_rate
        .map(|r| (r.low.to_string(), r.high.to_string()))
    {
        Some((low, high)) if low == high => format!(", kept at a rate of {low}"),
        Some((low, high)) => format!(", kept at a rate of {low} to {high}"),
        None => String::new(),
    };
    writeln!(
        out,
        "{} spans, {} in other values, {} without the field{rate}",
        s.total, s.other, s.missing
    )?;
    writeln!(
        out,
        "value\tcount\terrors\terror_rate\tp50\tp95\tp99\tmax\ttotal"
    )?;
    for g in &s.groups {
        let partial = if g.partial { " (partial)" } else { "" };
        let count = g
            .up_to
            .map_or_else(|| g.count.to_string(), |u| format!("{}..{u}", g.count));
        writeln!(
            out,
            "{}{partial}\t{count}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            safe(&g.value),
            g.errors,
            g.error_rate,
            millis(g.p50_ms),
            millis(g.p95_ms),
            millis(g.p99_ms),
            millis(g.max_ms),
            millis(g.total_ms)
        )?;
    }
    Ok(())
}

/// What a read left out, on stderr so that stdout stays rows.
fn notes(err: &mut impl Write, read: &Read, left_out: u64) -> Result<()> {
    if let Some(to) = &read.unscanned_to {
        writeln!(
            err,
            "cut by the budget or the store: spans that end up to {to} may be missing"
        )?;
    }
    if left_out > 0 {
        writeln!(
            err,
            "{left_out} cold files or blocks that may hold spans were left out: spans may be missing anywhere"
        )?;
    }
    if let Some(cold) = &read.cold {
        writeln!(err, "{}", cold.line())?;
    }
    Ok(())
}

/// The service of a span, else its project, else `-`.
fn who(s: &Shown) -> &str {
    s.service.as_deref().or(s.project.as_deref()).unwrap_or("-")
}

fn millis(ms: f64) -> String {
    format!("{ms:.1}ms")
}

/// A duration as `--min-duration` takes it: a number with ns, us, ms, s,
/// m or h, milliseconds without one, as milliseconds.
fn duration_ms(text: &str) -> Result<f64, String> {
    let at = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(at);
    let scale = match unit {
        "ns" => 1e-6,
        "us" => 1e-3,
        "" | "ms" => 1.0,
        "s" => 1e3,
        "m" => 6e4,
        "h" => 3.6e6,
        _ => return Err(format!("{text}: the unit is ns, us, ms, s, m or h")),
    };
    let n: f64 = number
        .parse()
        .map_err(|e| format!("{text} is not a duration such as 200ms: {e}"))?;
    Ok(n * scale)
}

/// Text from ingest with every control character replaced, so a stored
/// string cannot move the cursor or split a line.
fn safe(s: &str) -> Cow<'_, str> {
    text::printable(s, char::REPLACEMENT_CHARACTER)
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
