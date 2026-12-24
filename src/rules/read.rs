//! A stored rule as [`super::view`] shows it: its targets by kind, its
//! numbers of the last 24 hours, and for one rule its newest firings with
//! what became of each delivery. Every read goes through an index of the
//! rule's id.

use super::{
    Outcome, State,
    store::{self, Stored},
    view::{Delivered, Delivery, FiringView, IssueRef, Read, RuleDetail, RuleView, Target},
    words,
};
use crate::{alert, compare::sqlite, query, time::rfc3339_ms};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::{fmt, path::Path, time::Duration};

/// The newest firings `show` and the MCP tool `rules` give of a rule.
pub const SHOWN_FIRINGS: i64 = 20;
/// The newest firings the web UI gives of a rule.
pub const RULE_FIRINGS: i64 = 50;
/// Rules [`some`] gives at most.
pub const LISTED: usize = 100;
/// Why a [`bounded`] read gave nothing: it ran past its budget.
pub const SLOW: &str = "reading the rules took longer than 1 s: give project, state or id";

/// The error of a [`bounded`] read that ran past its budget; it says
/// [`SLOW`]. The web UI answers it with a `503`.
#[derive(Debug)]
pub struct Slow;

impl fmt::Display for Slow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(SLOW)
    }
}

impl std::error::Error for Slow {}
const DAY_MS: i64 = 86_400_000;
/// The open firings of rule ?1, counted in `rule_firings_open`, which
/// holds open firings only. `INDEXED BY` keeps the count there whatever
/// the planner's statistics say, as `rule_firings_rule` holds every firing
/// of the rule's last 30 days.
pub(super) const OPEN: &str = "SELECT count(*) FROM rule_firings INDEXED BY rule_firings_open
     WHERE rule_id=?1 AND closed_at IS NULL";
/// The web address of the open ticket of issue ?1 in a channel firing ?2
/// told, of the lowest channel id. A ticket opened by hand in a channel
/// the firing did not tell is not its ticket.
pub(super) const TICKET: &str = "SELECT l.url FROM notifications n
     JOIN issue_links l ON l.issue_id=?1 AND l.channel_id=n.channel_id
     WHERE n.firing_id=?2 AND l.state='open' AND l.url LIKE 'https://%'
     ORDER BY l.channel_id LIMIT 1";

/// The rules shown at `now` of `project`, or of every project, by id.
pub fn list(c: &Connection, project: Option<i64>, now: i64) -> Result<Vec<RuleView>> {
    store::load(c, project, now)?
        .iter()
        .map(|s| view(c, s, now))
        .collect()
}

/// At most [`LISTED`] of the rules shown at `now` of `project`, or of
/// every project, in `state` or in any, by id, with whether there were
/// more.
pub fn some(
    c: &Connection,
    (project, state): (Option<i64>, Option<State>),
    now: i64,
) -> Result<(Vec<RuleView>, bool)> {
    let limit = i64::try_from(LISTED.saturating_add(1))?;
    let found = store::some(c, (project, state), now, limit)?;
    let rules = found
        .iter()
        .take(LISTED)
        .map(|s| view(c, s, now))
        .collect::<Result<Vec<_>>>()?;
    Ok((rules, found.len() > LISTED))
}

/// What `f` reads on a fresh read connection of `data` within
/// [`sqlite::BUDGET`]; past it, the error [`Slow`]. The MCP tool `rules`
/// and the web UI read through here, so a slow read never holds a
/// connection for long.
pub fn bounded<T>(data: &Path, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    bounded_by(data, sqlite::BUDGET, f)
}

/// [`bounded`] within `budget`; a test gives zero to see [`Slow`].
pub fn bounded_by<T>(
    data: &Path,
    budget: Duration,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let mut c = query::open(data)?;
    match sqlite::within(&mut c, sqlite::deadline(budget), |c| Ok(f(c)))? {
        Some(Ok(read)) => Ok(read),
        Some(Err(e)) if !interrupted(&e) => Err(e),
        Some(Err(_)) | None => Err(Slow.into()),
    }
}

/// Whether `e` is a statement SQLite stopped at the deadline.
fn interrupted(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|e| e.downcast_ref::<rusqlite::Error>())
        .any(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted))
}

/// Rule `id` with its newest `shown` firings, unless it is not shown at
/// `now`.
pub fn detail(c: &Connection, id: i64, now: i64, shown: i64) -> Result<Option<RuleDetail>> {
    let Some(stored) = store::get(c, id, now)? else {
        return Ok(None);
    };
    Ok(Some(RuleDetail {
        rule: view(c, &stored, now)?,
        firings: firings(c, &stored, shown)?,
        firings_shown: shown,
    }))
}

/// `stored` with its targets and its numbers as of `now`.
pub fn view(c: &Connection, stored: &Stored, now: i64) -> Result<RuleView> {
    let rule = &stored.rule;
    let targets = rule
        .targets
        .ids()
        .iter()
        .map(|&channel| {
            let kind: alert::Kind = c
                .prepare_cached("SELECT kind FROM channels WHERE id=?1")?
                .query_row([channel], |r| r.get(0))?;
            Ok(Target {
                channel,
                kind: kind.as_str(),
            })
        })
        .collect::<Result<_>>()?;
    let numbers = numbers(c, stored.id, now)?;
    Ok(RuleView {
        id: stored.id,
        project: stored.slug.clone(),
        name: rule.name.as_str().to_owned(),
        state: rule.state,
        kind: rule.condition.kind(),
        condition: rule.condition.params(),
        in_words: words::of(&rule.condition),
        severity: rule.severity,
        max_per_hour: rule.max_per_hour,
        targets,
        by: stored.created_by.clone(),
        expires_at: stored.expires_at.map(rfc3339_ms),
        open: numbers.open,
        fired_24h: numbers.fired,
        suppressed_24h: numbers.suppressed,
        last_fired: numbers.last.map(rfc3339_ms),
        evaluated_at: stored.evaluated_at.map(rfc3339_ms),
        cut: stored.cut_at.map(rfc3339_ms),
        capped: stored.capped_at.map(rfc3339_ms),
    })
}

#[derive(Default)]
struct Numbers {
    open: u64,
    fired: u64,
    suppressed: u64,
    last: Option<i64>,
}

/// The open firings of rule `id`, the ones that opened in the 24 hours
/// before `now`, every outcome counted, with the suppressed among them,
/// and when the newest opened. The firings are read newest first until
/// one is older than a day.
fn numbers(c: &Connection, id: i64, now: i64) -> Result<Numbers> {
    let mut n = Numbers {
        open: c
            .prepare_cached(OPEN)?
            .query_row([id], |r| r.get::<_, i64>(0))?
            .unsigned_abs(),
        ..Numbers::default()
    };
    let since = now.saturating_sub(DAY_MS);
    let mut q = c.prepare_cached(
        "SELECT opened_at, outcome FROM rule_firings WHERE rule_id=?1 ORDER BY id DESC",
    )?;
    let mut rows = q.query([id])?;
    while let Some(row) = rows.next()? {
        let opened: i64 = row.get(0)?;
        n.last = n.last.or(Some(opened));
        if opened < since {
            break;
        }
        n.fired = n.fired.saturating_add(1);
        if row.get::<_, String>(1)? == Outcome::Suppressed.as_str() {
            n.suppressed = n.suppressed.saturating_add(1);
        }
    }
    Ok(n)
}

/// The newest `shown` firings of `stored`, newest first.
fn firings(c: &Connection, stored: &Stored, shown: i64) -> Result<Vec<FiringView>> {
    type Row = (
        i64,
        i64,
        Option<i64>,
        String,
        i64,
        Option<i64>,
        Option<String>,
    );
    let rows: Vec<Row> = c
        .prepare_cached(
            "SELECT f.id, f.opened_at, f.closed_at, f.outcome, f.value, f.issue_id, i.title
             FROM rule_firings f LEFT JOIN issues i ON i.id=f.issue_id
             WHERE f.rule_id=?1 ORDER BY f.id DESC LIMIT ?2",
        )?
        .query_map(params![stored.id, shown], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(id, opened, closed, outcome, value, issue, title)| {
            let link = match issue {
                Some(issue) => ticket(c, issue, id)?,
                None => None,
            };
            Ok(FiringView {
                id,
                opened_at: rfc3339_ms(opened),
                closed_at: closed.map(rfc3339_ms),
                outcome: Outcome::parse(&outcome).map_err(anyhow::Error::msg)?,
                value: u64::try_from(value).unwrap_or(0),
                issue: issue.map(|id| IssueRef {
                    id,
                    title: title.unwrap_or_default(),
                }),
                read: Read::of(&stored.rule.condition, opened),
                deliveries: deliveries(c, id)?,
                link,
            })
        })
        .collect()
}

/// [`TICKET`] of `issue` for firing `firing`.
fn ticket(c: &Connection, issue: i64, firing: i64) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(c.prepare_cached(TICKET)?
        .query_row([issue, firing], |r| r.get(0))
        .optional()?)
}

/// The outbox rows of firing `id`, oldest first.
fn deliveries(c: &Connection, id: i64) -> Result<Vec<Delivery>> {
    Ok(c.prepare_cached(
        "SELECT n.channel_id, ch.kind, n.sent_at IS NOT NULL, n.failed_at IS NOT NULL,
         n.attempts, n.last_error
         FROM notifications n JOIN channels ch ON ch.id=n.channel_id
         WHERE n.firing_id=?1 ORDER BY n.id",
    )?
    .query_map([id], |r| {
        let kind: alert::Kind = r.get(1)?;
        let state = match (r.get::<_, bool>(2)?, r.get::<_, bool>(3)?) {
            (true, _) => Delivered::Sent,
            (false, true) => Delivered::Failed,
            (false, false) => Delivered::Waiting,
        };
        Ok(Delivery {
            channel: r.get(0)?,
            kind: kind.as_str(),
            state,
            attempts: r.get(4)?,
            last_error: r.get(5)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
