//! `davy compare`: cohorts side by side, one column each, as
//! `compare_cohorts` answers them through [`super::view`]. It opens the
//! data read-only, so it runs next to `davy serve`. See "CLI" under
//! "Comparing cohorts" in docs/design.md.

use super::{
    Question, Window, spans, sqlite,
    view::{self, Budget, Call, Cohort, CompareView, PerSource, TopIssue},
};
use crate::{
    query,
    retention::{self, Days, Defaults},
    text, time,
};
use anyhow::{Result, anyhow};
use std::{borrow::Cow, collections::HashSet, fmt::Write as _, io::Write, path::PathBuf};

#[derive(clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent command-line switches"
)]
pub struct Args {
    /// release, environment, project, service or attributes.<path>, such
    /// as attributes.resource.cloud.region.
    pub dimension: String,
    /// The values compared, 2 to 6, each one cohort, matched byte for byte,
    /// case included. Leave them out for release only, to compare the
    /// project's two newest releases. A value that starts with - goes after
    /// --, as in `davy compare release --project shop -- -rc1 1.5.0`.
    pub values: Vec<String>,
    #[arg(long)]
    pub data: PathBuf,
    /// The project slug. Required for every dimension but project, whose
    /// values are the slugs.
    #[arg(long)]
    pub project: Option<String>,
    /// A duration back from now (30m, 1h, 2d) or an RFC 3339 timestamp,
    /// floored to the start of its hour.
    #[arg(long, default_value = "7d")]
    pub since: String,
    /// Like --since, raised to the end of its hour. Defaults to now.
    #[arg(long)]
    pub until: Option<String>,
    /// Counts every span, not the entry spans of each service only. Reads
    /// far more.
    #[arg(long)]
    pub all_spans: bool,
    /// Adds each cohort's spans per latency bin, the bins the same for
    /// every cohort.
    #[arg(long)]
    pub distribution: bool,
    #[arg(long)]
    pub json: bool,
    /// The error retention of projects without one of their own. Defaults
    /// to the `--error-retention-days` the last `davy serve` on this data
    /// started with, so compare answers as `compare_cohorts` does.
    #[arg(long, value_name = "N")]
    pub error_retention_days: Option<u32>,
    /// The most days any project keeps its errors. Defaults to the
    /// `--max-error-retention-days` the last `davy serve` started with.
    #[arg(long, value_name = "N")]
    pub max_error_retention_days: Option<Days>,
    /// The trace retention of projects without one of their own. Defaults
    /// to the `--trace-retention-days` the last `davy serve` started with.
    #[arg(long, value_name = "N")]
    pub trace_retention_days: Option<u32>,
    /// Turns on `davy compare`, which is not finished.
    #[arg(long, hide = true)]
    pub unstable_compare: bool,
}

/// One labelled row of the table, a cell per cohort.
type Row = (String, Vec<String>);

/// The name of a number of a block `B` and how a cell shows it.
type Number<B> = (&'static str, fn(&B) -> Option<String>);

/// `davy compare`: the table, or with `--json` what `compare_cohorts`
/// answers.
pub fn run(out: &mut impl Write, err: &mut impl Write, args: &Args) -> Result<()> {
    let budget = Budget {
        sqlite: sqlite::BUDGET,
        spans: spans::BUDGET,
    };
    show(out, err, args, time::now_ns(), budget)
}

/// [`run`] at `now`, unix nanoseconds, with the reads' `budget`.
pub(crate) fn show(
    out: &mut impl Write,
    err: &mut impl Write,
    args: &Args,
    now: i64,
    budget: Budget,
) -> Result<()> {
    anyhow::ensure!(
        args.unstable_compare,
        "davy compare is not finished, so it is off in this release"
    );
    let values = (!args.values.is_empty()).then(|| args.values.clone());
    let question = Question::parse(&args.dimension, args.project.clone(), values)
        .map_err(anyhow::Error::msg)?;
    let window =
        Window::parse(Some(&args.since), args.until.as_deref(), now).map_err(anyhow::Error::msg)?;
    let call = Call {
        question: &question,
        window,
        segment: !args.all_spans,
        distribution: args.distribution,
    };
    let v = view::build(&args.data, &call, defaults(args)?, now, budget)?;
    if args.json {
        writeln!(out, "{}", text::json(&v, false)?)?;
        return Ok(());
    }
    print_table(out, &v)?;
    notes(err, &v)
}

/// The server's retention: what the last `davy serve` on the data
/// recorded, the built-in defaults before any did, and each flag given in
/// its place.
fn defaults(args: &Args) -> Result<Defaults> {
    let days = |n: Option<u32>, flag: &str| {
        n.map(Days::new)
            .transpose()
            .map_err(|e| anyhow!("{flag}: {e}"))
    };
    let errors = days(args.error_retention_days, "--error-retention-days")?;
    let traces = days(args.trace_retention_days, "--trace-retention-days")?;
    let recorded = retention::recorded::read(&query::open(&args.data)?, Defaults::default())?;
    Ok(Defaults {
        errors: errors.unwrap_or(recorded.errors),
        max_errors: args.max_error_retention_days.or(recorded.max_errors),
        traces: traces.unwrap_or(recorded.traces),
        ..recorded
    })
}

/// A summary line, a header of the values, a tab-separated row per number
/// named as `--json` names it, then the title of each issue listed.
fn print_table(out: &mut impl Write, v: &CompareView) -> Result<()> {
    let project = v.project.as_deref().map_or(Cow::from("projects"), safe);
    let hours = if v.hours == 1 { "hour" } else { "hours" };
    let mut heading = format!("{project}, {} to {}, {} {hours}", v.since, v.until, v.hours);
    if let Some(d) = &v.users_days {
        write!(heading, ", users of {} to {}", d.from, d.to)?;
    }
    if let Some(r) = v.sample_rate {
        if r.low.to_bits() == r.high.to_bits() {
            write!(heading, ", spans kept at a rate of {}", r.low)?;
        } else {
            write!(heading, ", spans kept at a rate of {} to {}", r.low, r.high)?;
        }
    }
    writeln!(out, "{heading}")?;
    let values: Vec<_> = v.cohorts.iter().map(|c| safe(&c.value)).collect();
    writeln!(out, "{}\t{}", safe(&v.dimension), values.join("\t"))?;
    for (label, cells) in rows(v) {
        writeln!(out, "{label}\t{}", cells.join("\t"))?;
    }
    let mut seen = HashSet::new();
    let issues = v.cohorts.iter().filter_map(|c| c.errors.as_ref());
    for i in issues.flat_map(|e| &e.top_issues) {
        if seen.insert(i.id) {
            writeln!(out, "issue {}: {}", i.id, safe(&i.title))?;
        }
    }
    Ok(())
}

/// The rows of `v`, a missing number as `-`, leaving out a row no cohort
/// has a number in.
fn rows(v: &CompareView) -> Vec<Row> {
    let mut t = Table {
        cohorts: &v.cohorts,
        rows: Vec::new(),
    };
    t.block::<view::Seen>(
        "seen",
        |c| c.seen.as_ref(),
        &[
            ("from", |s| Some(s.from.clone())),
            ("to", |s| Some(s.to.clone())),
        ],
    );
    t.block::<view::Errors>(
        "errors",
        |c| c.errors.as_ref(),
        &[
            ("events", |e| Some(e.events.to_string())),
            ("errors", |e| Some(e.errors.to_string())),
            ("per_hour", |e| Some(e.per_hour.to_string())),
            ("per_1k_sessions", |e| Some(e.per_1k_sessions?.to_string())),
            ("issues", |e| Some(e.issues.to_string())),
        ],
    );
    let errors = v.cohorts.iter().filter_map(|c| c.errors.as_ref());
    for n in 0..errors.map(|e| e.top_issues.len()).max().unwrap_or(0) {
        t.add(format!("errors.top_issues.{}", n + 1), |c| {
            c.errors.as_ref()?.top_issues.get(n).map(issue)
        });
    }
    t.block::<view::Sessions>(
        "sessions",
        |c| c.sessions.as_ref(),
        &[
            ("started", |s| Some(s.started.to_string())),
            ("errored", |s| Some(s.errored.to_string())),
            ("crashed", |s| Some(s.crashed.to_string())),
            ("abnormal", |s| Some(s.abnormal.to_string())),
            ("crash_free", |s| Some(s.crash_free?.to_string())),
            ("errored_share", |s| Some(s.errored_share?.to_string())),
        ],
    );
    t.block::<view::Users>(
        "users",
        |c| c.users.as_ref(),
        &[
            ("users", |u| Some(u.users.to_string())),
            ("errored_users", |u| Some(u.errored_users.to_string())),
            ("crashed_users", |u| Some(u.crashed_users.to_string())),
            ("crash_free_users", |u| Some(u.crash_free_users.to_string())),
        ],
    );
    t.block::<view::Spans>(
        "spans",
        |c| c.spans.as_ref(),
        &[
            ("count", |s| Some(s.count.to_string())),
            ("errors", |s| Some(s.errors.to_string())),
            ("error_rate", |s| Some(s.error_rate.to_string())),
            ("p50_ms", |s| Some(s.p50_ms?.to_string())),
            ("p95_ms", |s| Some(s.p95_ms?.to_string())),
            ("p99_ms", |s| Some(s.p99_ms?.to_string())),
            ("max_ms", |s| Some(s.max_ms?.to_string())),
        ],
    );
    for (n, edge) in v.edges_ms.iter().flat_map(|e| e.windows(2)).enumerate() {
        t.add(format!("bins {}..{} ms", edge[0], edge[1]), |c| {
            Some(c.bins.as_ref()?.get(n)?.to_string())
        });
    }
    t.rows
}

/// The rows of a table being built over its cohorts.
struct Table<'a> {
    cohorts: &'a [Cohort],
    rows: Vec<Row>,
}

impl Table<'_> {
    /// A row of `cell` of each cohort, unless no cohort has one.
    fn add(&mut self, label: String, cell: impl Fn(&Cohort) -> Option<String>) {
        let cells: Vec<String> = self
            .cohorts
            .iter()
            .map(|c| cell(c).unwrap_or("-".into()))
            .collect();
        if cells.iter().any(|c| c != "-") {
            self.rows.push((label, cells));
        }
    }

    /// A row per number of a block `of` a cohort, labelled `name.number`.
    fn block<B>(&mut self, name: &str, of: fn(&Cohort) -> Option<&B>, numbers: &[Number<B>]) {
        for (number, cell) in numbers {
            self.add(format!("{name}.{number}"), |c| cell(of(c)?));
        }
    }
}

/// An issue's cell: its id and events, and whether no other cohort has it,
/// `only here: -` when the answer leaves that out.
fn issue(i: &TopIssue) -> String {
    let events = if i.events == 1 { "event" } else { "events" };
    let only = match i.only_here {
        Some(true) => ", only here",
        Some(false) => "",
        None => ", only here: -",
    };
    format!("{} ({} {events}{only})", i.id, i.events)
}

/// What the read left out, on stderr so that stdout stays the table:
/// where a source starts later or keeps none of the window, where a budget
/// cut it, the cold read and the notes of the answer. A cut of the cold
/// spans is said once, by the cold line, which says why.
fn notes(err: &mut impl Write, v: &CompareView) -> Result<()> {
    for (source, at) in per_source(v.from.as_ref()) {
        if at == v.until {
            writeln!(err, "{source}: none of the window is kept")?;
        } else {
            writeln!(err, "{source} from {at}, as nothing older is kept")?;
        }
    }
    let cold_cut = v.cold.as_ref().is_some_and(|c| c.unscanned_to.is_some());
    for (source, to) in per_source(v.unscanned_to.as_ref()) {
        match source {
            "spans" if cold_cut => {}
            // Only the span read reads an object store.
            "spans" => writeln!(
                err,
                "cut by the budget or the store: spans up to {to} may be missing"
            )?,
            _ => writeln!(err, "cut by the budget: {source} up to {to} may be missing")?,
        }
    }
    if let Some(cold) = &v.cold {
        writeln!(err, "{}", cold.line_of("spans"))?;
    }
    for note in &v.notes {
        writeln!(err, "{}", safe(note))?;
    }
    Ok(())
}

/// The times of `p`, each with its source.
fn per_source(p: Option<&PerSource>) -> Vec<(&'static str, &str)> {
    let Some(p) = p else { return Vec::new() };
    [
        ("errors", &p.errors),
        ("sessions", &p.sessions),
        ("spans", &p.spans),
    ]
    .into_iter()
    .filter_map(|(source, at)| Some((source, at.as_deref()?)))
    .collect()
}

/// Text from ingest with every control character replaced, so a stored
/// string cannot move the cursor or split a line.
fn safe(s: &str) -> Cow<'_, str> {
    text::printable(s, char::REPLACEMENT_CHARACTER)
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
