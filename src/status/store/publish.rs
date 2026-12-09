//! Publishing a draft: the digest of what was read, the stale check, the
//! limit of notices, the change the update carries, and the days of
//! history a moved maintenance marks to roll again.

use super::{
    Preview, Refused, changed,
    draft::{check_started, room_for_update, set_effects},
    guarded, preview,
    read::{self, Head},
};
use crate::{
    ledger::Who,
    status::{Author, Day, Kind, MAX_BACK_MS, MAX_NOTICES, NoticeState},
};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension, params};

/// Publishes draft `draft` by `who` at `now`, when `digest` is the digest
/// of its preview, and returns that preview. `force` publishes a stale
/// draft, and only the CLI has it. The access layer decides which tokens
/// may publish; the admin token never may, and a token never publishes a
/// person's draft, as it may not discard one either.
pub fn publish(
    c: &Connection,
    who: &Who,
    now: i64,
    draft: i64,
    digest: &str,
    force: bool,
) -> Result<Refused<Preview>> {
    let author = Author::from(who);
    guarded(c, |c| {
        if author == Author::Admin {
            return Ok(Err(
                "the admin token cannot publish, a person publishes with davy status publish"
                    .to_owned(),
            ));
        }
        let Some(p) = preview(c, draft)? else {
            return Ok(Err(format!("no draft {draft}")));
        };
        if !author.is_person() && p.author.is_person() {
            return Ok(Err(format!(
                "draft {draft} is a person's, and a token publishes only drafts by tokens; \
                 a person publishes it with davy status publish"
            )));
        }
        if p.digest != digest {
            return Ok(Err("the draft changed, read it again".to_owned()));
        }
        if let Some(newer) = p.newer
            && !(force && author == Author::Cli)
        {
            return Ok(Err(format!(
                "update {newer} of notice {} was published after draft {draft}, so read it \
                 first; davy status publish --force publishes the draft anyway",
                p.notice
            )));
        }
        let n = read::head(c, p.notice)?.context("the draft's notice")?;
        // The later of the clock and just past the notice's newest
        // publish, so a clock that steps back cannot reorder its updates
        // and the update published last is the newest.
        let newest: Option<i64> = c.query_row(
            "SELECT max(published_at) FROM status_updates WHERE notice_id=?1",
            [p.notice],
            |r| r.get(0),
        )?;
        let at = newest.map_or(now, |t| t.saturating_add(1).max(now));
        let first = n.published_at.is_none();
        if !first && let Err(why) = room_for_update(c, p.notice)? {
            return Ok(Err(why));
        }
        let before = match (n.kind, first) {
            (Kind::Maintenance, false) => Some(notice_components(c, p.notice)?),
            _ => None,
        };
        if let Err(why) = check_times(&p, &n, before.as_deref(), &author, at) {
            return Ok(Err(why));
        }
        if first && let Err(why) = make_room(c, n.page, &author, at)? {
            return Ok(Err(why));
        }
        apply(c, &p, &n, at, first)?;
        if n.kind == Kind::Maintenance {
            mark_moved(c, p.notice, &n, before, at)?;
        }
        changed(c, n.page, at)?;
        Ok(Ok(p))
    })
}

/// The times a publish at `at` judges: a person's start of an incident,
/// and a maintenance window that starts before the publish, which takes
/// measured down time out of the uptime and so needs a person, no earlier
/// than 29 days back. `before` holds the components of a published
/// maintenance. Its update passes when it keeps the start, the end and
/// the components; `completed` passes too, as it only shortens the window.
fn check_times(
    p: &Preview,
    n: &Head,
    before: Option<&[i64]>,
    author: &Author,
    at: i64,
) -> Refused<()> {
    if let (None, Some(started)) = (n.published_at, p.started) {
        check_started(author, started, at)?;
    }
    let Some((from, until)) = p.window else {
        return Ok(());
    };
    let changed = before.is_none_or(|before| {
        let mut now: Vec<i64> = p.components.iter().map(|(id, _, _)| *id).collect();
        let mut was = before.to_vec();
        now.sort_unstable();
        was.sort_unstable();
        (from, Some(until)) != (n.starts_at, n.ends_at) || now != was
    });
    if !changed || from >= at {
        return Ok(());
    }
    if !author.is_person() {
        return Err(
            "a maintenance window that starts before its publish needs a person to publish it"
                .to_owned(),
        );
    }
    if from < at - MAX_BACK_MS {
        return Err("a maintenance window starts at most 29 days back".to_owned());
    }
    Ok(())
}

/// Makes room for one more published notice on page `page`. A person's
/// publish at the limit deletes the oldest closed notice with its
/// updates; an agent's is refused, so an agent cannot push out a page's
/// history.
fn make_room(c: &Connection, page: i64, author: &Author, at: i64) -> Result<Refused<()>> {
    let published: i64 = c.query_row(
        "SELECT count(*) FROM status_notices WHERE page_id=?1 AND published_at IS NOT NULL",
        [page],
        |r| r.get(0),
    )?;
    if published < MAX_NOTICES {
        return Ok(Ok(()));
    }
    if !author.is_person() {
        return Ok(Err(
            "the page holds 1,000 notices, ask a person to publish".to_owned()
        ));
    }
    let oldest: Option<(i64, String, i64, i64)> = c
        .query_row(
            "SELECT id, kind, starts_at, ends_at FROM status_notices
             WHERE page_id=?1 AND published_at IS NOT NULL AND ends_at<=?2
             ORDER BY published_at, id LIMIT 1",
            params![page, at],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((id, kind, from, until)) = oldest else {
        return Ok(Err(
            "the page holds 1,000 notices and none is closed, so resolve one first".to_owned(),
        ));
    };
    if kind == Kind::Maintenance.as_str() {
        let components = notice_components(c, id)?;
        mark(c, &components, (from, until))?;
    }
    c.execute("DELETE FROM status_notices WHERE id=?1", [id])?;
    Ok(Ok(()))
}

/// Publishes the update of `p` at `at` and applies its change: impact,
/// components and window. An incident is open until an update says
/// `resolved`; a `completed` maintenance ends at the publish, inside its
/// window.
fn apply(c: &Connection, p: &Preview, n: &Head, at: i64, first: bool) -> Result<()> {
    c.execute(
        "UPDATE status_updates SET published_at=?2 WHERE id=?1",
        params![p.draft, at],
    )?;
    let effects: Vec<_> = p.components.iter().map(|(id, _, e)| (*id, *e)).collect();
    set_effects(
        c,
        "status_notice_components",
        "notice_id",
        p.notice,
        &effects,
    )?;
    let (starts_at, ends_at) = if let (Kind::Maintenance, Some((from, until))) = (n.kind, p.window)
    {
        let end = if p.state == NoticeState::Completed {
            from.max(until.min(at))
        } else {
            until
        };
        (from, Some(end))
    } else {
        let from = if first {
            p.started.unwrap_or(at)
        } else {
            n.starts_at
        };
        (from, (p.state == NoticeState::Resolved).then_some(at))
    };
    c.execute(
        "UPDATE status_notices SET impact=?2, starts_at=?3, ends_at=?4,
         published_at=coalesce(published_at,?5) WHERE id=?1",
        params![p.notice, p.impact.as_str(), starts_at, ends_at, at],
    )?;
    Ok(())
}

/// Marks the days a published maintenance changed to roll again: every
/// day of the old and the new window, for the old and the new components,
/// when the window or the components moved. `before` holds the components
/// before the publish, `None` for a first publish, which marks its days
/// when its window began before the publish.
fn mark_moved(
    c: &Connection,
    notice: i64,
    old: &Head,
    before: Option<Vec<i64>>,
    at: i64,
) -> Result<()> {
    let window = |h: &Head| (h.starts_at, h.ends_at.unwrap_or(h.starts_at));
    let new = read::head(c, notice)?.context("the published notice")?;
    let mut components = notice_components(c, notice)?;
    let Some(mut before) = before else {
        if new.starts_at < at {
            mark(c, &components, window(&new))?;
        }
        return Ok(());
    };
    before.sort_unstable();
    components.sort_unstable();
    if window(old) == window(&new) && before == components {
        return Ok(());
    }
    components.extend(before);
    components.sort_unstable();
    components.dedup();
    mark(c, &components, window(old))?;
    mark(c, &components, window(&new))
}

/// The components notice `id` names now.
fn notice_components(c: &Connection, id: i64) -> Result<Vec<i64>> {
    let mut q =
        c.prepare("SELECT component_id FROM status_notice_components WHERE notice_id=?1")?;
    let rows = q.query_map([id], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Marks each day of `window` that has a row already, for the monitor of
/// each of `components`, to roll again. A day without a row is rolled
/// when it closes, with the windows of that time.
fn mark(c: &Connection, components: &[i64], window: (i64, i64)) -> Result<()> {
    let (from, until) = window;
    let first = Day::of(from).0;
    let last = Day::of((until - 1).max(from)).0;
    let mut q = c.prepare(
        "INSERT OR IGNORE INTO status_reroll(monitor_id,day)
         SELECT d.monitor_id, d.day FROM status_daily d
         JOIN status_components sc ON sc.monitor_id=d.monitor_id
         WHERE sc.id=?1 AND d.day BETWEEN ?2 AND ?3",
    )?;
    for component in components {
        q.execute(params![component, first, last])?;
    }
    Ok(())
}
