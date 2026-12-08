//! The published notices of a page as the public reads them: the ones a
//! page shows, the newest updates of the feed, and the effects that color
//! components and their days. Every query names `published_at`, so a
//! draft never reaches the view.

use crate::status::{DAY_MS, Day, Effect, Impact, Kind, MAX_UPDATES, NoticeState};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};

/// Notices a page shows.
pub const SHOWN: i64 = 10;
/// Updates a shown notice carries, the newest.
pub const UPDATES: i64 = 10;
/// Updates the feed holds, the newest.
pub const FEED: i64 = 20;
/// How long a closed notice stays on the page.
const RECENT_MS: i64 = 14 * DAY_MS;
/// Published notices read for the effects they declare.
const DECLARED: i64 = 500;

/// A published notice as a page shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub id: i64,
    pub kind: Kind,
    pub title: String,
    pub impact: Impact,
    /// An incident's newest published state, a maintenance's state by the
    /// clock.
    pub state: NoticeState,
    pub starts_at: i64,
    /// An incident's end while it is resolved, a maintenance's planned or
    /// early end.
    pub ends_at: Option<i64>,
    /// Component id and effect, by id.
    pub components: Vec<(i64, Effect)>,
    /// The newest [`UPDATES`] published updates, newest first.
    pub updates: Vec<Said>,
    /// All published updates of the notice.
    pub updates_total: i64,
}

/// A published update as the public reads it. Its author is not here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub id: i64,
    pub state: NoticeState,
    pub body: String,
    pub at: i64,
}

/// One entry of a page's feed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedEntry {
    pub notice: i64,
    pub title: String,
    pub said: Said,
}

impl FeedEntry {
    /// The publish time of the entry's update.
    #[must_use]
    pub fn at(&self) -> i64 {
        self.said.at
    }
}

/// An effect a published notice declares of a component, from `from` to
/// `until`, `None` while an incident is open.
pub(super) struct Declared {
    pub component: i64,
    pub effect: Effect,
    pub from: i64,
    pub until: Option<i64>,
}

fn said(r: &Row<'_>, first: usize) -> rusqlite::Result<Said> {
    let state: String = r.get(first + 1)?;
    Ok(Said {
        id: r.get(first)?,
        state: NoticeState::parse(&state).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                first + 1,
                rusqlite::types::Type::Text,
                format!("not a stored state: {state}").into(),
            )
        })?,
        body: r.get(first + 2)?,
        at: r.get(first + 3)?,
    })
}

/// The effects the newest [`DECLARED`] published notices of page `page`
/// that touch the time from `first` to `now` declare.
pub(super) fn declared(c: &Connection, page: i64, first: Day, now: i64) -> Result<Vec<Declared>> {
    let mut q = c.prepare(
        "SELECT x.component_id, x.effect, n.starts_at, n.ends_at FROM (SELECT id, starts_at, ends_at
         FROM status_notices WHERE page_id=?1 AND published_at IS NOT NULL AND starts_at<=?3
         AND (ends_at IS NULL OR ends_at>?2) ORDER BY published_at DESC, id DESC LIMIT ?4) n
         JOIN status_notice_components x ON x.notice_id=n.id",
    )?;
    let rows = q.query_map(params![page, first.start(), now, DECLARED], |r| {
        Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (component, effect, from, until) = row?;
        let effect = Effect::parse(&effect).with_context(|| format!("effect {effect}"))?;
        out.push(Declared {
            component,
            effect,
            from,
            until,
        });
    }
    Ok(out)
}

/// The notices page `page` shows at `now`: at most [`SHOWN`]. Open
/// incidents come first, newest first, then running and scheduled
/// maintenance, the next first, then the notices closed in the last 14
/// days, newest first. So no number of windows planned ahead hides an
/// incident, and the window cut is the one furthest away.
pub(super) fn shown(c: &Connection, page: i64, now: i64) -> Result<Vec<Notice>> {
    let mut q = c.prepare(
        "SELECT id, kind, title, impact, starts_at, ends_at FROM status_notices
         WHERE page_id=?1 AND published_at IS NOT NULL AND (ends_at IS NULL OR ends_at>=?3)
         ORDER BY CASE WHEN ends_at IS NOT NULL AND ends_at<=?2 THEN 2
         WHEN kind='incident' THEN 0 ELSE 1 END,
         CASE WHEN kind='maintenance' AND (ends_at IS NULL OR ends_at>?2) THEN starts_at END,
         starts_at DESC, id DESC LIMIT ?4",
    )?;
    let heads: Vec<Head> = q
        .query_map(params![page, now, now - RECENT_MS, SHOWN], head)?
        .collect::<rusqlite::Result<_>>()?;
    heads
        .into_iter()
        .map(|h| notice(c, h, now, UPDATES))
        .collect()
}

/// A notice's row: id, kind, title, impact, start and end.
type Head = (i64, String, String, String, i64, Option<i64>);

fn head(r: &Row<'_>) -> rusqlite::Result<Head> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

/// The published notice `id` of page `page` at `now`, with its newest
/// [`MAX_UPDATES`] published updates, or `None` when the page has no
/// such published notice.
pub(super) fn one(c: &Connection, page: i64, id: i64, now: i64) -> Result<Option<Notice>> {
    let row: Option<Head> = c
        .query_row(
            "SELECT id, kind, title, impact, starts_at, ends_at FROM status_notices
             WHERE id=?1 AND page_id=?2 AND published_at IS NOT NULL",
            params![id, page],
            head,
        )
        .optional()?;
    row.map(|h| notice(c, h, now, MAX_UPDATES)).transpose()
}

/// The notice of row `head` at `now`, with its newest `keep` updates.
fn notice(c: &Connection, head: Head, now: i64, keep: i64) -> Result<Notice> {
    let (id, kind, title, impact, starts_at, ends_at) = head;
    let kind = Kind::parse(&kind).with_context(|| format!("kind {kind}"))?;
    let (updates, updates_total) = updates(c, id, keep)?;
    let state = match kind {
        Kind::Incident => updates
            .first()
            .map_or(NoticeState::Investigating, |u| u.state),
        Kind::Maintenance if ends_at.is_some_and(|end| end <= now) => NoticeState::Completed,
        Kind::Maintenance if starts_at <= now => NoticeState::InProgress,
        Kind::Maintenance => NoticeState::Scheduled,
    };
    Ok(Notice {
        id,
        kind,
        title,
        impact: Impact::parse(&impact).with_context(|| format!("impact {impact}"))?,
        state,
        starts_at,
        ends_at,
        components: components(c, id)?,
        updates,
        updates_total,
    })
}

/// The newest `keep` published updates of notice `notice`, newest first,
/// and how many it has.
fn updates(c: &Connection, notice: i64, keep: i64) -> Result<(Vec<Said>, i64)> {
    let newest = c
        .prepare(
            "SELECT id, state, body, published_at FROM status_updates
             WHERE notice_id=?1 AND published_at IS NOT NULL
             ORDER BY published_at DESC, id DESC LIMIT ?2",
        )?
        .query_map(params![notice, keep], |r| said(r, 0))?
        .collect::<rusqlite::Result<_>>()?;
    let total = c.query_row(
        "SELECT count(*) FROM status_updates WHERE notice_id=?1 AND published_at IS NOT NULL",
        [notice],
        |r| r.get(0),
    )?;
    Ok((newest, total))
}

/// The components notice `notice` names, with their effects, by id.
fn components(c: &Connection, notice: i64) -> Result<Vec<(i64, Effect)>> {
    let mut q = c.prepare(
        "SELECT component_id, effect FROM status_notice_components
         WHERE notice_id=?1 ORDER BY component_id",
    )?;
    let rows = q.query_map([notice], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, effect) = row?;
        out.push((
            id,
            Effect::parse(&effect).with_context(|| format!("effect {effect}"))?,
        ));
    }
    Ok(out)
}

/// The newest [`FEED`] published updates of page `page`, newest first.
pub(super) fn feed(c: &Connection, page: i64) -> Result<Vec<FeedEntry>> {
    let mut q = c.prepare(
        "SELECT n.id, n.title, u.id, u.state, u.body, u.published_at
         FROM status_updates u JOIN status_notices n ON n.id=u.notice_id
         WHERE n.page_id=?1 AND u.published_at IS NOT NULL
         ORDER BY u.published_at DESC, u.id DESC LIMIT ?2",
    )?;
    let rows = q.query_map(params![page, FEED], |r| {
        Ok(FeedEntry {
            notice: r.get(0)?,
            title: r.get(1)?,
            said: said(r, 2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
