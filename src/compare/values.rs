//! The values a comparison may pick for a dimension, which the web UI's
//! builder offers as suggestions. See "Comparing cohorts" in
//! docs/design.md.

use super::{Dimension, Window, errors, sqlite};
use crate::{
    logs::store::aggregate::Key,
    query, retention,
    retention::Defaults,
    store, time,
    traces::{
        self,
        store::query::{By, Kept, Sort, StatsQuery},
        view::{Missing, Read},
    },
};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::{path::Path, time::Duration};

/// The most values a list holds.
pub const MAX_VALUES: usize = 50;
/// How long the read of a list may take: the SQLite statement of the
/// releases or environments, or the span read of the services.
pub const BUDGET: Duration = Duration::from_secs(1);
/// The read budget of a server, [`BUDGET`]. In tests it has an hour, so
/// a loaded machine cuts no read of a fixture short.
pub const SERVED: Duration = if cfg!(test) {
    Duration::from_secs(3_600)
} else {
    BUDGET
};

/// The values to pick, at most [`MAX_VALUES`], and where the budget cut
/// the read, as `span_stats` says it.
#[derive(Debug, Default, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CompareValues"))]
pub struct Values {
    pub values: Vec<Value>,
    /// What the services read of cold days, and when the budget ran out
    /// or the store failed: records up to `unscanned_to`, that nanosecond
    /// included, may be missing from the list, as `span_stats` says it. A
    /// cut list of releases or environments is empty, and `unscanned_to`
    /// is the window's last nanosecond, as a span read of it gives it.
    #[serde(flatten)]
    pub read: Read,
}

/// One value to pick.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CompareValue"))]
pub struct Value {
    pub value: String,
    /// When a release was first seen, in RFC 3339: when its first error
    /// event was received or the start of the hour of its first session,
    /// whichever is earlier, so at or up to an hour before its first
    /// event or session.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub seen: Option<String>,
}

impl Value {
    fn named(value: String) -> Self {
        Self { value, seen: None }
    }
}

/// What to list: the dimension, the project's slug, none for the
/// dimension `project`, and the window.
#[derive(Clone, Debug)]
pub struct Ask<'a> {
    pub dimension: &'a Dimension,
    pub project: Option<&'a str>,
    pub window: &'a Window,
}

/// The values of `ask` over the data directory `data` at `now`, unix
/// nanoseconds: the project's releases first seen before `until`, the
/// newest first; the environments of its issues and of its sessions in
/// the window, the most recently seen first; its services in the window's
/// entry spans, the most spans first; the live projects by slug; and none
/// for an attribute, whose values only stored documents hold. Releases,
/// environments and services are read for `budget` at most. Projects
/// without a trace retention of their own keep what `defaults` says. An
/// unknown project and one being removed are refused with [`Missing`], a
/// project given for the dimension `project` or none for another with an
/// error.
pub fn list(
    data: &Path,
    ask: &Ask<'_>,
    defaults: Defaults,
    now: i64,
    budget: Duration,
) -> Result<Values> {
    ask.dimension
        .takes_project(ask.project.is_some())
        .map_err(anyhow::Error::msg)?;
    let mut c = query::open_snapshot(data)?;
    let project = match ask.project {
        Some(slug) => Some(store::live_project(&c, slug)?.map_err(Missing)?),
        None => None,
    };
    let window = ask.window;
    match (ask.dimension, project) {
        (Dimension::Project, _) => projects(&c).map(uncut),
        (Dimension::Release, Some(id)) => bounded(&mut c, (id, window), budget, releases),
        (Dimension::Environment, Some(id)) => bounded(&mut c, (id, window), budget, environments),
        (Dimension::Service, Some(id)) => {
            let kept = Kept::new(defaults.traces.get(), retention::trace_days(&c)?, now);
            services(data, id, window, kept, budget)
        }
        _ => Ok(Values::default()),
    }
}

/// What `read` lists of `project` over `window` within `budget`, or a
/// [`cut`] when the budget stopped it.
fn bounded(
    c: &mut Connection,
    (project, window): (i64, &Window),
    budget: Duration,
    read: fn(&Connection, i64, &Window) -> rusqlite::Result<Vec<Value>>,
) -> Result<Values> {
    let listed = sqlite::within(c, sqlite::deadline(budget), |c| read(c, project, window))
        .context("listing the values to compare")?;
    Ok(listed.map_or_else(|| cut(window), uncut))
}

/// A list read whole.
fn uncut(values: Vec<Value>) -> Values {
    Values {
        values,
        read: Read::default(),
    }
}

/// A list the budget stopped before it was read: none, and every record
/// of the window unread, up to its last nanosecond, as [`services`] reads
/// it.
fn cut(window: &Window) -> Values {
    Values {
        values: Vec::new(),
        read: Read::of(None, Some(window.until() - 1)),
    }
}

fn releases(c: &Connection, project: i64, window: &Window) -> rusqlite::Result<Vec<Value>> {
    let first = errors::first_seen(c, project, window.until(), MAX_VALUES)?;
    Ok(first
        .into_iter()
        .map(|(value, ms)| Value {
            value,
            seen: Some(time::rfc3339_ms(ms)),
        })
        .collect())
}

/// The environments of the project's issues, whenever they were seen,
/// and of its sessions in the window, the most recently seen first: by
/// the newest event of each in `issue_tags` and the newest hour of its
/// sessions, then by name. The tags are read from the project's issues
/// through `issue_tags_issue`, so the cost follows the project's issues
/// and never walks the tags of every project.
const ENVIRONMENTS: &str = "SELECT value, max(at) AS last FROM (
   SELECT t.value, t.last_at AS at
     FROM issues i CROSS JOIN issue_tags t INDEXED BY issue_tags_issue
    WHERE i.project_id=?1 AND t.issue_id=i.id AND t.key='environment' AND t.value<>''
   UNION ALL
   SELECT environment, max(hour) FROM release_sessions
    WHERE project_id=?1 AND hour>=?2 AND hour<?3 AND environment<>''
    GROUP BY environment)
 GROUP BY value ORDER BY last DESC, value LIMIT ?4";

fn environments(c: &Connection, project: i64, window: &Window) -> rusqlite::Result<Vec<Value>> {
    let since = window.since().div_euclid(1_000_000);
    let until = window.until().div_euclid(1_000_000);
    let mut q = c.prepare_cached(ENVIRONMENTS)?;
    let limit = i64::try_from(MAX_VALUES).unwrap_or(i64::MAX);
    let rows = q.query_map(params![project, since, until, limit], |r| r.get(0))?;
    rows.map(|r| r.map(Value::named)).collect()
}

fn projects(c: &Connection) -> Result<Vec<Value>> {
    let mut q = c.prepare_cached(
        "SELECT slug FROM projects WHERE id NOT IN (SELECT id FROM removed_projects)
         ORDER BY slug LIMIT ?1",
    )?;
    let rows = q.query_map(params![i64::try_from(MAX_VALUES)?], |r| r.get(0))?;
    Ok(rows
        .map(|r| r.map(Value::named))
        .collect::<rusqlite::Result<_>>()?)
}

/// The services of the project's entry spans in the window, from the
/// first day retention keeps, the most spans first.
fn services(
    data: &Path,
    project: i64,
    window: &Window,
    kept: Kept,
    budget: Duration,
) -> Result<Values> {
    let until = window.until();
    let since = window.since().max(kept.since(Some(project)));
    if since >= until {
        return Ok(Values::default());
    }
    let q = StatsQuery {
        project: Some(project),
        since,
        // The window's end is not included, a span stats window's is.
        until: until - 1,
        text: vec!["segment:true".to_owned()],
        by: By::Service,
        sort: Sort::Count,
        // One more, for the empty service left out.
        top: MAX_VALUES + 1,
        values: Vec::new(),
        kept,
    };
    let stats = traces::store::query::stats_for(&traces::store::dir(data), &q, budget)?;
    let values = stats.groups.into_iter().filter_map(|g| match g.key {
        Key::Text(s) if !s.is_empty() => Some(Value::named(s.into())),
        Key::Text(_) | Key::Num(_) => None,
    });
    Ok(Values {
        values: values.take(MAX_VALUES).collect(),
        read: Read::of(stats.cold.as_ref(), stats.unscanned_to),
    })
}

#[cfg(test)]
#[path = "values_tests.rs"]
mod tests;
