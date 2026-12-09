//! Notices, updates and drafts as stored, and the preview of a draft with
//! its digest.

use crate::status::{
    Author, Change, Effect, Impact, Kind, MAX_BODY, MAX_TITLE, Notice, NoticeState, Text, Update,
};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};

/// A draft as publishing would leave its notice, with the digest of what
/// it shows. A publish carries the digest of the preview the person or
/// agent saw, and is refused when the draft's preview has a new one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub draft: i64,
    pub notice: i64,
    pub page: String,
    pub kind: Kind,
    pub title: String,
    pub impact: Impact,
    pub state: NoticeState,
    pub body: String,
    /// Component id, name and effect, by id.
    pub components: Vec<(i64, String, Effect)>,
    /// A maintenance's window, start and end in Unix milliseconds.
    pub window: Option<(i64, i64)>,
    /// The start a person gave an incident that is not published yet.
    pub started: Option<i64>,
    pub author: Author,
    pub created_at: i64,
    /// The newest published update of the notice, when it came after the
    /// draft. Publishing such a stale draft needs `--force`.
    pub newer: Option<i64>,
    /// Its notice is published, so publishing the draft adds an update to
    /// what readers see instead of a new notice.
    pub update: bool,
    /// 16 hex characters of the blake3 of what the preview shows.
    pub digest: String,
}

/// An update's own columns.
struct Stored {
    notice: i64,
    state: NoticeState,
    body: String,
    author: Author,
    impact: Option<Impact>,
    window: Option<(i64, i64)>,
    starts_at: Option<i64>,
    created_at: i64,
    published_at: Option<i64>,
}

const UPDATE: &str = "SELECT id,notice_id,state,body,author_kind,author,impact,starts_at,ends_at,created_at,published_at
     FROM status_updates";

fn stored(r: &Row<'_>) -> rusqlite::Result<(i64, Stored)> {
    let named = |i: usize, name: Option<&'static str>| {
        rusqlite::Error::FromSqlConversionFailure(
            i,
            rusqlite::types::Type::Text,
            format!("not a stored name: {name:?}").into(),
        )
    };
    let state: String = r.get(2)?;
    let impact: Option<String> = r.get(6)?;
    let starts_at: Option<i64> = r.get(7)?;
    let ends_at: Option<i64> = r.get(8)?;
    Ok((
        r.get(0)?,
        Stored {
            notice: r.get(1)?,
            state: NoticeState::parse(&state).ok_or_else(|| named(2, None))?,
            body: r.get(3)?,
            author: Author::from_row(&r.get::<_, String>(4)?, &r.get::<_, String>(5)?),
            impact: match impact {
                Some(i) => Some(Impact::parse(&i).ok_or_else(|| named(6, None))?),
                None => None,
            },
            window: starts_at.zip(ends_at),
            starts_at,
            created_at: r.get(9)?,
            published_at: r.get(10)?,
        },
    ))
}

/// The components and effects of update `id`, or of notice `id` with
/// `notice`, by component id.
pub(super) fn effects(c: &Connection, id: i64, notice: bool) -> Result<Vec<(i64, String, Effect)>> {
    let sql = if notice {
        "SELECT sc.id, sc.name, x.effect FROM status_notice_components x
         JOIN status_components sc ON sc.id=x.component_id WHERE x.notice_id=?1 ORDER BY sc.id"
    } else {
        "SELECT sc.id, sc.name, x.effect FROM status_update_components x
         JOIN status_components sc ON sc.id=x.component_id WHERE x.update_id=?1 ORDER BY sc.id"
    };
    let mut q = c.prepare(sql)?;
    let rows = q.query_map([id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name, effect) = row?;
        let effect = Effect::parse(&effect).with_context(|| format!("effect {effect}"))?;
        out.push((id, name, effect));
    }
    Ok(out)
}

/// A notice's own columns, without its components.
pub(super) struct Head {
    pub page: i64,
    pub slug: String,
    pub kind: Kind,
    pub title: String,
    pub impact: Impact,
    pub starts_at: i64,
    pub ends_at: Option<i64>,
    pub published_at: Option<i64>,
}

pub(super) fn head(c: &Connection, id: i64) -> Result<Option<Head>> {
    let row = c
        .query_row(
            "SELECT n.page_id,p.slug,n.kind,n.title,n.impact,n.starts_at,n.ends_at,n.published_at
             FROM status_notices n JOIN status_pages p ON p.id=n.page_id WHERE n.id=?1",
            [id],
            |r| {
                Ok((
                    (r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?),
                    (r.get::<_, String>(4)?, r.get(5)?, r.get(6)?, r.get(7)?),
                ))
            },
        )
        .optional()?;
    let Some(((page, slug, kind, title), (impact, starts_at, ends_at, published_at))) = row else {
        return Ok(None);
    };
    Ok(Some(Head {
        page,
        slug,
        kind: Kind::parse(&kind).with_context(|| format!("kind {kind}"))?,
        title,
        impact: Impact::parse(&impact).with_context(|| format!("impact {impact}"))?,
        starts_at,
        ends_at,
        published_at,
    }))
}

/// The preview of draft `draft`, or `None` when no such draft exists.
pub fn preview(c: &Connection, draft: i64) -> Result<Option<Preview>> {
    let row = c
        .query_row(&format!("{UPDATE} WHERE id=?1"), [draft], stored)
        .optional()?;
    let Some((_, u)) = row.filter(|(_, u)| u.published_at.is_none()) else {
        return Ok(None);
    };
    let n = head(c, u.notice)?.with_context(|| format!("update {draft} has no notice"))?;
    let own = effects(c, draft, false)?;
    let components = if own.is_empty() {
        effects(c, u.notice, true)?
    } else {
        own
    };
    let window = match n.kind {
        Kind::Maintenance => u.window.or(n.ends_at.map(|end| (n.starts_at, end))),
        Kind::Incident => None,
    };
    let started = (n.kind == Kind::Incident && n.published_at.is_none())
        .then_some(u.starts_at)
        .flatten();
    let newer: Option<i64> = c.query_row(
        "SELECT max(id) FROM status_updates WHERE notice_id=?1 AND published_at IS NOT NULL AND id>?2",
        params![u.notice, draft],
        |r| r.get(0),
    )?;
    let mut p = Preview {
        draft,
        notice: u.notice,
        page: n.slug,
        kind: n.kind,
        title: n.title,
        impact: u.impact.unwrap_or(n.impact),
        state: u.state,
        body: u.body,
        components,
        window,
        started,
        author: u.author,
        created_at: u.created_at,
        newer,
        update: n.published_at.is_some(),
        digest: String::new(),
    };
    p.digest = digest(&p);
    Ok(Some(p))
}

/// The digest of what `p` shows: the notice, kind, title, impact, state,
/// body, components with their effects, and the window or start. Each
/// field goes in with its length, so no two previews run together.
fn digest(p: &Preview) -> String {
    let mut h = blake3::Hasher::new();
    let mut put = |bytes: &[u8]| {
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    };
    put(&p.notice.to_le_bytes());
    put(p.kind.as_str().as_bytes());
    put(p.title.as_bytes());
    put(p.impact.as_str().as_bytes());
    put(p.state.as_str().as_bytes());
    put(p.body.as_bytes());
    for (id, _, effect) in &p.components {
        put(&id.to_le_bytes());
        put(effect.as_str().as_bytes());
    }
    let (from, until) = p.window.unwrap_or((p.started.unwrap_or(-1), -1));
    put(&from.to_le_bytes());
    put(&until.to_le_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

/// Notice `id` as published or drafted, with its components.
pub fn notice(c: &Connection, id: i64) -> Result<Option<Notice>> {
    let Some(n) = head(c, id)? else {
        return Ok(None);
    };
    let components = effects(c, id, true)?
        .into_iter()
        .map(|(id, _, effect)| (id, effect))
        .collect();
    Ok(Some(Notice {
        id,
        page: n.page,
        kind: n.kind,
        title: Text::<MAX_TITLE>(n.title),
        impact: n.impact,
        starts_at: n.starts_at,
        ends_at: n.ends_at,
        published_at: n.published_at,
        components,
    }))
}

/// The updates of notice `notice`, published ones in their order, by
/// publish time and then id, then drafts by id.
pub fn updates(c: &Connection, notice: i64) -> Result<Vec<Update>> {
    let mut q = c.prepare(&format!(
        "{UPDATE} WHERE notice_id=?1 ORDER BY published_at IS NULL, published_at, id"
    ))?;
    let rows: Vec<(i64, Stored)> = q
        .query_map([notice], stored)?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, u) in rows {
        let components = effects(c, id, false)?;
        let change =
            (u.impact.is_some() || u.window.is_some() || !components.is_empty()).then(|| Change {
                impact: u.impact,
                components: (!components.is_empty())
                    .then(|| components.into_iter().map(|(id, _, e)| (id, e)).collect()),
                window: u.window,
            });
        out.push(Update {
            id,
            notice: u.notice,
            state: u.state,
            body: Text::<MAX_BODY>(u.body),
            author: u.author,
            change,
            created_at: u.created_at,
            published_at: u.published_at,
        });
    }
    Ok(out)
}

/// The drafts of page `page`, or of every page, by id.
pub fn drafts(c: &Connection, page: Option<i64>) -> Result<Vec<Preview>> {
    let ids: Vec<i64> = c
        .prepare(
            "SELECT u.id FROM status_updates u JOIN status_notices n ON n.id=u.notice_id
             WHERE u.published_at IS NULL AND (?1 IS NULL OR n.page_id=?1) ORDER BY u.id",
        )?
        .query_map([page], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.extend(preview(c, id)?);
    }
    Ok(out)
}
