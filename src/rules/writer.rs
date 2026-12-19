//! Rules on events: `issue.new` and `issue.regressed` decided in the
//! writer, in the transaction that stores the event, so a firing exists
//! exactly when its event does (docs/design.md, "In the writer"). Only a
//! server started with `--unstable-rules` decides them; one without it
//! queues the built-in notices as it always did.

use super::{Condition, EventFilter, Kind, Outcome, Params, Severity, State};
use crate::{
    alert::{
        self, Notice,
        fired::{Fired, Firing, Rule as FiredRule, Subject},
        rule_queue::Scope,
    },
    event::{ErrorEvent, Level, Timestamp},
};
use anyhow::Result;
use rusqlite::{Connection, params};

const HOUR_MS: Timestamp = 3_600_000;

/// What the writer needs to decide rules on events: where the links of
/// their notices start.
#[derive(Clone, Debug)]
pub struct OnEvents {
    base: String,
}

impl OnEvents {
    #[must_use]
    pub fn new(public_url: &url::Url) -> Self {
        Self {
            base: public_url.as_str().trim_end_matches('/').to_owned(),
        }
    }

    /// The public URL without its last `/`, where links start.
    pub(super) fn base(&self) -> &str {
        &self.base
    }
}

/// Queues what `notice`, the built-in notice of `e` opening or reopening
/// an issue of `project`, sets off. Without `rules` that is the notice on
/// every channel of the scope, as before rules. With them, each matching
/// rule of the notice's kind stores a firing and a sent one queues
/// `rule.fired` to its targets; the built-in notice then goes to every
/// other channel but those set to hear of issues through rules only. A
/// project being removed gets neither, as no notice goes out for it.
pub fn on_issue(
    c: &Connection,
    project: i64,
    notice: &Notice,
    e: &ErrorEvent,
    rules: Option<&OnEvents>,
) -> Result<()> {
    let Some(rules) = rules else {
        return alert::store::notify(c, project, notice, e.received_at);
    };
    if !crate::removal::accepts(c, project)? {
        return Ok(());
    }
    let found = match notice {
        Notice::IssueNew(_) => candidates(c, project, Kind::IssueNew, e.received_at)?,
        Notice::IssueRegressed(_) => candidates(c, project, Kind::IssueRegressed, e.received_at)?,
        _ => Vec::new(),
    };
    let mut scope = Scope::read(c, project, found.first().map(|r| r.slug.clone()))?;
    fire(c, &mut scope, notice, e, (rules, found))?;
    scope.issue(c, notice, e.received_at)
}

/// A rule of a project and a kind, as [`candidates`] reads it.
struct Candidate {
    id: i64,
    slug: String,
    name: String,
    state: State,
    filter: EventFilter,
    severity: Severity,
    max_per_hour: u32,
}

/// Stores the firing of each of `found` that `e` sets off and queues the
/// notices of the sent ones to their targets in `scope`. A live rule none
/// of whose targets is in the scope stores `suppressed`: it tells nobody,
/// so it uses none of the cap.
fn fire(
    c: &Connection,
    scope: &mut Scope,
    notice: &Notice,
    e: &ErrorEvent,
    (rules, found): (&OnEvents, Vec<Candidate>),
) -> Result<()> {
    let (Some(issue), regressed) = (notice.issue(), matches!(notice, Notice::IssueRegressed(_)))
    else {
        return Ok(());
    };
    let at = e.received_at;
    for rule in found {
        if !matches(&rule.filter, e) {
            continue;
        }
        let targets: Vec<i64> = match rule.state {
            State::Live => c
                .prepare_cached("SELECT channel_id FROM rule_targets WHERE rule_id=?1")?
                .query_map([rule.id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
            _ => Vec::new(),
        };
        let outcome = match rule.state {
            State::Draft => Outcome::Draft,
            _ if !scope.reaches(&targets) => Outcome::Suppressed,
            _ if capped(c, rule.id, rule.max_per_hour, at)? => Outcome::Suppressed,
            _ => Outcome::Sent,
        };
        let firing: i64 = c
            .prepare_cached(
                "INSERT INTO rule_firings(rule_id,issue_id,opened_at,closed_at,value,outcome)
                 VALUES (?1,?2,?3,?3,1,?4) RETURNING id",
            )?
            .query_row(params![rule.id, issue.id, at, outcome.as_str()], |r| {
                r.get(0)
            })?;
        if outcome != Outcome::Sent {
            continue;
        }
        let kind = if regressed {
            Kind::IssueRegressed
        } else {
            Kind::IssueNew
        };
        let fired = Notice::RuleFired(Box::new(Fired {
            rule: FiredRule {
                id: rule.id,
                name: rule.name,
                kind: kind.as_str(),
                severity: rule.severity,
                query: None,
            },
            firing: Firing::instant(firing, at),
            subject: if regressed {
                Subject::Regressed(issue.clone())
            } else {
                Subject::New(issue.clone())
            },
            link: format!("{}/ui/issues/{}", rules.base, issue.id),
        }));
        scope.fired(c, &targets, &fired, at)?;
    }
    Ok(())
}

/// The draft and live rules of `project` and `kind` at `at`, by id: one
/// read through `rules_project`. The caller has checked that the project
/// is not being removed. A rule whose stored text Davy cannot read is
/// left out with a warning, so it never costs the event.
fn candidates(c: &Connection, project: i64, kind: Kind, at: Timestamp) -> Result<Vec<Candidate>> {
    let rows: Vec<(i64, String, [String; 4], u32)> = c
        .prepare_cached(CANDIDATES)?
        .query_map(params![project, kind.as_str(), at], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                [r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?],
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut candidates = Vec::with_capacity(rows.len());
    for (id, slug, [name, state, condition, severity], max_per_hour) in rows {
        match read(kind, &condition, &state, &severity) {
            Ok((filter, state, severity)) => candidates.push(Candidate {
                id,
                slug,
                name,
                state,
                filter,
                severity,
                max_per_hour,
            }),
            Err(why) => crate::self_report::warn(
                "rules",
                format!("rule {id} is not evaluated, as Davy cannot read what is stored: {why}"),
            ),
        }
    }
    Ok(candidates)
}

/// The filter, state and severity of a rule of `kind` as stored.
fn read(
    kind: Kind,
    condition: &str,
    state: &str,
    severity: &str,
) -> Result<(EventFilter, State, Severity), String> {
    let params: Params = serde_json::from_str(condition).map_err(|e| e.to_string())?;
    let (Condition::IssueNew(filter) | Condition::IssueRegressed(filter)) =
        Condition::parse(kind.as_str(), params)?
    else {
        return Err(format!("it is no rule of {}", kind.as_str()));
    };
    Ok((filter, State::parse(state)?, Severity::parse(severity)?))
}

/// The rules [`candidates`] reads: of the project and kind, not paused,
/// and not a draft past its expiry.
pub(crate) const CANDIDATES: &str =
    "SELECT r.id, p.slug, r.name, r.state, r.condition, r.severity, r.max_per_hour
     FROM rules r JOIN projects p ON p.id=r.project_id
     WHERE r.project_id=?1 AND r.kind=?2 AND r.state IN ('draft', 'live')
     AND (r.expires_at IS NULL OR r.expires_at>?3) ORDER BY r.id";

/// Whether `e` is an event `filter` takes: of its level or above, and of
/// its environment byte for byte.
fn matches(filter: &EventFilter, e: &ErrorEvent) -> bool {
    let level = filter.level.is_none_or(|l| rank(e.level) >= rank(l));
    let environment = filter
        .environment
        .as_ref()
        .is_none_or(|want| e.environment.as_ref() == Some(want));
    level && environment
}

/// Debug lowest, fatal highest.
fn rank(level: Level) -> u8 {
    match level {
        Level::Debug => 0,
        Level::Info => 1,
        Level::Warning => 2,
        Level::Error => 3,
        Level::Fatal => 4,
    }
}

/// Whether rule `id` sent `per_hour` firings in the hour before `at`, so
/// its next one is held by the cap.
pub fn capped(c: &Connection, id: i64, per_hour: u32, at: Timestamp) -> Result<bool> {
    Ok(cap_read(c, id, per_hour, at)?.0)
}

/// [`capped`], with the number of firings it read to know. It walks the
/// rule's firings newest first through `rule_firings_rule` and stops at
/// the `per_hour`-th sent one or at the first opened an hour before `at`,
/// so drafts and suppressed firings older than the hour are never read.
fn cap_read(c: &Connection, id: i64, per_hour: u32, at: Timestamp) -> Result<(bool, u32)> {
    let (sent, read) = sent_read(c, id, per_hour, at)?;
    Ok((sent >= per_hour, read))
}

/// The firings rule `id` sent in the hour before `at`, read as [`capped`]
/// reads them, so `per_hour` at most.
pub fn sent_in_hour(c: &Connection, id: i64, per_hour: u32, at: Timestamp) -> Result<u32> {
    Ok(sent_read(c, id, per_hour, at)?.0)
}

/// [`sent_in_hour`], with the number of firings it read to know.
fn sent_read(c: &Connection, id: i64, per_hour: u32, at: Timestamp) -> Result<(u32, u32)> {
    let mut q = c.prepare_cached(CAPPED)?;
    let mut rows = q.query([id])?;
    let (mut sent, mut read) = (0_u32, 0_u32);
    while let Some(row) = rows.next()? {
        read = read.saturating_add(1);
        if row.get::<_, Timestamp>(0)? <= at - HOUR_MS {
            break;
        }
        if row.get_ref(1)?.as_str()? == Outcome::Sent.as_str() {
            sent = sent.saturating_add(1);
            if sent >= per_hour {
                break;
            }
        }
    }
    Ok((sent, read))
}

/// The firings of rule `?1`, newest first.
pub(crate) const CAPPED: &str =
    "SELECT opened_at, outcome FROM rule_firings WHERE rule_id=?1 ORDER BY id DESC";

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
