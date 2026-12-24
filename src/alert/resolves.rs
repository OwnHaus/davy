//! The resolves Davy owes PagerDuty when what opened an incident there goes
//! without closing it: a monitor removed or moved to another project while
//! down, a project removed while its monitors are down or its rules have
//! firings open, and an issue deleted while a rule's firing about it is
//! open. Pausing or removing a rule is [`super::pagerduty::closing`]. Each
//! gives how many resolves a full outbox dropped, see [`dropped`]. See
//! "PagerDuty" in docs/design.md.

use super::{Incident, Kind, Notice, pagerduty, store};
use crate::event::Timestamp;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Serialize;
use std::collections::BTreeMap;

/// The open incident of monitor ?1 its channels were told of, one no
/// maintenance window holds, through `incidents_monitor`.
pub(crate) const TOLD: &str = "SELECT i.id,i.reason,i.started_at,m.name FROM incidents i
     JOIN monitors m ON m.id=i.monitor_id
     WHERE i.monitor_id=?1 AND i.resolved_at IS NULL AND i.held_until IS NULL";
/// The confirmed PagerDuty channels of project ?1, and of all projects
/// with ?2, each with its key, through `channels_project`.
pub(crate) const CHANNELS: &str = "SELECT id,secret FROM channels
     WHERE (project_id=?1 OR (?2 AND project_id IS NULL))
     AND kind='pagerduty' AND confirmed_at IS NOT NULL ORDER BY id";
/// The open incidents of the monitors of project ?1 their channels were
/// told of, through `monitors_project` and `incidents_monitor`.
pub(crate) const TOLD_OF_PROJECT: &str = "SELECT i.id,i.reason,i.started_at,m.id,m.name
     FROM monitors m JOIN incidents i ON i.monitor_id=m.id
     WHERE m.project_id=?1 AND i.resolved_at IS NULL AND i.held_until IS NULL ORDER BY i.id";
/// The rules of project ?1, through `rules_project`.
pub(crate) const RULES: &str = "SELECT id FROM rules WHERE project_id=?1 ORDER BY id";
/// Gives the resolves about project ?1 that wait to go out on a confirmed
/// PagerDuty channel of it or of all projects to no project, so its
/// removal does not delete them, through `notifications_project`: those of
/// rules and monitors, and that of a `davy channel test`, whose trigger
/// may have gone out. An unconfirmed channel sends nothing, so a row kept
/// there would hold the channel for good, see `crate::removal::sweep`.
pub(crate) const KEEP: &str = "UPDATE notifications SET project_id=NULL
     WHERE project_id=?1 AND sent_at IS NULL AND failed_at IS NULL
     AND (type IN ('rule.resolved','monitor.up')
       OR (type='test' AND json_extract(payload,'$.event_action')='resolve'))
     AND channel_id IN (SELECT id FROM channels WHERE (project_id IS NULL OR project_id=?1)
       AND kind='pagerduty' AND confirmed_at IS NOT NULL)";
/// The notices that wait to go out on the PagerDuty channels of project ?1,
/// each with its channel, tries and next try, through `channels_project`.
/// Once the project is being removed they are the resolves its removal
/// kept, see [`KEEP`].
pub(crate) const WAITING: &str = "SELECT n.channel_id,n.attempts,n.next_at FROM channels ch
     JOIN notifications n ON n.channel_id=ch.id AND n.sent_at IS NULL AND n.failed_at IS NULL
     WHERE ch.project_id=?1 AND ch.kind='pagerduty'";
/// What one try may take on top of its wait: the send, 10 s at most, the
/// notifier's poll and the writer's queue, with room.
const TRY_MS: i64 = 60_000;
/// The open firings about issue ?1 that were sent, each with its rule and
/// the rule's project, of a project not being removed, through
/// `rule_firings_issue`.
pub(crate) const OPEN_OF_ISSUE: &str =
    "SELECT f.id,f.rule_id,r.project_id,p.slug FROM rule_firings f
     JOIN rules r ON r.id=f.rule_id JOIN projects p ON p.id=r.project_id
     WHERE f.issue_id=?1 AND f.closed_at IS NULL AND f.outcome='sent'
     AND NOT EXISTS(SELECT 1 FROM removed_projects d WHERE d.id=r.project_id) ORDER BY f.id";

/// The resolves that wait on the PagerDuty channels of a project being
/// removed, which keep those channels, and the time by which each was
/// sent or failed for good at the latest, see [`waiting`].
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Waiting {
    pub count: usize,
    /// RFC 3339.
    pub by: String,
}

/// The resolves that wait on the PagerDuty channels of `project`, or
/// `None` when none does, with the latest time the last of them is sent
/// or failed for good, counted from `now`: a channel sends its rows one
/// after another, each fails for good after the tries of
/// [`super::retry_after`], and PagerDuty can make each wait last up to an
/// hour, [`super::attempt::MAX_WAIT`]. A stopped server sends none, so
/// the time holds for one that runs.
pub fn waiting(c: &Connection, project: i64, now: Timestamp) -> Result<Option<Waiting>> {
    let rows: Vec<(i64, i64, Timestamp)> = c
        .prepare_cached(WAITING)?
        .query_map([project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut channels: BTreeMap<i64, (Timestamp, i64)> = BTreeMap::new();
    for &(channel, attempts, next_at) in &rows {
        let (start, worst) = channels.entry(channel).or_insert((now, 0));
        *start = (*start).max(next_at);
        *worst = worst.saturating_add(longest(attempts));
    }
    Ok(channels
        .values()
        .map(|(start, worst)| start.saturating_add(*worst))
        .max()
        .map(|by| Waiting {
            count: rows.len(),
            by: crate::time::rfc3339_ms(by),
        }))
}

/// The longest a row tried `attempts` times may still take until it is
/// sent or failed for good, in ms.
fn longest(attempts: i64) -> i64 {
    let done = u32::try_from(attempts).unwrap_or(0);
    let waits = (done.saturating_add(1)..=u32::MAX)
        .take_while(|&failures| super::retry_after(failures).is_some())
        .count();
    let wait = i64::try_from(super::attempt::MAX_WAIT.as_millis()).unwrap_or(i64::MAX);
    let waits = i64::try_from(waits).unwrap_or(i64::MAX);
    waits
        .saturating_mul(wait)
        .saturating_add(waits.saturating_add(1).saturating_mul(TRY_MS))
}

/// The line a command prints when `n` resolves were dropped, or nothing
/// when none was.
#[must_use]
pub fn dropped(n: usize) -> Option<String> {
    (n > 0).then(|| {
        let (resolves, were) = if n == 1 {
            ("resolve", "was")
        } else {
            ("resolves", "were")
        };
        format!(
            "{n} PagerDuty {resolves} {were} dropped, as the channel's outbox is full: \
             resolve those incidents in PagerDuty by hand"
        )
    })
}

/// The open incident of `monitor` that was told, if any.
fn told(c: &Connection, monitor: i64) -> Result<Option<Incident>> {
    Ok(c.prepare_cached(TOLD)?
        .query_row([monitor], |r| {
            Ok(Incident {
                id: r.get(0)?,
                monitor,
                name: r.get(3)?,
                reason: r.get(1)?,
                started_at: r.get(2)?,
                released: None,
            })
        })
        .optional()?)
}

/// The confirmed PagerDuty channels of `project`, with those of all
/// projects when `all_projects`, each with its key.
fn channels(c: &Connection, project: i64, all_projects: bool) -> Result<Vec<(i64, String)>> {
    Ok(c.prepare_cached(CHANNELS)?
        .query_map(params![project, all_projects], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Queues `notice` at `at` for each of `channels`, about `about`, and
/// gives how many a full outbox dropped. A notice PagerDuty never takes,
/// that of a monitor made by check-ins, opened nothing there, so it is
/// neither queued nor counted.
fn queue(
    c: &Connection,
    channels: &[i64],
    about: Option<(i64, &str)>,
    notice: &Notice,
    at: Timestamp,
) -> Result<usize> {
    if !store::takes(c, Kind::PagerDuty, notice)? {
        return Ok(0);
    }
    let mut lost = 0;
    for &channel in channels {
        if !store::queue(c, channel, Kind::PagerDuty, about, notice, at)? {
            lost += 1;
        }
    }
    Ok(lost)
}

fn slug(c: &Connection, project: i64) -> Result<String> {
    Ok(
        c.query_row("SELECT slug FROM projects WHERE id=?1", [project], |r| {
            r.get(0)
        })?,
    )
}

/// Queues at `at`, before monitor `monitor` of `project` is deleted, the
/// resolve of its open incident for the PagerDuty channels of its project
/// and of all projects, as the `monitor.up` that would close it never
/// comes. A project being removed resolves its monitors' incidents at
/// once, see [`project_removed`].
pub fn monitor_removed(c: &Connection, monitor: i64, project: i64, at: Timestamp) -> Result<usize> {
    if !crate::removal::accepts(c, project)? {
        return Ok(0);
    }
    let Some(incident) = told(c, monitor)? else {
        return Ok(0);
    };
    let ids: Vec<i64> = channels(c, project, true)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let slug = slug(c, project)?;
    queue(
        c,
        &ids,
        Some((project, &slug)),
        &Notice::MonitorUp(incident),
        at,
    )
}

/// Queues at `at` the resolve of the open incident of `monitor`, which
/// moves from project `old` to `new`, for the PagerDuty channels of `old`
/// alone, which hear nothing of it from now. A channel whose key one of
/// `new` or of all projects has too is left out: its resolve would close
/// the incident they still tell, as PagerDuty knows it by the key.
pub fn monitor_moved(
    c: &Connection,
    monitor: i64,
    old: i64,
    new: i64,
    at: Timestamp,
) -> Result<usize> {
    if !crate::removal::accepts(c, old)? {
        return Ok(0);
    }
    let Some(incident) = told(c, monitor)? else {
        return Ok(0);
    };
    let kept: Vec<String> = channels(c, new, true)?
        .into_iter()
        .map(|(_, key)| key)
        .collect();
    let ids: Vec<i64> = channels(c, old, false)?
        .into_iter()
        .filter(|(_, key)| !kept.contains(key))
        .map(|(id, _)| id)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let slug = slug(c, old)?;
    queue(
        c,
        &ids,
        Some((old, &slug)),
        &Notice::MonitorUp(incident),
        at,
    )
}

/// Gives the resolves that wait on the PagerDuty channels of project
/// `project`, or of all projects, about it to no project, as it is
/// removed and before its waiting notices are deleted: they still go out,
/// see [`project_removed`].
pub fn keep(c: &Connection, project: i64) -> Result<()> {
    c.prepare_cached(KEEP)?.execute([project])?;
    Ok(())
}

/// Queues at `at`, as project `project` is removed and after its waiting
/// notices were deleted, the resolve of each incident its monitors have
/// open and each firing its rules have open, for the PagerDuty channels of
/// the project and of all projects that were told. The resolves are about
/// no project, so the removal keeps them, and the project's own channels
/// stay until they have sent them or the sends failed for good, see
/// `crate::removal::sweep`. They are rows of the outbox, so a restart
/// sends them as it sends any other.
pub fn project_removed(c: &Connection, project: i64, at: Timestamp) -> Result<usize> {
    let told: Vec<i64> = channels(c, project, true)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    if told.is_empty() {
        return Ok(0);
    }
    let mut lost = 0;
    let incidents: Vec<Incident> = c
        .prepare_cached(TOLD_OF_PROJECT)?
        .query_map([project], |r| {
            Ok(Incident {
                id: r.get(0)?,
                monitor: r.get(3)?,
                name: r.get(4)?,
                reason: r.get(1)?,
                started_at: r.get(2)?,
                released: None,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    for incident in incidents {
        lost += queue(c, &told, None, &Notice::MonitorUp(incident), at)?;
    }
    let rules: Vec<i64> = c
        .prepare_cached(RULES)?
        .query_map([project], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for rule in rules {
        let targets = pagerduty::targets(c, rule)?;
        if targets.is_empty() {
            continue;
        }
        for firing in pagerduty::open_sent(c, rule)? {
            lost += queue(c, &targets, None, &Notice::RuleClosed { firing }, at)?;
        }
    }
    Ok(lost)
}

/// Queues at `at`, before issue `issue` is deleted with its firings, the
/// resolve of each firing about it that is open and was sent, for each
/// PagerDuty target of its rule: the evaluator closes a firing whose issue
/// went, but not one deleted with its issue. A project being removed
/// resolved its firings as it was removed, see [`project_removed`].
pub fn issue_gone(c: &Connection, issue: i64, at: Timestamp) -> Result<usize> {
    let firings: Vec<(i64, i64, i64, String)> = c
        .prepare_cached(OPEN_OF_ISSUE)?
        .query_map([issue], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut lost = 0;
    for (firing, rule, project, slug) in firings {
        let targets = pagerduty::targets(c, rule)?;
        let notice = Notice::RuleClosed { firing };
        lost += queue(c, &targets, Some((project, &slug)), &notice, at)?;
    }
    Ok(lost)
}
