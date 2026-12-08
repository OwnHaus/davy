//! The writes of a status page: pages, components, drafts, publishing and
//! discarding. Each runs in its caller's transaction, a writer job or the
//! CLI's own, so the limits it checks cannot be passed by two writers at
//! once. Each runs in a savepoint too, so a refusal leaves nothing behind
//! when the caller commits it with its ledger row. Every write bumps the
//! page's `version` in the same transaction, which is how a running server
//! learns of a change the CLI made from another process.

use super::{
    Component, Day, MAX_COMPONENTS, MAX_DESCRIPTION, MAX_NAME, MAX_PAGES, MAX_TITLE, Page, Slug,
    StatusHost, Text, feed_tag,
};
use crate::ledger::{self, Entry, What, Who, cut};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

mod draft;
mod publish;
mod read;

pub use draft::{NewNotice, NewUpdate, discard, draft_notice, draft_update};
pub use publish::publish;
pub use read::{Preview, drafts, notice, preview, updates};

/// A change refused, with why. A refused change wrote nothing.
pub type Refused<T> = std::result::Result<T, String>;

/// How many characters of a title a ledger summary quotes.
const QUOTED: usize = 40;

/// Runs `change` in a savepoint of `c`, and takes back what it wrote when
/// it refuses, as [`ledger::recorded`] commits a refusal with its row.
fn guarded<T>(
    c: &Connection,
    change: impl FnOnce(&Connection) -> Result<Refused<T>>,
) -> Result<Refused<T>> {
    c.execute_batch("SAVEPOINT status")?;
    let result = change(c);
    if matches!(result, Ok(Ok(_))) {
        c.execute_batch("RELEASE status")?;
    } else {
        c.execute_batch("ROLLBACK TO status; RELEASE status")?;
    }
    result
}

/// Runs `change` by `who` at `now` in one transaction with its ledger row,
/// for `davy` on the host and for tests. The writer records the changes
/// that come over MCP and from the web UI in its own job.
pub fn recorded<T>(
    c: &Connection,
    who: &Who,
    now: i64,
    action: &str,
    what: What,
    change: impl FnOnce(&Connection) -> Result<Refused<T>>,
) -> Result<Refused<T>> {
    let mut entry = Entry::of(who.clone(), action, what);
    entry.at = now;
    ledger::recorded(c, entry, change)
}

/// What a change of page `slug` was, for its ledger row.
#[must_use]
pub fn about_page(slug: &Slug, summary: &str) -> What {
    What {
        target: Some(format!("status page {}", slug.as_str())),
        summary: summary.to_owned(),
        ..What::default()
    }
}

/// What a change of component, notice or draft `id` was.
#[must_use]
pub fn about(thing: &str, id: i64, summary: &str) -> What {
    What {
        target: Some(format!("{thing} {id}")),
        summary: summary.to_owned(),
        ..What::default()
    }
}

/// `title` as a ledger summary quotes it.
#[must_use]
pub fn quoted(title: &str) -> String {
    format!("\"{}\"", cut(title, QUOTED))
}

/// Tells a running server that page `page` changed, by a write the
/// public does not see, such as a draft.
fn bump(c: &Connection, page: i64) -> Result<()> {
    c.execute(
        "UPDATE status_pages SET version=version+1 WHERE id=?1",
        [page],
    )?;
    Ok(())
}

/// Tells a running server that what page `page` shows changed at `now`,
/// and moves the page's `changed_at` up to `now`.
fn changed(c: &Connection, page: i64, now: i64) -> Result<()> {
    c.execute(
        "UPDATE status_pages SET version=version+1, changed_at=max(changed_at,?2) WHERE id=?1",
        params![page, now],
    )?;
    Ok(())
}

/// Moves the `changed_at` of each page that shows monitor `monitor` up to
/// `at`, as its state changed or its times are about to go. A monitor the
/// public cannot trust moves none, so no stranger moves a page.
pub fn monitor_changed(c: &Connection, monitor: i64, at: i64) -> Result<()> {
    c.execute(
        "UPDATE status_pages SET changed_at=max(changed_at,?2) WHERE id IN (SELECT s.page_id
         FROM status_components s JOIN monitors m ON m.id=s.monitor_id
         WHERE s.monitor_id=?1 AND m.source IS NOT 'sdk' AND m.slug IS NULL)",
        params![monitor, at],
    )?;
    Ok(())
}

/// Moves on each page that shows monitor `monitor`, as the monitor is
/// about to be removed and its components with it, and names them by
/// slug.
pub fn monitor_removed(c: &Connection, monitor: i64, at: i64) -> Result<Vec<String>> {
    let pages = pages_of_monitor(c, monitor)?;
    c.execute(
        "UPDATE status_pages SET version=version+1, changed_at=max(changed_at,?2)
         WHERE id IN (SELECT page_id FROM status_components WHERE monitor_id=?1)",
        params![monitor, at],
    )?;
    Ok(pages)
}

/// Moves the `changed_at` of each page that shows a monitor of project
/// `project` up to `at`, as the project is marked for removal.
pub fn project_changed(c: &Connection, project: i64, at: i64) -> Result<()> {
    c.execute(
        "UPDATE status_pages SET changed_at=max(changed_at,?2) WHERE id IN (SELECT s.page_id
         FROM status_components s JOIN monitors m ON m.id=s.monitor_id WHERE m.project_id=?1)",
        params![project, at],
    )?;
    Ok(())
}

/// The id of page `slug`.
fn page_id(c: &Connection, slug: &Slug) -> Result<Refused<i64>> {
    let id = c
        .query_row(
            "SELECT id FROM status_pages WHERE slug=?1",
            [slug.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(id.ok_or_else(|| format!("no status page {}", slug.as_str())))
}

/// A new page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPage {
    pub slug: Slug,
    pub title: Text<MAX_TITLE>,
    pub host: Option<StatusHost>,
}

/// Makes page `p` and returns its id. Its feed tag names its host, or
/// else `public_host`, the host of the public URL, and today.
pub fn add_page(c: &Connection, now: i64, public_host: &str, p: &NewPage) -> Result<Refused<i64>> {
    guarded(c, |c| {
        let pages: i64 = c.query_row("SELECT count(*) FROM status_pages", [], |r| r.get(0))?;
        if pages >= MAX_PAGES {
            return Ok(Err(format!(
                "a data directory holds at most {MAX_PAGES} status pages"
            )));
        }
        if page_id(c, &p.slug)?.is_ok() {
            return Ok(Err(format!(
                "there is a status page {} already",
                p.slug.as_str()
            )));
        }
        if let Some(host) = &p.host
            && let Err(why) = host_free(c, host, None)?
        {
            return Ok(Err(why));
        }
        let tag_host = p.host.as_ref().map_or_else(
            || public_host.to_ascii_lowercase(),
            |h| h.as_str().to_owned(),
        );
        c.execute(
            "INSERT INTO status_pages(slug,title,host,feed_tag,created_at,changed_at)
             VALUES(?1,?2,?3,?4,?5,?5)",
            params![
                p.slug.as_str(),
                p.title.as_str(),
                p.host.as_ref().map(StatusHost::as_str),
                feed_tag(&tag_host, now),
                now
            ],
        )?;
        Ok(Ok(c.last_insert_rowid()))
    })
}

/// Errs when a page other than `except` answers on `host`.
fn host_free(c: &Connection, host: &StatusHost, except: Option<i64>) -> Result<Refused<()>> {
    let other: Option<String> = c
        .query_row(
            "SELECT slug FROM status_pages WHERE host=?1 AND id IS NOT ?2",
            params![host.as_str(), except],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match other {
        Some(slug) => Err(format!("{} shows the page {slug} already", host.as_str())),
        None => Ok(()),
    })
}

/// What `davy status page edit` changes. `None` keeps what is stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageEdit {
    pub title: Option<Text<MAX_TITLE>>,
    /// `Some(None)` takes the host away. The feed tag stays, so every
    /// feed id stays the same.
    pub host: Option<Option<StatusHost>>,
}

/// Applies `e` to page `slug`.
pub fn edit_page(c: &Connection, now: i64, slug: &Slug, e: &PageEdit) -> Result<Refused<()>> {
    guarded(c, |c| {
        let page = match page_id(c, slug)? {
            Ok(page) => page,
            Err(why) => return Ok(Err(why)),
        };
        if let Some(Some(host)) = &e.host
            && let Err(why) = host_free(c, host, Some(page))?
        {
            return Ok(Err(why));
        }
        if let Some(title) = &e.title {
            c.execute(
                "UPDATE status_pages SET title=?2 WHERE id=?1",
                params![page, title.as_str()],
            )?;
        }
        if let Some(host) = &e.host {
            c.execute(
                "UPDATE status_pages SET host=?2 WHERE id=?1",
                params![page, host.as_ref().map(StatusHost::as_str)],
            )?;
        }
        changed(c, page, now)?;
        Ok(Ok(()))
    })
}

/// Removes page `slug` with its components, notices and drafts, and the
/// history of each monitor no other page shows.
pub fn remove_page(c: &Connection, slug: &Slug) -> Result<Refused<()>> {
    guarded(c, |c| {
        let page = match page_id(c, slug)? {
            Ok(page) => page,
            Err(why) => return Ok(Err(why)),
        };
        let monitors: Vec<i64> = c
            .prepare("SELECT monitor_id FROM status_components WHERE page_id=?1")?
            .query_map([page], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        c.execute("DELETE FROM status_pages WHERE id=?1", [page])?;
        for monitor in monitors {
            forget_unshown(c, monitor)?;
        }
        Ok(Ok(()))
    })
}

/// Deletes the history of `monitor` when no component shows it any more,
/// at most 400 rows, as the next component starts its own history.
fn forget_unshown(c: &Connection, monitor: i64) -> Result<()> {
    for table in ["status_daily", "status_reroll"] {
        c.execute(
            &format!(
                "DELETE FROM {table} WHERE monitor_id=?1
                 AND NOT EXISTS(SELECT 1 FROM status_components WHERE monitor_id=?1)"
            ),
            [monitor],
        )?;
    }
    Ok(())
}

/// A new component: monitor `monitor` on page `page` as `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewComponent {
    pub page: Slug,
    pub monitor: i64,
    pub name: Text<MAX_NAME>,
    pub group: Option<Text<MAX_NAME>>,
    pub description: Option<Text<MAX_DESCRIPTION>>,
    /// After the page's last component when not given.
    pub position: Option<i64>,
    /// Starts the history 29 days back instead of today, taking in the
    /// older days Davy still holds.
    pub with_history: bool,
}

/// Puts component `n` on its page and returns its id.
pub fn add_component(c: &Connection, now: i64, n: &NewComponent) -> Result<Refused<i64>> {
    guarded(c, |c| {
        let page = match page_id(c, &n.page)? {
            Ok(page) => page,
            Err(why) => return Ok(Err(why)),
        };
        if let Err(why) = showable(c, n.monitor)? {
            return Ok(Err(why));
        }
        let (count, shown, last): (i64, Option<i64>, Option<i64>) = c.query_row(
            "SELECT count(*), max(iif(monitor_id=?2,id,NULL)), max(position)
             FROM status_components WHERE page_id=?1",
            params![page, n.monitor],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if let Some(id) = shown {
            return Ok(Err(format!(
                "monitor {} is on the page {} already, as component {id}",
                n.monitor,
                n.page.as_str()
            )));
        }
        if count >= MAX_COMPONENTS {
            return Ok(Err(format!(
                "a status page holds at most {MAX_COMPONENTS} components"
            )));
        }
        let today = Day::of(now).0;
        let from = if n.with_history { today - 29 } else { today };
        let position = n.position.unwrap_or_else(|| last.map_or(0, |p| p + 1));
        c.execute(
            "INSERT INTO status_components(page_id,monitor_id,name,grp,description,position,history_from,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                page,
                n.monitor,
                n.name.as_str(),
                n.group.as_ref().map(Text::as_str),
                n.description.as_ref().map(Text::as_str),
                position,
                from,
                now
            ],
        )?;
        let id = c.last_insert_rowid();
        changed(c, page, now)?;
        Ok(Ok(id))
    })
}

/// Errs unless monitor `id` may be a component: a monitor that takes
/// check-ins from a DSN, which ships inside browser bundles, would let a
/// stranger paint the public page green or red.
fn showable(c: &Connection, id: i64) -> Result<Refused<()>> {
    let row: Option<(bool, bool)> = c
        .query_row(
            "SELECT source='sdk', slug IS NOT NULL FROM monitors WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        None => Err(format!("no monitor {id}")),
        Some((true, _) | (_, true)) => Err(format!(
            "monitor {id} takes check-ins from anyone who holds its project's DSN, which \
             ships inside browser bundles, so it cannot be on a status page"
        )),
        Some((false, false)) => Ok(()),
    })
}

/// What `davy status component edit` changes. `None` keeps what is stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComponentEdit {
    pub name: Option<Text<MAX_NAME>>,
    /// `Some(None)` takes the group away.
    pub group: Option<Option<Text<MAX_NAME>>>,
    /// `Some(None)` takes the description away.
    pub description: Option<Option<Text<MAX_DESCRIPTION>>>,
    pub position: Option<i64>,
}

/// Applies `e` to component `id`. Its monitor and history stay.
pub fn edit_component(c: &Connection, now: i64, id: i64, e: &ComponentEdit) -> Result<Refused<()>> {
    guarded(c, |c| {
        let Some(page) = component_page(c, id)? else {
            return Ok(Err(format!("no component {id}")));
        };
        let group = e.group.as_ref().map(|g| g.as_ref().map(Text::as_str));
        let description = e.description.as_ref().map(|d| d.as_ref().map(Text::as_str));
        c.execute(
            "UPDATE status_components SET name=coalesce(?2,name),
             grp=iif(?3,?4,grp), description=iif(?5,?6,description), position=coalesce(?7,position)
             WHERE id=?1",
            params![
                id,
                e.name.as_ref().map(Text::as_str),
                group.is_some(),
                group.flatten(),
                description.is_some(),
                description.flatten(),
                e.position
            ],
        )?;
        changed(c, page, now)?;
        Ok(Ok(()))
    })
}

/// The page of component `id`.
fn component_page(c: &Connection, id: i64) -> Result<Option<i64>> {
    Ok(c.query_row(
        "SELECT page_id FROM status_components WHERE id=?1",
        [id],
        |r| r.get(0),
    )
    .optional()?)
}

/// Removes component `id` with what its page's notices declare of it, and
/// its monitor's history when no other page shows the monitor.
pub fn remove_component(c: &Connection, now: i64, id: i64) -> Result<Refused<()>> {
    guarded(c, |c| {
        let row: Option<(i64, i64)> = c
            .query_row(
                "SELECT page_id, monitor_id FROM status_components WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((page, monitor)) = row else {
            return Ok(Err(format!("no component {id}")));
        };
        c.execute("DELETE FROM status_components WHERE id=?1", [id])?;
        forget_unshown(c, monitor)?;
        changed(c, page, now)?;
        Ok(Ok(()))
    })
}

/// Every page, by slug.
pub fn pages(c: &Connection) -> Result<Vec<Page>> {
    let mut q =
        c.prepare("SELECT id,slug,title,host,feed_tag,version FROM status_pages ORDER BY slug")?;
    let rows = q.query_map([], |r| {
        Ok(Page {
            id: r.get(0)?,
            slug: Slug(r.get(1)?),
            title: Text(r.get(2)?),
            host: r.get::<_, Option<String>>(3)?.map(StatusHost),
            feed_tag: r.get(4)?,
            version: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The components of page `page`, by position, then id.
pub fn components(c: &Connection, page: i64) -> Result<Vec<Component>> {
    let mut q = c.prepare(
        "SELECT id,page_id,monitor_id,name,grp,description,position,history_from
         FROM status_components WHERE page_id=?1 ORDER BY position, id",
    )?;
    let rows = q.query_map([page], |r| {
        Ok(Component {
            id: r.get(0)?,
            page: r.get(1)?,
            monitor: r.get(2)?,
            name: Text(r.get(3)?),
            group: r.get::<_, Option<String>>(4)?.map(Text),
            description: r.get::<_, Option<String>>(5)?.map(Text),
            position: r.get(6)?,
            history_from: Day(r.get(7)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The pages that show monitor `monitor`, by slug.
pub fn pages_of_monitor(c: &Connection, monitor: i64) -> Result<Vec<String>> {
    let mut q = c.prepare(
        "SELECT DISTINCT p.slug FROM status_components sc JOIN status_pages p ON p.id=sc.page_id
         WHERE sc.monitor_id=?1 ORDER BY p.slug",
    )?;
    let rows = q.query_map([monitor], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "draft_tests.rs"]
mod draft_tests;

#[cfg(test)]
#[path = "publish_tests.rs"]
mod publish_tests;
