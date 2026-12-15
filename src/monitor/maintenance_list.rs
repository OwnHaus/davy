//! Maintenance windows as `davy maintenance list` and doctor show them
//! ("CLI" and "Doctor" of "More kinds of uptime checks" in
//! `docs/design.md`).

use super::maintenance::{Scope, When, Window, named, span_text};
use super::maintenance_announce::covered;
use super::maintenance_store::{Stored, project_of, stored};
use crate::event::Timestamp;
use crate::text::printable;
use crate::time::rfc3339_ms;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Serialize, Serializer};
use std::collections::BTreeMap;

/// A window's row as a listing shows it at one time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub id: i64,
    /// `None` for a row that cannot be read, which holds no alert.
    pub shown: Option<Shown>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub window: Window,
    /// The slug of the project of a window of scope `project`.
    pub project: Option<String>,
    /// The run active at the time of the listing. `None` for a window
    /// that covers no monitor, which holds nothing.
    pub active: Option<(Timestamp, Timestamp)>,
    /// The run active then, or else the next one, `None` as `active` is.
    pub next: Option<(Timestamp, Timestamp)>,
    /// The incidents it holds, by id.
    pub holds: Vec<i64>,
    /// Its status notice, `None` when it has none or the notice is gone.
    pub notice: Option<Notice>,
}

/// The status notice of an announced window, which `davy status` can move
/// apart from the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub id: i64,
    /// The span it shows, start and end.
    pub span: (Timestamp, Timestamp),
    /// Readers see it, as it is no draft.
    pub published: bool,
    /// The components it names, by id.
    pub components: Vec<i64>,
    /// The components of its page whose monitors the window covers now,
    /// by id, which `add --announce` named.
    pub covered: Vec<i64>,
}

/// Every window at `now`, lowest id first, as of one moment: the windows,
/// their monitors and the incidents they hold are read in one transaction.
pub fn list(c: &Transaction<'_>, now: Timestamp) -> Result<Vec<Listed>> {
    let ids: Vec<i64> = c
        .prepare("SELECT id FROM maintenance ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut held = holds(c, now)?;
    let mut listed = Vec::with_capacity(ids.len());
    for id in ids {
        let shown = match stored(c, id)? {
            // Not in one transaction, where the row read above is there.
            Stored::Missing => continue,
            Stored::Unreadable => None,
            Stored::Found(window) => Some(Shown {
                project: match window.scope {
                    Scope::Project(_) => project_of(c, &window.scope)?,
                    Scope::Monitors(_) => None,
                },
                active: window.run_at(now).filter(|_| covers(&window)),
                next: window.next(now).filter(|_| covers(&window)),
                holds: held.remove(&id).unwrap_or_default(),
                notice: match window.notice {
                    Some(n) => notice(c, n, &window.scope)?,
                    None => None,
                },
                window,
            }),
        };
        listed.push(Listed { id, shown });
    }
    Ok(listed)
}

/// The incidents each window holds at `now`: those whose hold it set and
/// whose alert has not gone out, as one whose hold has passed goes out at
/// the next sweep. Read through `incidents_held`, which holds only these.
fn holds(c: &Connection, now: Timestamp) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut by = BTreeMap::<i64, Vec<i64>>::new();
    let mut q = c.prepare(
        "SELECT held_by,id FROM incidents WHERE held_until>?1 AND held_by IS NOT NULL ORDER BY id",
    )?;
    for row in q.query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))? {
        let (window, incident) = row?;
        by.entry(window).or_default().push(incident);
    }
    Ok(by)
}

/// Notice `id` of a window of `scope`: its span, whether it is published
/// and the components it names and the window covers. A maintenance
/// always has an end, so one without is shown as it starts.
fn notice(c: &Connection, id: i64, scope: &Scope) -> Result<Option<Notice>> {
    let head = c
        .query_row(
            "SELECT page_id, starts_at, coalesce(ends_at,starts_at), published_at IS NOT NULL
             FROM status_notices WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?), r.get(3)?)),
        )
        .optional()?;
    let Some((page, span, published)) = head else {
        return Ok(None);
    };
    let components = c
        .prepare(
            "SELECT component_id FROM status_notice_components WHERE notice_id=?1
             ORDER BY component_id",
        )?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(Notice {
        id,
        span,
        published,
        components,
        covered: covered(c, page, scope)?,
    }))
}

/// Whether `w` covers a monitor. A window of listed monitors with none
/// left holds nothing until the sweep deletes it.
fn covers(w: &Window) -> bool {
    !matches!(&w.scope, Scope::Monitors(ids) if ids.is_empty())
}

impl Shown {
    /// What it covers, `project shop`, `monitors 4, 7` or past five
    /// `monitors 1, 2, 3, 4, 5 and 2 more`.
    #[must_use]
    pub fn scope(&self) -> String {
        match (&self.window.scope, &self.project) {
            (Scope::Project(_), Some(slug)) => {
                format!("project {}", printable(slug, char::REPLACEMENT_CHARACTER))
            }
            (Scope::Project(id), None) => format!("project {id}"),
            (Scope::Monitors(ids), _) if ids.is_empty() => "no monitor left".to_owned(),
            (Scope::Monitors(ids), _) => format!("monitors {}", named(ids)),
        }
    }

    /// Whether it covers a monitor, so it holds alerts.
    #[must_use]
    pub fn covers(&self) -> bool {
        covers(&self.window)
    }

    /// The span of a one-off window, which an announced one's notice shows
    /// unless it was moved through `davy status` or a publish was declined.
    #[must_use]
    pub fn span(&self) -> Option<(Timestamp, Timestamp)> {
        match self.window.when {
            When::Once { from, until } => Some((from, until)),
            When::Every { .. } => None,
        }
    }

    /// The span its notice shows when it is not the window's.
    #[must_use]
    pub fn apart(&self) -> Option<(Timestamp, Timestamp)> {
        let n = self.notice.as_ref()?;
        (Some(n.span) != self.span()).then_some(n.span)
    }

    /// `active`, `scheduled` or `ended`, or `-` for a window that covers
    /// no monitor.
    fn state(&self) -> &'static str {
        if !covers(&self.window) {
            return "-";
        }
        match (self.active, self.next) {
            (Some(_), _) => "active",
            (None, Some(_)) => "scheduled",
            (None, None) => "ended",
        }
    }
}

/// The line of `davy maintenance list`: columns split by tabs, each `-`
/// when there is none.
#[must_use]
pub fn line(l: &Listed) -> String {
    let Some(s) = &l.shown else {
        return format!("{}\tunreadable", l.id);
    };
    let or = |v: Option<String>| v.unwrap_or_else(|| "-".to_owned());
    // A note holds no control character, so it needs no `printable`.
    let note = s.window.note.as_ref().map(|n| n.as_str().to_owned());
    [
        l.id.to_string(),
        s.scope(),
        s.window.when.to_string(),
        s.state().to_owned(),
        or(s.next.map(span_text)),
        or((!s.holds.is_empty()).then(|| format!("holds {}", named(&s.holds)))),
        or(s.window.notice.map(|n| {
            let draft = if s.notice.as_ref().is_some_and(|n| !n.published) {
                "draft "
            } else {
                ""
            };
            match s.apart() {
                Some(span) => format!("{draft}notice {n} shows {}", span_text(span)),
                None => format!("{draft}notice {n}"),
            }
        })),
        or(note),
    ]
    .join("\t")
}

impl Serialize for Listed {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let Some(s) = &self.shown else {
            return Unreadable {
                id: self.id,
                unreadable: true,
            }
            .serialize(ser);
        };
        json(self.id, s).serialize(ser)
    }
}

/// A row that cannot be read, as the JSON of a listing shows it.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "MaintenanceUnreadable"))]
pub(crate) struct Unreadable {
    id: i64,
    #[cfg_attr(test, ts(type = "true"))]
    unreadable: bool,
}

/// What a [`Listed`] is in JSON, for the types of the web UI.
#[cfg(test)]
#[derive(ts_rs::TS)]
#[ts(untagged, rename = "MaintenanceListed")]
#[expect(dead_code, reason = "only its TypeScript type is used")]
pub(crate) enum ListedJson {
    Window(Box<Json<'static>>),
    Unreadable(Unreadable),
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "MaintenanceWindow"))]
pub(crate) struct Json<'a> {
    id: i64,
    #[cfg_attr(test, ts(type = r#""project" | "monitors""#))]
    scope: &'static str,
    project: Option<&'a str>,
    monitors: Option<&'a [i64]>,
    from: Option<String>,
    until: Option<String>,
    cron: Option<&'a str>,
    zone: Option<&'a str>,
    length_s: Option<u64>,
    cut_at: Option<String>,
    active: bool,
    next: Option<Span>,
    holds: &'a [i64],
    notice: Option<i64>,
    notice_span: Option<Span>,
    notice_published: Option<bool>,
    note: Option<&'a str>,
}

/// A run of a window, as the JSON of a listing shows it.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "MaintenanceSpan"))]
pub struct Span {
    from: String,
    until: String,
}

impl Span {
    #[must_use]
    pub fn of((from, until): (Timestamp, Timestamp)) -> Self {
        Self {
            from: rfc3339_ms(from),
            until: rfc3339_ms(until),
        }
    }
}

fn json(id: i64, s: &Shown) -> Json<'_> {
    let w = &s.window;
    let mut j = Json {
        id,
        scope: "project",
        project: s.project.as_deref(),
        monitors: None,
        from: None,
        until: None,
        cron: None,
        zone: None,
        length_s: None,
        cut_at: None,
        active: s.active.is_some(),
        next: s.next.map(Span::of),
        holds: &s.holds,
        notice: w.notice,
        notice_span: s.notice.as_ref().map(|n| Span::of(n.span)),
        notice_published: s.notice.as_ref().map(|n| n.published),
        note: w.note.as_ref().map(super::maintenance::Note::as_str),
    };
    if let Scope::Monitors(ids) = &w.scope {
        j.scope = "monitors";
        j.monitors = Some(ids);
    }
    match &w.when {
        When::Once { from, until } => {
            j.from = Some(rfc3339_ms(*from));
            j.until = Some(rfc3339_ms(*until));
        }
        When::Every {
            cron,
            zone,
            length,
            cut_at,
        } => {
            j.cron = Some(cron.as_str());
            j.zone = Some(zone.name());
            j.length_s = Some(length.as_secs());
            j.cut_at = cut_at.map(rfc3339_ms);
        }
    }
    j
}
