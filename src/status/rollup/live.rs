//! The folds the status cache keeps between rebuilds. Of today, and of
//! yesterday until its row exists, it keeps what the fold needs of each
//! monitor's checks, and feeds it only the checks stored since the last
//! pass, so a rebuild reads a few rows per monitor, not a day of them.
//! The rest of what a fold reads, the monitor's row, its intervals, its
//! incidents and its components' windows, is a few rows read again each
//! time, so a change to any of them shows at the next rebuild.

use super::{Day, Rolled, Seen, checks, fold_seen, frame};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, hash_map::Entry};

/// The folds of one pass after another. [`Folds::feed`] starts each pass,
/// and every fold of the pass reads the store as the feed read it.
#[derive(Debug, Default)]
pub struct Folds {
    /// What is kept of each monitor's day, by `(monitor, day)`.
    days: HashMap<(i64, i64), Kept>,
    /// The folds made in this pass, by `(monitor, day)`, so the components
    /// and pages that show a monitor share its fold.
    made: HashMap<(i64, i64), Rolled>,
    /// The newest check fed.
    mark: Mark,
    /// The check rows read, for the tests of the bound.
    rows: u64,
}

/// The newest check fed, `(rowid, monitor, at)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mark {
    /// None yet: the next feed only finds where the checks end.
    #[default]
    Unread,
    /// The table had no check.
    Empty,
    At(i64, i64, i64),
}

/// A monitor's day as last read, with what its checks were judged by. A
/// fold whose monitor row or intervals differ reads the day again.
#[derive(Debug)]
struct Kept {
    created_at: i64,
    http: bool,
    every: Vec<(i64, i64)>,
    seen: Seen,
}

impl Folds {
    /// Starts a pass at `now`: forgets the folds of the last one and the
    /// days before yesterday, and feeds each kept day the checks stored
    /// since the last feed. A check's rowid is one past the largest, so a
    /// newer check has a larger one, unless the newest check was deleted
    /// and its rowid taken again: when the mark's row is not as it was,
    /// every day is read again.
    pub fn feed(&mut self, c: &Connection, now: i64) -> Result<()> {
        self.made.clear();
        let today = Day::of(now).0;
        self.days
            .retain(|(_, day), _| (today - 1..=today).contains(day));
        let from = match self.mark {
            Mark::Empty => 0,
            Mark::At(rowid, monitor, at) if same(c, rowid, monitor, at)? => rowid,
            Mark::At(..) | Mark::Unread => {
                self.days.clear();
                self.mark = newest(c)?;
                return Ok(());
            }
        };
        let mut q = c.prepare_cached(
            "SELECT rowid, monitor_id, at FROM checks WHERE rowid>?1 ORDER BY rowid",
        )?;
        let mut rows = q.query([from])?;
        while let Some(r) = rows.next()? {
            let (rowid, monitor, at) = (r.get(0)?, r.get(1)?, r.get(2)?);
            self.rows += 1;
            self.mark = Mark::At(rowid, monitor, at);
            if let Entry::Occupied(mut e) = self.days.entry((monitor, Day::of(at).0)) {
                let k = e.get_mut();
                if !k.seen.feed(at, &k.every) {
                    e.remove();
                }
            }
        }
        Ok(())
    }

    /// The fold of day `day` of monitor `monitor` at `now`, as
    /// [`super::read`] gives it. With `whole`, for a monitor whose checks
    /// are being deleted, the day is read whole and not kept.
    pub fn read(
        &mut self,
        c: &Connection,
        monitor: i64,
        day: Day,
        now: i64,
        whole: bool,
    ) -> Result<Rolled> {
        let key = (monitor, day.0);
        if let Some(r) = self.made.get(&key) {
            return Ok(r.clone());
        }
        let i = frame(c, monitor, day, now)?;
        let today = Day::of(now).0;
        let keep = !whole && (today - 1..=today).contains(&day.0);
        let r = match self.days.get(&key) {
            Some(k)
                if keep
                    && k.created_at == i.created_at
                    && k.http == i.http
                    && k.every == i.every =>
            {
                fold_seen(&i, &k.seen)
            }
            _ => {
                let checks = checks(c, monitor, day)?;
                self.rows += u64::try_from(checks.len())?;
                let seen = Seen::of(&checks, &i.every);
                let r = fold_seen(&i, &seen);
                if keep {
                    let k = Kept {
                        created_at: i.created_at,
                        http: i.http,
                        every: i.every,
                        seen,
                    };
                    self.days.insert(key, k);
                } else {
                    self.days.remove(&key);
                }
                r
            }
        };
        self.made.insert(key, r.clone());
        Ok(r)
    }

    /// How many check rows the feeds and folds have read.
    #[must_use]
    pub fn rows(&self) -> u64 {
        self.rows
    }
}

/// Whether the check of rowid `rowid` is still that of `monitor` at `at`.
fn same(c: &Connection, rowid: i64, monitor: i64, at: i64) -> Result<bool> {
    let row: Option<(i64, i64)> = c
        .prepare_cached("SELECT monitor_id, at FROM checks WHERE rowid=?1")?
        .query_row([rowid], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(row == Some((monitor, at)))
}

/// The newest check stored.
fn newest(c: &Connection) -> Result<Mark> {
    let row: Option<(i64, i64, i64)> = c
        .prepare_cached("SELECT rowid, monitor_id, at FROM checks ORDER BY rowid DESC LIMIT 1")?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    Ok(row.map_or(Mark::Empty, |(rowid, monitor, at)| {
        Mark::At(rowid, monitor, at)
    }))
}
