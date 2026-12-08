//! The 90 day bars of a component and its uptime. Each day comes from
//! its stored row, or from the same fold the sweep stores when it has no
//! row yet: today, yesterday until it is rolled, a day marked to roll
//! again, and the days a component with history takes in before the
//! sweep reaches them. A missing row is never read as up.

use super::notices::Declared;
use crate::status::{Component, DAY_MS, Day, Effect, rollup};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};

/// Days of bars a component shows, today included.
pub const DAYS: i64 = 90;

/// The letter of a day's bar, from the best to the worst, as "The bar of
/// a day" in `docs/design.md` names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Letter {
    /// Nothing seen and nothing declared.
    Nothing,
    Up,
    Maintenance,
    Minor,
    Major,
}

impl Letter {
    #[must_use]
    pub fn as_char(self) -> char {
        match self {
            Self::Nothing => 'n',
            Self::Up => 'u',
            Self::Maintenance => 'w',
            Self::Minor => 'm',
            Self::Major => 'M',
        }
    }
}

/// One day of a component, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Parts {
    /// The part of the day that counts: the whole day, the part of today
    /// that has passed, or 0 before the component's history starts.
    pub length_ms: i64,
    pub unseen_ms: i64,
    /// Measured down time, the part inside maintenance included.
    pub down_ms: i64,
    pub maint_ms: i64,
    pub maint_down_ms: i64,
}

/// One day's bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub day: Day,
    pub letter: Letter,
    pub parts: Parts,
}

impl Bar {
    fn nothing(day: Day) -> Self {
        Self {
            day,
            letter: Letter::Nothing,
            parts: Parts::default(),
        }
    }

    /// The measured down minutes, rounded up, 0 for a day with nothing
    /// seen.
    #[must_use]
    pub fn down_min(&self) -> i64 {
        if self.letter == Letter::Nothing {
            return 0;
        }
        (self.parts.down_ms + 59_999).div_euclid(60_000)
    }
}

/// Bars of nothing from `first` on, for a component whose monitor shows
/// nothing.
pub(super) fn nothing(first: Day) -> Vec<Bar> {
    (first.0..first.0 + DAYS)
        .map(|d| Bar::nothing(Day(d)))
        .collect()
}

/// The letter of a day from its parts and the worst letter its declared
/// effects give: `M` when down outside maintenance is 1% or more of the
/// seen time outside maintenance, `m` when it is above 0, `w` when
/// maintenance is, `u` otherwise, and `n` when nothing was seen.
#[must_use]
pub fn letter(p: &Parts, declared: Letter) -> Letter {
    let seen = p.length_ms - p.unseen_ms;
    let out = p.down_ms - p.maint_down_ms;
    let measured = if seen <= 0 {
        Letter::Nothing
    } else if out > 0 && out.saturating_mul(100) >= seen - p.maint_ms {
        Letter::Major
    } else if out > 0 {
        Letter::Minor
    } else if p.maint_ms > 0 {
        Letter::Maintenance
    } else {
        Letter::Up
    };
    measured.max(declared)
}

/// Hundredths of a percent of the seen time outside maintenance that was
/// not down, rounded down, so 99.999% shows as 99.99 and never as 100.00.
/// `None` when nothing was seen. Declared effects color a day but change
/// no percentage, as a measured number stays measured.
#[must_use]
pub fn uptime(bars: &[Bar]) -> Option<i64> {
    let (seen, down) = bars.iter().fold((0_i64, 0_i64), |(seen, down), b| {
        let p = &b.parts;
        (
            seen + (p.length_ms - p.unseen_ms - p.maint_ms),
            down + (p.down_ms - p.maint_down_ms),
        )
    });
    (seen > 0).then(|| 10_000 * (seen - down).max(0) / seen)
}

/// The bars of component `comp` from `first` to the day of `now`, with
/// the effects its page's incidents declare of it, the days without a
/// row folded through `folds`. With `whole`, for a monitor whose checks
/// are being deleted, each such day is read whole.
pub(super) fn bars(
    c: &Connection,
    comp: &Component,
    first: Day,
    now: i64,
    declared: &[&Declared],
    folds: &mut rollup::Folds,
    whole: bool,
) -> Result<Vec<Bar>> {
    let today = Day::of(now);
    let pairs = |sql: &str, id: i64| -> Result<HashMap<i64, (i64, i64)>> {
        let mut q = c.prepare(sql)?;
        let rows = q.query_map(params![id, first.0, today.0], |r| {
            Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let rows = pairs(
        "SELECT day, unseen_ms, down_ms FROM status_daily
         WHERE monitor_id=?1 AND day BETWEEN ?2 AND ?3",
        comp.monitor,
    )?;
    let maint = pairs(
        "SELECT day, maint_ms, maint_down_ms FROM status_component_daily
         WHERE component_id=?1 AND day BETWEEN ?2 AND ?3",
        comp.id,
    )?;
    // A mark on a day older than the checks kept is dropped by the next
    // sweep, which keeps that day's row, so the row is what the day shows.
    let marked: HashSet<i64> = c
        .prepare("SELECT day FROM status_reroll WHERE monitor_id=?1 AND day>=?2")?
        .query_map(
            params![comp.monitor, first.0.max(rollup::kept_day(now).0)],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(usize::try_from(DAYS)?);
    for d in first.0..=today.0 {
        let day = Day(d);
        if day < comp.history_from {
            out.push(Bar::nothing(day));
            continue;
        }
        let parts = match rows.get(&d) {
            Some(&(unseen_ms, down_ms)) if day < today && !marked.contains(&d) => {
                let (maint_ms, maint_down_ms) = maint.get(&d).copied().unwrap_or_default();
                Parts {
                    length_ms: DAY_MS,
                    unseen_ms,
                    down_ms,
                    maint_ms,
                    maint_down_ms,
                }
            }
            _ => live(c, comp, day, now, folds, whole)?,
        };
        let worst = worst_declared(declared, day, now);
        out.push(Bar {
            day,
            letter: letter(&parts, worst),
            parts,
        });
    }
    Ok(out)
}

/// Day `day` of component `comp` from the fold, as the sweep would store
/// it, counted up to `now`.
fn live(
    c: &Connection,
    comp: &Component,
    day: Day,
    now: i64,
    folds: &mut rollup::Folds,
    whole: bool,
) -> Result<Parts> {
    let r = folds.read(c, comp.monitor, day, now, whole)?;
    let mine = r.components.iter().find(|d| d.component == comp.id);
    Ok(Parts {
        length_ms: (day.end().min(now) - day.start()).max(0),
        unseen_ms: r.unseen_ms,
        down_ms: r.down_ms,
        maint_ms: mine.map_or(0, |d| d.maint_ms),
        maint_down_ms: mine.map_or(0, |d| d.maint_down_ms),
    })
}

/// The worst letter an incident declares of a component on day `day`:
/// its worst effect on any part of the day it was open, an open incident
/// counting to `now`.
fn worst_declared(declared: &[&Declared], day: Day, now: i64) -> Letter {
    declared
        .iter()
        .filter(|d| d.from < day.end() && d.until.unwrap_or(now) > day.start())
        .map(|d| match d.effect {
            Effect::PartialOutage | Effect::MajorOutage => Letter::Major,
            Effect::DegradedPerformance => Letter::Minor,
            Effect::UnderMaintenance => Letter::Nothing,
        })
        .max()
        .unwrap_or(Letter::Nothing)
}
