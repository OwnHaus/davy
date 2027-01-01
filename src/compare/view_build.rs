//! Builds a comparison from the SQLite read and the span read, as
//! `compare_cohorts` answers it. See "Comparing cohorts" in
//! docs/design.md.

use super::{
    Cohort, CompareView, Days, MIN_SPANS_P95, MIN_SPANS_P99, PerSource, Read, Spans as SpanNumbers,
};
use crate::{
    compare::{
        Dimension, Question, Window, bins, errors, gate, spans,
        sqlite::{self, Column, Targets},
    },
    items::session::KEEP_DAYS,
    logs::store::aggregate::Key,
    query, retention,
    retention::Defaults,
    store, time,
    time::DAY_NS,
    traces::{self, store::query::Kept, view::Missing},
};
use anyhow::{Context as _, Result};
use rusqlite::Connection;
use std::{path::Path, time::Duration};

/// What a comparison asks: the question, checked, its window and how it
/// reads spans.
#[derive(Clone, Debug)]
pub struct Call<'a> {
    pub question: &'a Question,
    pub window: Window,
    /// Entry spans only, the default; false reads every span.
    pub segment: bool,
    /// Whether the answer holds `edges_ms` and each cohort's `bins`.
    pub distribution: bool,
}

/// How long the reads of a comparison may take.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// The SQLite reads', [`sqlite::BUDGET`] but in tests. Its deadline
    /// starts just before them, after the projects and values are
    /// resolved.
    pub sqlite: Duration,
    /// The span read's, [`spans::BUDGET`] but in tests.
    pub spans: Duration,
}

impl Budget {
    /// The budgets of a server's reads, [`sqlite::BUDGET`] and
    /// [`spans::BUDGET`]. In tests each has an hour, so a loaded machine
    /// cuts no read of a fixture short.
    pub const SERVED: Self = if cfg!(test) {
        Self {
            sqlite: Duration::from_secs(3_600),
            spans: Duration::from_secs(3_600),
        }
    } else {
        Self {
            sqlite: sqlite::BUDGET,
            spans: spans::BUDGET,
        }
    };
}

/// What the SQLite half of a comparison read and counted.
struct Counts {
    /// The window read: the call's from where errors and sessions start,
    /// none when retention keeps none of it and nothing was read.
    read: Option<Window>,
    counted: sqlite::Read,
}

/// The cohorts as the call resolved them.
struct Resolved {
    /// The project read and its slug, none for the dimension `project`.
    project: Option<(i64, String)>,
    /// Each cohort's project and value, in the order of the answer.
    cohorts: Vec<(i64, String)>,
    /// Whether the values are the project's newest releases, as the call
    /// named none.
    picked: bool,
}

/// What `call` answers over the data directory `data` at `now`, unix
/// nanoseconds, where projects without a retention of their own keep
/// what `defaults` says. An unknown project and one being removed are
/// refused with [`Missing`].
pub fn build(
    data: &Path,
    call: &Call<'_>,
    defaults: Defaults,
    now: i64,
    budget: Budget,
) -> Result<CompareView> {
    let mut c = query::open_snapshot(data)?;
    let resolved = resolve(&c, call)?;
    let dimension = call.question.dimension();
    let counts = match Column::of(dimension) {
        Some(column) => {
            let read = call.window.starting(start(&c, &resolved, defaults, now)?);
            let targets = Targets {
                column,
                cohorts: resolved.cohorts.clone(),
            };
            let counted = match &read {
                Some(w) => sqlite::read(&mut c, &targets, w, sqlite::deadline(budget.sqlite))?,
                None => sqlite::Read::nothing(targets.cohorts.len()),
            };
            Some(Counts { read, counted })
        }
        None => None,
    };
    let kept = Kept::new(defaults.traces.get(), retention::trace_days(&c)?, now);
    let ask = spans::Ask {
        dimension,
        project: resolved.project.as_ref().map(|(id, _)| *id),
        cohorts: resolved.cohorts.iter().map(|c| key(dimension, c)).collect(),
        window: &call.window,
        segment: call.segment,
        kept,
    };
    let spans = spans::read(&traces::store::dir(data), &ask, budget.spans)?;
    Ok(assemble(call, &resolved, counts, spans))
}

/// The projects and values of `call`: the projects by slug, refused when
/// unknown or being removed, and the newest releases when it names none.
fn resolve(c: &Connection, call: &Call<'_>) -> Result<Resolved> {
    let live = |slug: &str| -> Result<i64> {
        store::live_project(c, slug)?.map_err(|e| anyhow::Error::from(Missing(e)))
    };
    let q = call.question;
    let Some(slug) = q.project() else {
        let values = q.cohorts().context("the dimension project takes values")?;
        let cohorts = values
            .values()
            .iter()
            .map(|slug| Ok((live(slug)?, slug.clone())))
            .collect::<Result<_>>()?;
        return Ok(Resolved {
            project: None,
            cohorts,
            picked: false,
        });
    };
    let id = live(slug)?;
    let (values, picked) = if let Some(given) = q.cohorts() {
        (given.values().to_vec(), false)
    } else {
        let newest = errors::newest_releases(c, id, slug, call.window.until())?;
        (newest.values().to_vec(), true)
    };
    Ok(Resolved {
        project: Some((id, slug.to_owned())),
        cohorts: values.into_iter().map(|v| (id, v)).collect(),
        picked,
    })
}

/// A cohort as the span read matches it: the project's id for the
/// dimension `project`, else the value.
fn key(dimension: &Dimension, (project, value): &(i64, String)) -> Key {
    match dimension {
        Dimension::Project => Key::Num(project.cast_unsigned()),
        _ => Key::Text(value.as_str().into()),
    }
}

/// Where errors and sessions start, unix nanoseconds: at the latest
/// error retention of the projects read, so every project's cohort
/// covers the same hours, or at the first day `release_sessions` and
/// `release_users` keep, whichever is later, so both sources cover the
/// same hours and `per_1k_sessions` divides counts of the same time.
fn start(c: &Connection, resolved: &Resolved, defaults: Defaults, now: i64) -> Result<i64> {
    let now_ms = now.div_euclid(1_000_000);
    let mut start = now
        .div_euclid(DAY_NS)
        .saturating_sub(KEEP_DAYS)
        .saturating_mul(DAY_NS);
    let slugs = match &resolved.project {
        Some((_, slug)) => vec![slug.as_str()],
        None => resolved.cohorts.iter().map(|(_, s)| s.as_str()).collect(),
    };
    for slug in slugs {
        if let Some(r) = retention::one(c, slug, defaults, now_ms)? {
            start = start.max(r.errors.days.cutoff_ms(now_ms).saturating_mul(1_000_000));
        }
    }
    Ok(start)
}

/// Where each source starts when later than the window's `since`: errors
/// and sessions where `counts` read from, `until` when they read nothing,
/// and the spans where their read says. None when every source covers
/// the whole window.
fn from(w: &Window, counts: Option<&Counts>, spans: Option<String>) -> Option<PerSource> {
    let mut out = PerSource {
        spans,
        ..PerSource::default()
    };
    if let Some(counts) = counts {
        let start = counts.read.map_or(w.until(), |r| r.since());
        let later = (start > w.since()).then(|| time::rfc3339(start));
        out.errors.clone_from(&later);
        out.sessions = later;
    }
    (out != PerSource::default()).then_some(out)
}

/// The whole UTC days the users were counted over.
fn days(read: Window) -> Days {
    let (first, last) = read.users_days();
    Days {
        from: first.to_string(),
        to: last.to_string(),
    }
}

/// The answer from what each read counted.
fn assemble(
    call: &Call<'_>,
    resolved: &Resolved,
    counts: Option<Counts>,
    spans: spans::Read,
) -> CompareView {
    let q = call.question;
    let w = &call.window;
    let shared = call
        .distribution
        .then(|| bins::of(&spans.cohorts.iter().map(|s| &s.hist).collect::<Vec<_>>()))
        .flatten();
    // Every source read keeps none of the window, so nothing was read.
    let none_kept = counts.as_ref().is_none_or(|c| c.read.is_none())
        && spans.from.as_deref() == Some(time::rfc3339(w.until()).as_str());
    let from = from(w, counts.as_ref(), spans.from);
    let users_days = counts.as_ref().and_then(|c| c.read).map(days);
    let mut unscanned_to = PerSource {
        spans: spans.unscanned_to,
        ..PerSource::default()
    };
    let mut users_cut = false;
    let mut sql = match counts {
        Some(Counts { counted, .. }) => {
            unscanned_to.errors = counted.unscanned_to.errors;
            unscanned_to.sessions = counted.unscanned_to.sessions;
            users_cut = counted.users_cut;
            counted.cohorts.into_iter().map(Some).collect()
        }
        None => Vec::new(),
    };
    sql.resize_with(resolved.cohorts.len(), || None);
    let cohorts: Vec<Cohort> = resolved
        .cohorts
        .iter()
        .zip(sql)
        .zip(spans.cohorts)
        .enumerate()
        .map(|(i, (((_, value), sql), span))| {
            let (seen, errors, sessions, users) = sql.map_or((None, None, None, None), |s| {
                (s.seen, Some(s.errors), Some(s.sessions), s.users)
            });
            Cohort {
                value: value.clone(),
                seen,
                errors,
                sessions,
                users,
                spans: Some(span.spans),
                bins: shared.as_ref().map(|b| b.counts[i].clone()),
            }
        })
        .collect();
    let cut = unscanned_to != PerSource::default();
    let gate = gate::of(
        &q.dimension().to_string(),
        &cohorts,
        cut.then_some(&unscanned_to),
    );
    CompareView {
        dimension: q.dimension().to_string(),
        project: q.project().map(str::to_owned),
        since: time::rfc3339(w.since()),
        until: time::rfc3339(w.until()),
        hours: w.hours(),
        users_days,
        notes: notes(
            resolved,
            &cohorts,
            users_cut,
            Coverage {
                cut: cut || users_cut,
                none_kept,
            },
        ),
        cohorts,
        gate,
        edges_ms: shared.map(|b| b.edges_ms),
        from,
        unscanned_to: cut.then_some(unscanned_to),
        cold: spans.cold,
        sample_rate: spans.sample_rate,
        read: Read {
            users_cut,
            none_kept,
        },
    }
}

/// How much of the window the reads covered.
#[derive(Clone, Copy)]
struct Coverage {
    /// A budget cut a source.
    cut: bool,
    /// Every source read keeps none of the window, so none was read.
    none_kept: bool,
}

/// What the numbers alone do not say: the releases picked, how far to
/// trust a percentile, why one is left out, the users left out and the
/// values that matched nothing, in what was read when a budget cut a
/// source, and not blaming the values when no source keeps any of the
/// window.
fn notes(resolved: &Resolved, cohorts: &[Cohort], users_cut: bool, read: Coverage) -> Vec<String> {
    let mut notes = Vec::new();
    if resolved.picked
        && let (Some((_, slug)), [newer, older, ..]) = (&resolved.project, cohorts)
    {
        notes.push(format!(
            "values were left out, so the two newest releases of {slug} first seen before until in errors or sessions are compared: {:?} and {:?}",
            newer.value, older.value
        ));
    }
    notes.push(
        "Percentiles are within 1% and counts are of the spans stored, never scaled.".to_owned(),
    );
    let few = |s: &SpanNumbers| (1..MIN_SPANS_P99).contains(&s.count);
    if cohorts.iter().filter_map(|c| c.spans.as_ref()).any(few) {
        notes.push(format!(
            "p95_ms is left out of a cohort with fewer than {MIN_SPANS_P95} spans and p99_ms of one with fewer than {MIN_SPANS_P99}, as by nearest rank they would be its longest span."
        ));
    }
    if users_cut {
        notes.push(format!(
            "users are left out of every cohort: counting them took longer than the {} s the errors, sessions and users have, and a shorter window brings them back.",
            sqlite::BUDGET.as_secs()
        ));
    }
    let empty: Vec<String> = cohorts
        .iter()
        .filter(|c| nothing(c))
        .map(|c| format!("{:?}", c.value))
        .collect();
    if read.none_kept {
        notes.push(format!(
            "no source keeps any of the window, so nothing matched {}: retention deleted what is older, and a later since reads what is kept.",
            empty.join(", ")
        ));
    } else if !empty.is_empty() {
        let read = if read.cut {
            " in what was read before a budget ran out"
        } else {
            ""
        };
        notes.push(format!(
            "nothing in any source matched {}{read}: a value matches byte for byte, case included, so check its spelling against what your apps send.",
            empty.join(", ")
        ));
    }
    notes
}

/// Whether no source holds a record of the cohort in the window.
fn nothing(c: &Cohort) -> bool {
    c.errors.as_ref().is_none_or(|e| e.events == 0)
        && c.sessions.as_ref().is_none_or(|s| s.started == 0)
        && c.users.is_none()
        && c.spans.as_ref().is_none_or(|s| s.count == 0)
}

#[cfg(test)]
#[path = "view_build_tests.rs"]
mod tests;
