//! Announcing a maintenance window on a status page ("Maintenance
//! windows" in `docs/design.md`). `davy maintenance add --announce` drafts
//! a status maintenance notice for the window's span, asks, and then
//! publishes the draft and adds the window in one transaction, so a
//! window that holds alerts comes only with a notice its readers see.
//! `edit`, `end` and `remove` of an announced window ask to publish the
//! matching update, so the window and its notice stay in step.

use super::maintenance::{Scope, When, span_text};
use super::maintenance_store::{self as store, NewWindow, Refused, Stored, stored};
use crate::event::Timestamp;
use crate::ledger::{self, Entry, Who};
use crate::status::cli::{
    publish::{asked, need_terminal, publish_read, published},
    text,
};
use crate::status::store::{self as status, NewNotice, NewUpdate, Preview};
use crate::status::{Change, Effect, Impact, Kind, MAX_BODY, MAX_TITLE, NoticeState, Slug, Text};
use crate::time::rfc3339_ms;
use anyhow::{Context as _, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension};
use std::io::{BufRead, Write};
use std::path::Path;

/// The notice `add --announce` drafts.
pub struct Announce {
    pub page: Slug,
    pub title: Text<MAX_TITLE>,
    pub body: Text<MAX_BODY>,
    /// Publish it without asking.
    pub yes: bool,
}

/// Drafts the notice of window `w` at `now`, once the window passed the
/// checks of `add`, with its ledger row, and gives its preview. Adds no
/// window.
pub fn draft_for(
    c: &Connection,
    now: Timestamp,
    w: &NewWindow,
    a: &Announce,
) -> Result<Refused<Preview>> {
    store::before_add(c, now, w, |c, w| draft(c, now, w, a))
}

/// `add --announce`: drafts the notice of window `w` at `now`, asks unless
/// `a.yes`, then publishes the draft and adds the window in one
/// transaction, and gives the window's id. A "no", a question that fails
/// and a refused publish add no window and discard the draft. Cut off at
/// the question, the command leaves only the draft, which the preview
/// names and `davy status drafts` lists.
pub fn add(
    (out, err): (&mut impl Write, &mut impl Write),
    answer: Option<&mut dyn BufRead>,
    c: &Connection,
    now: Timestamp,
    w: &NewWindow,
    a: &Announce,
) -> Result<i64> {
    let preview = draft_for(c, now, w, a)?.map_err(|why| anyhow!(why))?;
    let none = |c| {
        format!(
            "no window is added and {}",
            discarded(c, now, preview.draft)
        )
    };
    match asked(
        err,
        answer,
        a.yes,
        &preview,
        "publish it and add the window?",
    ) {
        Ok(true) => {}
        Ok(false) => bail!("not published, so {}", none(c)),
        Err(error) => return Err(error.context(none(c))),
    }
    let added = store::add_with(c, now, w, |c, _| {
        Ok(publish_in(c, now, &preview)?.map(|done| (Some(done.notice), done)))
    });
    match added {
        Ok(Ok((id, done))) => {
            published(out, &done)?;
            Ok(id)
        }
        Ok(Err(why)) => bail!("{why}; {}", none(c)),
        Err(error) => Err(anyhow!("{}: {}", none(c), said(&error))),
    }
}

/// Error `e` as a person reads it: its chain joined as `{:#}` joins it,
/// with what SQLite says in Davy's words, never its code and text, such
/// as `Error code 1811: constraint failed`.
pub(super) fn said(e: &anyhow::Error) -> String {
    let mut parts = Vec::new();
    for cause in e.chain() {
        if cause.is::<rusqlite::ffi::Error>() {
            continue;
        }
        parts.push(match cause.downcast_ref::<rusqlite::Error>() {
            Some(rusqlite::Error::SqliteFailure(f, why)) => sqlite(f.code, why.as_deref()),
            _ => cause.to_string(),
        });
    }
    parts.join(": ")
}

/// What SQLite's `code`, with its message `why`, means to the person who
/// ran the command. A busy or full database is no refusal of the change:
/// the same command can pass once the other writer is done or the disk
/// has room, so it says so.
fn sqlite(code: rusqlite::ErrorCode, why: Option<&str>) -> String {
    use rusqlite::ErrorCode::{
        ConstraintViolation, DatabaseBusy, DatabaseLocked, DiskFull, ReadOnly, SystemIoFailure,
    };
    let what = match code {
        DatabaseBusy | DatabaseLocked => {
            return "the database is busy with another write, run the command again".to_owned();
        }
        DiskFull => {
            return "the disk of the database is full, free space and run the command again"
                .to_owned();
        }
        ReadOnly => "the database cannot be written",
        SystemIoFailure => "the disk failed to read or write the database",
        ConstraintViolation => "the database refused the change",
        _ => "the database failed",
    };
    why.map_or_else(|| what.to_owned(), |why| format!("{what}: {why}"))
}

/// Publishes draft `p` at `now` in the transaction of `c`, with its
/// ledger row, and gives what it published.
fn publish_in(c: &Connection, now: Timestamp, p: &Preview) -> Result<Refused<Preview>> {
    let result = status::publish(c, &Who::Cli, now, p.draft, &p.digest, false)?;
    let what = status::about("draft", p.draft, "published");
    let mut row = Entry::of(Who::Cli, "status_publish", what);
    row.at = now;
    let ended = result.as_ref().map(drop).map_err(Clone::clone);
    ledger::add(c, &row.of_result(&ended))?;
    Ok(result)
}

/// Discards draft `draft` at `now` with its ledger row and says so, or
/// says why it is not discarded, as one discarded meanwhile, or kept as
/// its discard failed, so an error it joins is not lost.
fn discarded(c: &Connection, now: Timestamp, draft: i64) -> String {
    let what = status::about("draft", draft, "discarded");
    let result = status::recorded(c, &Who::Cli, now, "status_discard", what, |c| {
        status::discard(c, &Who::Cli, draft)
    });
    match result {
        Ok(Ok(())) => format!("draft {draft} is discarded"),
        Ok(Err(why)) => format!("draft {draft} is not discarded ({why})"),
        Err(e) => format!(
            "draft {draft} is kept, as its discard failed ({})",
            said(&e)
        ),
    }
}

/// Drafts the notice of window `w` on page `a.page`, for its span and the
/// page's components that show a monitor it covers, with its ledger row.
/// Refused for a recurring window, as a notice is one span, and for a
/// window that covers no component of the page.
fn draft(c: &Connection, now: Timestamp, w: &NewWindow, a: &Announce) -> Result<Refused<Preview>> {
    let When::Once { from, until } = w.when else {
        return Ok(Err(
            "a recurring window cannot announce, as a status maintenance notice is one span"
                .to_owned(),
        ));
    };
    let slug = a.page.as_str();
    let page: Option<i64> = c
        .query_row("SELECT id FROM status_pages WHERE slug=?1", [slug], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(page) = page else {
        return Ok(Err(format!("no status page {slug}")));
    };
    let components = covered(c, page, &w.scope)?;
    if components.is_empty() {
        return Ok(Err(format!(
            "the window covers no component of status page {slug}"
        )));
    }
    let n = NewNotice {
        page: a.page.clone(),
        kind: Kind::Maintenance,
        title: a.title.clone(),
        impact: Impact::None,
        components: components
            .into_iter()
            .map(|id| (id, Effect::UnderMaintenance))
            .collect(),
        state: NoticeState::planned((from, until), now),
        body: a.body.clone(),
        window: Some((from, until)),
        started: None,
    };
    let drafted = status::draft_notice(c, &Who::Cli, now, &n)?;
    if drafted.is_ok() {
        let summary = format!(
            "drafted the maintenance {}",
            status::quoted(a.title.as_str())
        );
        let mut row = Entry::of(
            Who::Cli,
            "status_draft",
            status::about_page(&a.page, &summary),
        );
        row.at = now;
        ledger::add(c, &row)?;
    }
    Ok(drafted)
}

/// The components of page `page` whose monitors `scope` covers, by id.
pub(crate) fn covered(c: &Connection, page: i64, scope: &Scope) -> Result<Vec<i64>> {
    let mut q = c.prepare(
        "SELECT sc.id, sc.monitor_id, m.project_id FROM status_components sc
         JOIN monitors m ON m.id=sc.monitor_id WHERE sc.page_id=?1 ORDER BY sc.id",
    )?;
    let rows = q.query_map([page], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let mut ids = Vec::new();
    for row in rows {
        let (id, monitor, project): (i64, i64, i64) = row?;
        let covers = match scope {
            Scope::Project(p) => project == *p,
            Scope::Monitors(monitors) => monitors.contains(&monitor),
        };
        if covers {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The published notice of window `id`, which `edit` and `end` ask to
/// update. `None` for a window that announced none, whose row cannot be
/// read, or whose notice is a draft no reader sees.
pub fn announced(c: &Connection, id: i64) -> Result<Option<i64>> {
    let Stored::Found(w) = stored(c, id)? else {
        return Ok(None);
    };
    let Some(notice) = w.notice else {
        return Ok(None);
    };
    let published = status::notice(c, notice)?.is_some_and(|n| n.published_at.is_some());
    Ok(published.then_some(notice))
}

/// The end of notice `notice` when it reads completed at `now`, as its
/// maintenance ended there, by `end`, a publish of `completed` or the
/// clock.
fn over(c: &Connection, notice: i64, now: Timestamp) -> Result<Option<Timestamp>> {
    Ok(status::notice(c, notice)?
        .filter(|n| n.kind == Kind::Maintenance)
        .and_then(|n| n.ends_at)
        .filter(|end| *end <= now))
}

fn reads_completed(notice: i64, end: Timestamp) -> String {
    format!("notice {notice} reads completed since {}", rfc3339_ms(end))
}

/// The published notice of window `id` that an update can still change
/// at `now`. A notice that reads completed is not asked about again, and
/// `err` says so.
fn live(err: &mut impl Write, c: &Connection, id: i64, now: Timestamp) -> Result<Option<i64>> {
    let Some(notice) = announced(c, id)? else {
        return Ok(None);
    };
    match over(c, notice, now)? {
        Some(end) => {
            writeln!(
                err,
                "{}, so nothing is published",
                reads_completed(notice, end)
            )?;
            Ok(None)
        }
        None => Ok(Some(notice)),
    }
}

/// What `edit`, `end` and `remove` of an announced window say on its
/// notice.
pub struct Follow<'a> {
    yes: bool,
    /// The update's text, or else a default one.
    body: Option<Text<MAX_BODY>>,
    answer: Option<&'a mut dyn BufRead>,
}

/// Checks at `now`, before `command` changes window `id`, that what
/// follows can run: a window with a published notice asks, so it needs a
/// terminal or `--yes`, and `--message` needs such a notice that does not
/// read completed yet. A window that is missing is the store's to refuse,
/// with its ledger row.
pub fn follow_of<'a>(
    c: &Connection,
    (command, id): (&str, i64),
    (yes, message): (bool, Option<&str>),
    answer: Option<&'a mut dyn BufRead>,
    now: Timestamp,
) -> Result<Follow<'a>> {
    match announced(c, id)? {
        Some(notice) => match over(c, notice, now)? {
            Some(end) if message.is_some() => bail!(
                "{}, so --message has nothing to update",
                reads_completed(notice, end)
            ),
            Some(_) => {}
            None => need_terminal(
                &format!("window {id} is announced, so davy maintenance {command}"),
                yes || answer.is_some(),
                "add --yes to publish the update of its notice",
            )?,
        },
        None if message.is_some() && matches!(stored(c, id)?, Stored::Found(_)) => {
            bail!("window {id} has no published notice, so --message has nothing to update")
        }
        None => {}
    }
    Ok(Follow {
        yes,
        body: message
            .map(|m| text::<MAX_BODY>("message", m))
            .transpose()?,
        answer,
    })
}

/// Drafts update `u` at `now` with its ledger row.
fn drafted(c: &Connection, now: Timestamp, u: &NewUpdate) -> Result<Preview> {
    let what = status::about("notice", u.notice, "drafted an update");
    status::recorded(c, &Who::Cli, now, "status_draft", what, |c| {
        status::draft_update(c, &Who::Cli, now, u)
    })?
    .map_err(|why| anyhow!(why))
}

/// After `edit` or `end` changed window `id` at `now`: drafts the update
/// that gives its notice the window's span, `completed` once it ended,
/// then asks before it publishes. A "no" discards the draft and keeps the
/// change of the window, which `list` and doctor then show apart from its
/// notice. Nothing for a window that is not announced, or whose notice
/// reads completed.
pub fn follow(
    out: &mut impl Write,
    err: &mut impl Write,
    c: &Connection,
    id: i64,
    f: Follow<'_>,
    now: Timestamp,
) -> Result<()> {
    let Some(notice) = live(err, c, id, now)? else {
        return Ok(());
    };
    let Some(When::Once { from, until }) = store::window(c, id)?.map(|w| w.when) else {
        return Ok(());
    };
    let state = NoticeState::planned((from, until), now);
    let body = match f.body {
        Some(body) => body,
        None if state == NoticeState::Completed => {
            text::<MAX_BODY>("message", "This maintenance is complete.")?
        }
        None => text::<MAX_BODY>(
            "message",
            &format!("This maintenance now ends at {}.", rfc3339_ms(until)),
        )?,
    };
    let u = NewUpdate {
        notice,
        state,
        body,
        change: Change {
            impact: None,
            components: None,
            window: Some((from, until)),
        },
    };
    let not_in_step = || format!("window {id} changed, but its notice {notice} did not");
    let preview = drafted(c, now, &u).with_context(not_in_step)?;
    match asked(err, f.answer, f.yes, &preview, "publish it?") {
        Ok(true) => publish_read(out, err, c, &preview, now).with_context(not_in_step),
        Ok(false) => {
            writeln!(
                err,
                "not published, and {}, so notice {notice} does not show {}",
                discarded(c, now, preview.draft),
                span_text((from, until))
            )?;
            Ok(())
        }
        Err(error) => Err(error
            .context(discarded(c, now, preview.draft))
            .context(not_in_step())),
    }
}

/// `remove` of window `id` at `now` in data directory `data`: on an
/// announced window, drafts the update that publishes its notice as
/// completed, which a window that has not begun calls off, and asks.
/// "Yes" publishes it and deletes the window in one transaction. "No"
/// discards it, deletes the window and names the command that tells the
/// notice's readers.
pub fn remove(
    (out, err): (&mut impl Write, &mut impl Write),
    c: &Connection,
    id: i64,
    f: Follow<'_>,
    (data, now): (&Path, Timestamp),
) -> Result<()> {
    let removed = |c| store::remove(c, now, id)?.map_err(|why| anyhow!(why));
    let Some(notice) = live(err, c, id, now)? else {
        return removed(c);
    };
    let Some(When::Once { from, .. }) = store::window(c, id)?.map(|w| w.when) else {
        return removed(c);
    };
    let shows = status::notice(c, notice)?.map(|n| (n.starts_at, n.ends_at.unwrap_or(n.starts_at)));
    let text_of = if from > now {
        "This maintenance is cancelled."
    } else {
        "This maintenance is complete."
    };
    let u = NewUpdate {
        notice,
        state: NoticeState::Completed,
        body: f
            .body
            .map_or_else(|| text::<MAX_BODY>("message", text_of), Ok)?,
        change: Change::default(),
    };
    let preview = match drafted(c, now, &u) {
        Ok(preview) => preview,
        Err(error) => {
            removed(c)?;
            let changed = format!("window {id} is removed, but its notice {notice} did not change");
            return Err(anyhow!("{changed}: {}", said(&error)));
        }
    };
    let kept = |c| {
        format!(
            "window {id} is kept and {}",
            discarded(c, now, preview.draft)
        )
    };
    let question = format!("publish it and remove window {id}?");
    match asked(err, f.answer, f.yes, &preview, &question) {
        Ok(true) => {}
        Ok(false) => {
            let gone = discarded(c, now, preview.draft);
            removed(c)?;
            writeln!(
                err,
                "not published, and {gone}, so notice {notice} still shows {}; to tell its readers, \
                 davy status update {notice} --state completed --message {:?} --data {}",
                shows.map_or_else(|| "-".to_owned(), span_text),
                preview.body,
                data.display()
            )?;
            return Ok(());
        }
        Err(error) => return Err(error.context(kept(c))),
    }
    match store::remove_with(c, now, id, |c| publish_in(c, now, &preview)) {
        Ok(Ok(done)) => published(out, &done),
        Ok(Err(why)) => bail!("{why}; {}", kept(c)),
        Err(error) => Err(anyhow!("{}: {}", kept(c), said(&error))),
    }
}
