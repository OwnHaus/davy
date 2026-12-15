//! Maintenance windows in the store ("Maintenance windows" in
//! `docs/design.md`). Each change runs in its own transaction with its
//! ledger row, actor `davy CLI`, as only the CLI makes windows. A refused
//! change refuses before it writes, so it leaves nothing but its row.

use super::maintenance::{
    LENGTH, MAX_AHEAD, MAX_MONITORS, MAX_ONCE, MAX_WINDOWS, Note, Scope, When, Window, fits,
    millis, named,
};
use super::schedule::{Crontab, Zone, span};
use crate::event::Timestamp;
use crate::ledger::{self, Entry, What, Who};
use crate::status::store::quoted;
use crate::time::rfc3339_ms;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::time::Duration;

/// Migration 40. A window is one span, `starts_at` to `ends_at`, or a
/// crontab in a zone with a length, never both, as the `CHECK` holds.
/// `project_id` is set exactly for a window of scope `project`, and a
/// window of scope `monitors` lists them in `maintenance_monitors`, whose
/// rows go with the monitor. `incidents.held_by` has no foreign key, so
/// it still names a window after the window is gone.
pub const MIGRATION: &str = "CREATE TABLE maintenance(id INTEGER PRIMARY KEY AUTOINCREMENT,
  scope TEXT NOT NULL CHECK(scope IN ('project','monitors')),
  project_id INTEGER REFERENCES projects(id),
  starts_at INTEGER, ends_at INTEGER, cron TEXT, zone TEXT, length_s INTEGER, cut_at INTEGER,
  note TEXT, notice_id INTEGER REFERENCES status_notices(id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL,
  CHECK((scope = 'project') = (project_id IS NOT NULL)),
  CHECK((starts_at IS NOT NULL AND ends_at IS NOT NULL AND ends_at > starts_at
         AND cron IS NULL AND zone IS NULL AND length_s IS NULL AND cut_at IS NULL)
     OR (starts_at IS NULL AND ends_at IS NULL AND notice_id IS NULL
         AND cron IS NOT NULL AND zone IS NOT NULL AND length_s IS NOT NULL AND length_s BETWEEN 60 AND 86400)));
CREATE INDEX maintenance_project ON maintenance(project_id);
CREATE INDEX maintenance_notice ON maintenance(notice_id);
CREATE TABLE maintenance_monitors(
  maintenance_id INTEGER NOT NULL REFERENCES maintenance(id) ON DELETE CASCADE,
  monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  PRIMARY KEY(maintenance_id, monitor_id));
CREATE INDEX maintenance_monitors_monitor ON maintenance_monitors(monitor_id);
ALTER TABLE incidents ADD COLUMN held_by INTEGER;
ALTER TABLE incidents ADD COLUMN held_until INTEGER;
CREATE INDEX incidents_held ON incidents(held_until) WHERE held_until IS NOT NULL;";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP INDEX incidents_held; ALTER TABLE incidents DROP COLUMN held_until; ALTER TABLE incidents DROP COLUMN held_by; DROP INDEX maintenance_monitors_monitor; DROP TABLE maintenance_monitors; DROP INDEX maintenance_notice; DROP INDEX maintenance_project; DROP TABLE maintenance; DELETE FROM sqlite_sequence WHERE name='maintenance';";

/// A one-off window is kept this long after its end, then swept.
const KEPT_MS: Timestamp = 30 * 24 * 3600 * 1000;
/// The most windows one sweep deletes of each kind.
const SWEPT: i64 = 100;

/// A change refused, with why. A refused change wrote nothing.
pub type Refused<T> = std::result::Result<T, String>;

/// A new window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewWindow {
    pub scope: Scope,
    pub when: When,
    pub note: Option<Note>,
}

/// What `edit` changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// The end of a one-off window.
    Until(Timestamp),
    /// The length of a one-off window from its start, or of each run of a
    /// recurring one.
    For(Duration),
}

/// Runs `change` at `now` in a transaction with its ledger row of
/// `action`. A change refuses before it writes.
fn recorded<T>(
    c: &Connection,
    now: Timestamp,
    action: &str,
    change: impl FnOnce(&Connection) -> Result<(Refused<T>, What)>,
) -> Result<Refused<T>> {
    ledger::recorded_as(c, |tx| {
        let (result, what) = change(tx)?;
        let mut entry = Entry::of(Who::Cli, action, what);
        entry.at = now;
        Ok((result, Some(entry)))
    })
}

/// The windows that count against [`MAX_WINDOWS`] at `now`: all but a
/// one-off window that has ended, as it holds nothing and is never active
/// again, and a window of listed monitors with none left. The sweep
/// deletes both. A recurring window never ends, as `end` cuts one run.
pub fn counted(c: &Connection, now: Timestamp) -> Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM maintenance w WHERE (w.ends_at IS NULL OR w.ends_at>?1)
         AND (w.scope='project'
              OR EXISTS(SELECT 1 FROM maintenance_monitors m WHERE m.maintenance_id=w.id))",
        [now],
        |r| r.get(0),
    )?)
}

/// Adds window `w` at `now` and returns its id. A monitor listed twice
/// counts once.
pub fn add(c: &Connection, now: Timestamp, w: &NewWindow) -> Result<Refused<i64>> {
    let added = add_with(c, now, w, |_, _| Ok(Ok((None, ()))))?;
    Ok(added.map(|(id, ())| id))
}

/// Adds window `w` at `now` as [`add`] does, and once the window passed
/// its checks runs `notice` in the same transaction, which refuses the
/// add or gives the id of the notice the window keeps with a value
/// returned beside the window's id.
pub(super) fn add_with<T>(
    c: &Connection,
    now: Timestamp,
    w: &NewWindow,
    notice: impl FnOnce(&Connection, &NewWindow) -> Result<Refused<(Option<i64>, T)>>,
) -> Result<Refused<(i64, T)>> {
    let w = &normalized(w);
    recorded(c, now, "maintenance_add", |c| {
        let project = project_of(c, &w.scope)?;
        let mut what = about(None, &w.scope, &w.when, w.note.as_ref(), project);
        if let Err(why) = checks(c, now, w)? {
            return Ok((Err(why), what));
        }
        let (notice, value) = match notice(c, w)? {
            Ok(given) => given,
            Err(why) => return Ok((Err(why), what)),
        };
        let id = insert(c, now, w, notice)?;
        what.target = Some(format!("window {id}"));
        Ok((Ok((id, value)), what))
    })
}

/// Runs `then` at `now` in a transaction once window `w` passed the
/// checks of [`add`], and adds no window. Only a refusal writes the
/// ledger row of `maintenance_add`, as no window was added; `then`
/// writes the rows of what it does.
pub(super) fn before_add<T>(
    c: &Connection,
    now: Timestamp,
    w: &NewWindow,
    then: impl FnOnce(&Connection, &NewWindow) -> Result<Refused<T>>,
) -> Result<Refused<T>> {
    let w = &normalized(w);
    ledger::recorded_as(c, |c| {
        let project = project_of(c, &w.scope)?;
        let what = about(None, &w.scope, &w.when, w.note.as_ref(), project);
        let result = match checks(c, now, w)? {
            Ok(()) => then(c, w)?,
            Err(why) => Err(why),
        };
        let entry = result.is_err().then(|| {
            let mut entry = Entry::of(Who::Cli, "maintenance_add", what);
            entry.at = now;
            entry
        });
        Ok((result, entry))
    })
}

/// `w` with its monitors in order, each once.
fn normalized(w: &NewWindow) -> NewWindow {
    NewWindow {
        scope: match &w.scope {
            Scope::Monitors(ids) => {
                let mut ids = ids.clone();
                ids.sort_unstable();
                ids.dedup();
                Scope::Monitors(ids)
            }
            Scope::Project(id) => Scope::Project(*id),
        },
        ..w.clone()
    }
}

/// The checks of a new window `w` at `now`: the limit, its monitors or
/// project, and its span or schedule.
fn checks(c: &Connection, now: Timestamp, w: &NewWindow) -> Result<Refused<()>> {
    if counted(c, now)? >= MAX_WINDOWS {
        return Ok(Err(format!(
            "a data directory holds at most {MAX_WINDOWS} maintenance windows"
        )));
    }
    Ok(scope_ok(c, &w.scope)?.and_then(|()| when_ok(&w.when, now)))
}

fn insert(c: &Connection, now: Timestamp, w: &NewWindow, notice: Option<i64>) -> Result<i64> {
    let (scope, project) = match &w.scope {
        Scope::Project(id) => ("project", Some(*id)),
        Scope::Monitors(_) => ("monitors", None),
    };
    let (from, until, cron, zone, length, cut_at) = match &w.when {
        When::Once { from, until } => (Some(*from), Some(*until), None, None, None, None),
        When::Every {
            cron,
            zone,
            length,
            cut_at,
        } => (
            None,
            None,
            Some(cron.as_str()),
            Some(zone.name()),
            Some(length.as_secs().cast_signed()),
            *cut_at,
        ),
    };
    c.execute(
        "INSERT INTO maintenance(scope,project_id,starts_at,ends_at,cron,zone,length_s,cut_at,note,notice_id,created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            scope,
            project,
            from,
            until,
            cron,
            zone,
            length,
            cut_at,
            w.note.as_ref().map(Note::as_str),
            notice,
            now
        ],
    )?;
    let id = c.last_insert_rowid();
    if let Scope::Monitors(ids) = &w.scope {
        let mut put = c.prepare(
            "INSERT OR IGNORE INTO maintenance_monitors(maintenance_id,monitor_id) VALUES(?1,?2)",
        )?;
        for monitor in ids {
            put.execute([id, *monitor])?;
        }
    }
    Ok(id)
}

/// Refuses a scope of no monitors or too many, each listed once, of a
/// monitor or project that does not exist, and of a project being
/// removed, whose monitors the removal sweep deletes.
fn scope_ok(c: &Connection, scope: &Scope) -> Result<Refused<()>> {
    let removing = |id: i64| -> Result<Option<bool>> {
        Ok(c.query_row(
            "SELECT id IN (SELECT id FROM removed_projects) FROM projects WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?)
    };
    match scope {
        Scope::Project(id) => Ok(match removing(*id)? {
            None => Err(format!("no project {id}")),
            Some(true) => Err(format!("project {id} is being removed")),
            Some(false) => Ok(()),
        }),
        Scope::Monitors(ids) => {
            if ids.is_empty() || ids.len() > MAX_MONITORS {
                return Ok(Err(format!("a window covers 1 to {MAX_MONITORS} monitors")));
            }
            for &id in ids {
                let project: Option<i64> = c
                    .query_row("SELECT project_id FROM monitors WHERE id=?1", [id], |r| {
                        r.get(0)
                    })
                    .optional()?;
                let Some(project) = project else {
                    return Ok(Err(format!("no monitor {id}")));
                };
                if removing(project)? == Some(true) {
                    return Ok(Err(format!(
                        "monitor {id} belongs to a project being removed"
                    )));
                }
            }
            Ok(Ok(()))
        }
    }
}

/// Refuses a span or a schedule a window may not have at `now`.
fn when_ok(when: &When, now: Timestamp) -> Refused<()> {
    match when {
        When::Once { from, until } => span_ok(*from, *until, now),
        When::Every {
            cron, zone, length, ..
        } => length_ok(cron, zone, *length, now),
    }
}

fn span_ok(from: Timestamp, until: Timestamp, now: Timestamp) -> Refused<()> {
    if until <= from {
        Err("a window ends after it starts".to_owned())
    } else if until <= now {
        Err(format!(
            "a window ends in the future, not at {}",
            rfc3339_ms(until)
        ))
    } else if until.saturating_sub(from) > millis(MAX_ONCE) {
        Err(format!("a one-off window lasts at most {}", span(MAX_ONCE)))
    } else if from > now.saturating_add(millis(MAX_AHEAD)) {
        Err(format!(
            "a window starts at most {} ahead, not at {}",
            span(MAX_AHEAD),
            rfc3339_ms(from)
        ))
    } else {
        Ok(())
    }
}

fn length_ok(cron: &Crontab, zone: &Zone, length: Duration, now: Timestamp) -> Refused<()> {
    if !(LENGTH.0..=LENGTH.1).contains(&length) || length.subsec_nanos() != 0 {
        return Err(format!(
            "a run of a recurring window lasts {} to {} in whole seconds",
            span(LENGTH.0),
            span(LENGTH.1)
        ));
    }
    fits(cron, zone, length, now).map_err(|o| {
        format!(
            "a run of {} is not shorter than the gap between {o}",
            span(length)
        )
    })
}

/// Moves the end of one-off window `id`, or changes the length of the
/// runs of a recurring one, and the hold of the incidents it holds with
/// it: to the end of its run in progress, or now when none is. A one-off
/// window that ended stays ended, as the alerts it held went out.
pub fn edit(c: &Connection, now: Timestamp, id: i64, change: Change) -> Result<Refused<()>> {
    recorded(c, now, "maintenance_edit", |c| {
        let (mut w, project) = match found(c, id)? {
            Ok(found) => found,
            Err(why) => return Ok((Err(why), unknown(id))),
        };
        let refused = match (&mut w.when, change) {
            (When::Once { until, .. }, _) if *until <= now => {
                Err(format!("window {id} ended at {}", rfc3339_ms(*until)))
            }
            (When::Once { from, until }, change) => {
                *until = match change {
                    Change::Until(t) => t,
                    Change::For(d) => from.saturating_add(millis(d)),
                };
                span_ok(*from, *until, now)
            }
            (When::Every { length, .. }, Change::For(d)) => {
                *length = d;
                when_ok(&w.when, now)
            }
            (When::Every { .. }, Change::Until(_)) => Err(format!(
                "window {id} is recurring, so it takes a length and no end"
            )),
        };
        let what = about(Some(id), &w.scope, &w.when, w.note.as_ref(), project);
        if let Err(why) = refused {
            return Ok((Err(why), what));
        }
        let (until, length) = match &w.when {
            When::Once { until, .. } => (Some(*until), None),
            When::Every { length, .. } => (None, Some(length.as_secs().cast_signed())),
        };
        c.execute(
            "UPDATE maintenance SET ends_at=coalesce(?2,ends_at),length_s=coalesce(?3,length_s) WHERE id=?1",
            params![id, until, length],
        )?;
        let end = w.run_at(now).map_or(now, |(_, end)| end);
        super::hold::moved(c, id, now, end)?;
        Ok((Ok(()), what))
    })
}

/// Ends one-off window `id` at `now`, or the run of recurring window `id`
/// in progress, by setting `cut_at`, and releases the alerts it holds at
/// the next sweep. A one-off window that has not begun
/// is refused, as ending it would make a span that ends before it starts,
/// and `remove` is what takes it away.
pub fn end(c: &Connection, now: Timestamp, id: i64) -> Result<Refused<()>> {
    recorded(c, now, "maintenance_end", |c| {
        let (w, project) = match found(c, id)? {
            Ok(found) => found,
            Err(why) => return Ok((Err(why), unknown(id))),
        };
        let mut what = about(Some(id), &w.scope, &w.when, w.note.as_ref(), project);
        let sql = match &w.when {
            When::Once { from, .. } if now <= *from => Err(format!(
                "window {id} starts at {}, so it is removed rather than ended",
                rfc3339_ms(*from)
            )),
            When::Once { until, .. } if *until <= now => {
                Err(format!("window {id} ended at {}", rfc3339_ms(*until)))
            }
            When::Once { .. } => Ok("UPDATE maintenance SET ends_at=?2 WHERE id=?1"),
            When::Every { .. } if w.run_at(now).is_none() => {
                Err(format!("window {id} has no run in progress"))
            }
            When::Every { .. } => Ok("UPDATE maintenance SET cut_at=?2 WHERE id=?1"),
        };
        match sql {
            Err(why) => Ok((Err(why), what)),
            Ok(sql) => {
                c.execute(sql, params![id, now])?;
                super::hold::moved(c, id, now, now)?;
                what.summary = format!("ended at {}, {}", rfc3339_ms(now), what.summary);
                Ok((Ok(()), what))
            }
        }
    })
}

/// Deletes window `id`, also one whose row cannot be read, which its
/// ledger row names only by its id, and releases the alerts it holds at
/// the next sweep.
pub fn remove(c: &Connection, now: Timestamp, id: i64) -> Result<Refused<()>> {
    remove_with(c, now, id, |_| Ok(Ok(())))
}

/// Deletes window `id` as [`remove`] does, once `first` ran in the same
/// transaction and did not refuse, and gives what `first` gave.
pub(super) fn remove_with<T>(
    c: &Connection,
    now: Timestamp,
    id: i64,
    first: impl FnOnce(&Connection) -> Result<Refused<T>>,
) -> Result<Refused<T>> {
    recorded(c, now, "maintenance_remove", |c| {
        let what = match stored(c, id)? {
            Stored::Missing => {
                return Ok((Err(format!("no maintenance window {id}")), unknown(id)));
            }
            Stored::Unreadable => unknown(id),
            Stored::Found(w) => {
                let project = project_of(c, &w.scope)?;
                about(Some(id), &w.scope, &w.when, w.note.as_ref(), project)
            }
        };
        let given = match first(c)? {
            Ok(given) => given,
            Err(why) => return Ok((Err(why), what)),
        };
        c.execute("DELETE FROM maintenance WHERE id=?1", [id])?;
        super::hold::moved(c, id, now, now)?;
        Ok((Ok(given), what))
    })
}

/// Window `id`, or `None` when there is none.
pub fn window(c: &Connection, id: i64) -> Result<Option<Window>> {
    match stored(c, id)? {
        Stored::Missing => Ok(None),
        Stored::Unreadable => bail!("the stored maintenance window {id} cannot be read"),
        Stored::Found(w) => Ok(Some(w)),
    }
}

/// The windows that cover monitor `monitor` at `at`: those of its project
/// and those that list it, but no one-off window that ended by then, which
/// the sweep keeps 30 days. A row that cannot be read holds nothing, and is
/// reported.
pub(super) fn covering(c: &Connection, monitor: i64, at: Timestamp) -> Result<Vec<Window>> {
    let ids: Vec<i64> = c
        .prepare_cached(
            "SELECT id FROM maintenance WHERE project_id=(SELECT project_id FROM monitors WHERE id=?1)
               AND (ends_at IS NULL OR ends_at>?2)
             UNION SELECT w.id FROM maintenance_monitors l JOIN maintenance w ON w.id=l.maintenance_id
               WHERE l.monitor_id=?1 AND (w.ends_at IS NULL OR w.ends_at>?2)",
        )?
        .query_map(params![monitor, at], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut windows = Vec::with_capacity(ids.len());
    for id in ids {
        match stored(c, id)? {
            Stored::Found(w) => windows.push(w),
            Stored::Missing => {}
            Stored::Unreadable => crate::self_report::warn(
                "monitor",
                format!("the stored maintenance window {id} cannot be read, so it holds no alert"),
            ),
        }
    }
    Ok(windows)
}

/// A window's row as [`stored`] reads it.
pub(super) enum Stored {
    Missing,
    /// A column holds what no window may, as only a hand-written row can.
    Unreadable,
    Found(Window),
}

pub(super) fn stored(c: &Connection, id: i64) -> Result<Stored> {
    let row = c
        .query_row(
            "SELECT scope,project_id,starts_at,ends_at,cron,zone,length_s,cut_at,note,notice_id
             FROM maintenance WHERE id=?1",
            [id],
            |r| Ok(read(r)),
        )
        .optional()?;
    let Some(row) = row else {
        return Ok(Stored::Missing);
    };
    let Some((scope, when, note, notice)) = row else {
        return Ok(Stored::Unreadable);
    };
    let scope = match scope {
        Some(project) => Scope::Project(project),
        None => Scope::Monitors(
            c.prepare(
                "SELECT monitor_id FROM maintenance_monitors WHERE maintenance_id=?1 ORDER BY monitor_id",
            )?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?,
        ),
    };
    Ok(Stored::Found(Window {
        id,
        scope,
        when,
        note,
        notice,
    }))
}

/// A stored row as its parts, with the project of a window of scope
/// `project`, or `None` when a column holds what no window may, of the
/// wrong type too, as SQLite keeps any type in any column.
type Parts = (Option<i64>, When, Option<Note>, Option<i64>);

fn read(r: &Row<'_>) -> Option<Parts> {
    let scope: String = r.get(0).ok()?;
    let project: Option<i64> = r.get(1).ok()?;
    let once: (Option<i64>, Option<i64>) = (r.get(2).ok()?, r.get(3).ok()?);
    let every: (Option<String>, Option<String>, Option<i64>) =
        (r.get(4).ok()?, r.get(5).ok()?, r.get(6).ok()?);
    let cut_at: Option<i64> = r.get(7).ok()?;
    let note: Option<String> = r.get(8).ok()?;
    let notice: Option<i64> = r.get(9).ok()?;
    let when = match (once, every) {
        ((Some(from), Some(until)), (None, None, None)) => Some(When::Once { from, until }),
        ((None, None), (Some(cron), Some(zone), Some(length))) => {
            recurring(&cron, &zone, length, cut_at)
        }
        _ => None,
    };
    let note = note.map(|n| Note::parse(&n)).transpose().ok()?;
    let scope_ok = (scope == "project") == project.is_some();
    when.filter(|_| scope_ok)
        .map(|when| (project, when, note, notice))
}

fn recurring(cron: &str, zone: &str, length_s: i64, cut_at: Option<i64>) -> Option<When> {
    Some(When::Every {
        cron: Crontab::parse(cron)?,
        zone: Zone::parse(zone)?,
        length: Duration::from_secs(u64::try_from(length_s).ok()?),
        cut_at,
    })
}

/// Window `id` with the slug of the project its ledger rows name, or why
/// a change of it is refused: there is none, or its row cannot be read,
/// which only `remove` takes.
fn found(c: &Connection, id: i64) -> Result<Refused<(Window, Option<String>)>> {
    let w = match stored(c, id)? {
        Stored::Missing => return Ok(Err(format!("no maintenance window {id}"))),
        Stored::Unreadable => {
            return Ok(Err(format!(
                "window {id} cannot be read, so remove it with davy maintenance remove {id}"
            )));
        }
        Stored::Found(w) => w,
    };
    let project = project_of(c, &w.scope)?;
    Ok(Ok((w, project)))
}

/// The slug of the project a window's ledger rows name: its own, or the
/// one all its monitors belong to.
pub(super) fn project_of(c: &Connection, scope: &Scope) -> Result<Option<String>> {
    let slug = |sql: &str, id: i64| -> Result<Option<String>> {
        Ok(c.query_row(sql, [id], |r| r.get(0)).optional()?)
    };
    match scope {
        Scope::Project(id) => slug("SELECT slug FROM projects WHERE id=?1", *id),
        Scope::Monitors(ids) => {
            let mut slugs = Vec::new();
            for id in ids.iter().take(MAX_MONITORS) {
                let s = slug(
                    "SELECT p.slug FROM monitors m JOIN projects p ON p.id=m.project_id WHERE m.id=?1",
                    *id,
                )?;
                if !slugs.contains(&s) {
                    slugs.push(s);
                }
            }
            Ok(match &slugs[..] {
                [one] => one.clone(),
                _ => None,
            })
        }
    }
}

/// What a change of window `id` was, for its ledger row, such as
/// `cron 0 3 * * SUN Europe/Prague for 1h, project shop, note "db upgrade"`,
/// the note cut to 40 characters.
fn about(
    id: Option<i64>,
    scope: &Scope,
    when: &When,
    note: Option<&Note>,
    project: Option<String>,
) -> What {
    let covers = match (scope, &project) {
        (Scope::Project(_), Some(slug)) => format!("project {slug}"),
        (Scope::Project(id), None) => format!("project {id}"),
        (Scope::Monitors(ids), _) => format!("monitors {}", named(ids)),
    };
    What {
        project,
        target: id.map(|id| format!("window {id}")),
        summary: match note {
            Some(note) => format!("{when}, {covers}, note {}", quoted(note.as_str())),
            None => format!("{when}, {covers}"),
        },
        ..What::default()
    }
}

fn unknown(id: i64) -> What {
    What {
        target: Some(format!("window {id}")),
        summary: format!("window {id}"),
        ..What::default()
    }
}

/// Deletes up to 100 windows of listed monitors with none left, and up to
/// 100 one-off windows that ended more than 30 days before `at`. The
/// table holds about 100 windows, so neither needs an index of its own.
pub(super) fn sweep(c: &Connection, at: Timestamp) -> Result<()> {
    c.execute(
        "DELETE FROM maintenance WHERE id IN (SELECT w.id FROM maintenance w WHERE w.scope='monitors'
         AND NOT EXISTS(SELECT 1 FROM maintenance_monitors m WHERE m.maintenance_id=w.id) LIMIT ?1)",
        [SWEPT],
    )?;
    c.execute(
        "DELETE FROM maintenance WHERE id IN (SELECT id FROM maintenance WHERE ends_at<?1 LIMIT ?2)",
        params![at.saturating_sub(KEPT_MS), SWEPT],
    )?;
    Ok(())
}
