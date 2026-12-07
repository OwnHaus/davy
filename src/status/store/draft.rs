//! Drafts: a new notice with its first update, an update of a published
//! notice, and discarding either. A draft is never public.

use super::{Preview, Refused, bump, guarded, page_id, preview, read};
use crate::{
    ledger::Who,
    status::{
        Author, Change, Effect, Impact, Kind, MAX_BACK_MS, MAX_BODY, MAX_DRAFTS, MAX_TITLE,
        MAX_UPDATES, NoticeState, Slug, Text, check_components, check_state, check_window,
    },
};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, params};

/// A new notice with its first update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewNotice {
    pub page: Slug,
    pub kind: Kind,
    pub title: Text<MAX_TITLE>,
    pub impact: Impact,
    pub components: Vec<(i64, Effect)>,
    pub state: NoticeState,
    pub body: Text<MAX_BODY>,
    /// A maintenance's planned window, start and end in Unix ms.
    pub window: Option<(i64, i64)>,
    /// An incident's start before its publish, which only a person gives.
    pub started: Option<i64>,
}

/// An update of a published notice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewUpdate {
    pub notice: i64,
    pub state: NoticeState,
    pub body: Text<MAX_BODY>,
    pub change: Change,
}

/// Drafts notice `n` by `who` and returns the preview of its first update.
pub fn draft_notice(
    c: &Connection,
    who: &Who,
    now: i64,
    n: &NewNotice,
) -> Result<Refused<Preview>> {
    let author = Author::from(who);
    guarded(c, |c| {
        let page = match page_id(c, &n.page)? {
            Ok(page) => page,
            Err(why) => return Ok(Err(why)),
        };
        let checked =
            check_notice(n, &author, now).and_then(|()| check_components(n.kind, &n.components));
        if let Err(why) = checked {
            return Ok(Err(why));
        }
        if let Err(why) = on_page(c, page, &n.components)? {
            return Ok(Err(why));
        }
        if let Err(why) = room_for_draft(c, page, &author)? {
            return Ok(Err(why));
        }
        let (starts_at, ends_at) = match n.window {
            Some((from, until)) => (from, Some(until)),
            None => (n.started.unwrap_or(now), None),
        };
        c.execute(
            "INSERT INTO status_notices(page_id,kind,title,impact,starts_at,ends_at,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                page,
                n.kind.as_str(),
                n.title.as_str(),
                n.impact.as_str(),
                starts_at,
                ends_at,
                now
            ],
        )?;
        let notice = c.last_insert_rowid();
        set_effects(
            c,
            "status_notice_components",
            "notice_id",
            notice,
            &n.components,
        )?;
        // An incident's first update keeps the start a person gave, so the
        // first publish tells it from the placeholder above.
        let first = Draft {
            notice,
            state: n.state,
            body: &n.body,
            author: &author,
            change: &Change::default(),
            started: n.started,
        };
        let draft = insert_update(c, &first, now)?;
        bump(c, page)?;
        Ok(Ok(preview(c, draft)?.context("the draft just made")?))
    })
}

/// The rules of a new notice that need no table: its state, its window
/// or start, and who may date it back.
fn check_notice(n: &NewNotice, author: &Author, now: i64) -> Refused<()> {
    check_state(n.kind, n.state)?;
    match (n.kind, n.window, n.started) {
        (Kind::Incident, Some(_), _) => Err("only a maintenance has a window".to_owned()),
        (Kind::Incident, None, Some(at)) => check_started(author, at, now),
        (Kind::Incident, None, None) => Ok(()),
        (Kind::Maintenance, _, Some(_)) => {
            Err("a maintenance starts with its window, not a start of its own".to_owned())
        }
        (Kind::Maintenance, None, None) => Err("a maintenance needs a window".to_owned()),
        (Kind::Maintenance, Some((from, until)), None) => check_planned(from, until, now),
    }
}

/// A start a person gives an incident: not in the future and at most 29
/// days back. An agent cannot give one.
pub(super) fn check_started(author: &Author, at: i64, now: i64) -> Refused<()> {
    if !author.is_person() {
        return Err("only a person gives an incident's start".to_owned());
    }
    if at > now {
        return Err("an incident's start is not in the future".to_owned());
    }
    if at < now - MAX_BACK_MS {
        return Err("an incident's start is at most 29 days back".to_owned());
    }
    Ok(())
}

/// A maintenance window: it ends after it starts and starts at most 29
/// days back. Whether it may start before its publish is the publish's
/// to judge, as only it knows the time and who publishes.
fn check_planned(from: i64, until: i64, now: i64) -> Refused<()> {
    check_window(from, until)?;
    if from < now - MAX_BACK_MS {
        return Err("a maintenance window starts at most 29 days back".to_owned());
    }
    Ok(())
}

/// Errs unless each of `components` is on page `page`.
fn on_page(c: &Connection, page: i64, components: &[(i64, Effect)]) -> Result<Refused<()>> {
    let mut q =
        c.prepare("SELECT EXISTS(SELECT 1 FROM status_components WHERE id=?1 AND page_id=?2)")?;
    for (id, _) in components {
        if !q.query_row(params![id, page], |r| r.get::<_, bool>(0))? {
            return Ok(Err(format!("component {id} is not on this page")));
        }
    }
    Ok(Ok(()))
}

/// Errs when page `page` holds [`MAX_DRAFTS`] drafts of `author`'s kind.
/// People and tokens are counted apart, so an agent cannot fill the page
/// and block a person's draft.
fn room_for_draft(c: &Connection, page: i64, author: &Author) -> Result<Refused<()>> {
    let person = author.is_person();
    let drafts: i64 = c.query_row(
        "SELECT count(*) FROM status_updates u JOIN status_notices n ON n.id=u.notice_id
         WHERE n.page_id=?1 AND u.published_at IS NULL AND (u.author_kind IN ('person','cli'))=?2",
        params![page, person],
        |r| r.get(0),
    )?;
    if drafts < MAX_DRAFTS {
        return Ok(Ok(()));
    }
    let by = if person { "people" } else { "tokens" };
    Ok(Err(format!(
        "the page holds {MAX_DRAFTS} drafts by {by}, publish or discard one first"
    )))
}

/// Replaces the rows of `table` for `id` in `column` with `components`.
pub(super) fn set_effects(
    c: &Connection,
    table: &str,
    column: &str,
    id: i64,
    components: &[(i64, Effect)],
) -> Result<()> {
    c.execute(&format!("DELETE FROM {table} WHERE {column}=?1"), [id])?;
    let mut q = c.prepare(&format!(
        "INSERT INTO {table}({column},component_id,effect) VALUES(?1,?2,?3)"
    ))?;
    for (component, effect) in components {
        q.execute(params![id, component, effect.as_str()])?;
    }
    Ok(())
}

/// An update to store as a draft.
struct Draft<'a> {
    notice: i64,
    state: NoticeState,
    body: &'a Text<MAX_BODY>,
    author: &'a Author,
    change: &'a Change,
    /// The start a person gave a new incident, kept in the update's
    /// `starts_at` until the first publish.
    started: Option<i64>,
}

/// Stores draft `d` and returns its id.
fn insert_update(c: &Connection, d: &Draft<'_>, now: i64) -> Result<i64> {
    let (starts_at, ends_at) = match d.change.window {
        Some((from, until)) => (Some(from), Some(until)),
        None => (d.started, None),
    };
    c.execute(
        "INSERT INTO status_updates(notice_id,state,body,author_kind,author,impact,starts_at,ends_at,created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            d.notice,
            d.state.as_str(),
            d.body.as_str(),
            d.author.kind(),
            d.author.name(),
            d.change.impact.map(Impact::as_str),
            starts_at,
            ends_at,
            now
        ],
    )?;
    let id = c.last_insert_rowid();
    if let Some(components) = &d.change.components {
        set_effects(c, "status_update_components", "update_id", id, components)?;
    }
    Ok(id)
}

/// Drafts update `u` by `who` and returns its preview. Only a published
/// notice takes a new update: a draft notice has its one draft, which is
/// published or discarded first.
pub fn draft_update(
    c: &Connection,
    who: &Who,
    now: i64,
    u: &NewUpdate,
) -> Result<Refused<Preview>> {
    let author = Author::from(who);
    guarded(c, |c| {
        let Some(n) = read::head(c, u.notice)? else {
            return Ok(Err(format!("no notice {}", u.notice)));
        };
        if n.published_at.is_none() {
            return Ok(Err(format!(
                "notice {} is a draft, publish or discard its first update first",
                u.notice
            )));
        }
        if let Err(why) = check_update(n.kind, u, now) {
            return Ok(Err(why));
        }
        if let Some(components) = &u.change.components
            && let Err(why) = on_page(c, n.page, components)?
        {
            return Ok(Err(why));
        }
        if let Err(why) = room_for_update(c, u.notice)? {
            return Ok(Err(why));
        }
        if let Err(why) = room_for_draft(c, n.page, &author)? {
            return Ok(Err(why));
        }
        let update = Draft {
            notice: u.notice,
            state: u.state,
            body: &u.body,
            author: &author,
            change: &u.change,
            started: None,
        };
        let draft = insert_update(c, &update, now)?;
        bump(c, n.page)?;
        Ok(Ok(preview(c, draft)?.context("the draft just made")?))
    })
}

/// The rules of an update of a notice of `kind` that need no table.
fn check_update(kind: Kind, u: &NewUpdate, now: i64) -> Refused<()> {
    check_state(kind, u.state)?;
    if let Some(components) = &u.change.components {
        check_components(kind, components)?;
    }
    match (kind, u.change.window) {
        (Kind::Incident, Some(_)) => Err("only a maintenance has a window".to_owned()),
        (Kind::Maintenance, Some((from, until))) => check_planned(from, until, now),
        (_, None) => Ok(()),
    }
}

/// Discards draft `draft`. A person discards any draft, a token only the
/// drafts of tokens, so an agent cannot remove a person's draft. The
/// notice of an only draft goes with it.
pub fn discard(c: &Connection, who: &Who, draft: i64) -> Result<Refused<()>> {
    guarded(c, |c| {
        let Some(p) = preview(c, draft)? else {
            return Ok(Err(format!("no draft {draft}")));
        };
        if !Author::from(who).is_person() && p.author.is_person() {
            return Ok(Err(format!(
                "draft {draft} is a person's, and a token discards only drafts by tokens"
            )));
        }
        let page: i64 = c.query_row(
            "SELECT page_id FROM status_notices WHERE id=?1",
            [p.notice],
            |r| r.get(0),
        )?;
        c.execute("DELETE FROM status_updates WHERE id=?1", [draft])?;
        c.execute(
            "DELETE FROM status_notices WHERE id=?1 AND published_at IS NULL
             AND NOT EXISTS(SELECT 1 FROM status_updates WHERE notice_id=?1)",
            [p.notice],
        )?;
        bump(c, page)?;
        Ok(Ok(()))
    })
}

/// Refuses one more update of notice `notice` once it holds
/// [`MAX_UPDATES`] published ones. Drafts do not count, so a token's
/// drafts cannot block a person's update; they have limits of their own.
pub(super) fn room_for_update(c: &Connection, notice: i64) -> Result<Refused<()>> {
    let updates: i64 = c.query_row(
        "SELECT count(*) FROM status_updates WHERE notice_id=?1 AND published_at IS NOT NULL",
        [notice],
        |r| r.get(0),
    )?;
    Ok(if updates >= MAX_UPDATES {
        Err(format!("a notice holds at most {MAX_UPDATES} updates"))
    } else {
        Ok(())
    })
}
