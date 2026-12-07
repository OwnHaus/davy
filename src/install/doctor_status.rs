//! The doctor check `status rollup`: whether the daily rollup of the
//! monitors behind status page components keeps up. A rollup that lags
//! holds back the deletes of checks and incidents, so the store grows
//! while it lags. Without a component the check is left out.

use super::{Check, Status, not_ok, ok};
use crate::status::{DAY_MS, Day, rollup};
use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;

const NAME: &str = "status rollup";
/// How far back the oldest day still to roll may start before the check
/// warns: a day past the 30 days checks are kept.
const LAG_MS: i64 = 31 * DAY_MS;

/// The check of the data directory `data` at `now_ms`, `None` when no
/// status page has a component or the store is not made yet.
pub(super) fn status(data: &Path, now_ms: i64) -> Option<Check> {
    if !data.join(crate::store::DB_FILE).exists() {
        return None;
    }
    match crate::query::open(data).and_then(|c| read(&c, now_ms)) {
        Ok(check) => check,
        Err(e) => Some(not_ok(
            NAME,
            Status::Warn,
            format!("the status rollup was not read: {e:#}"),
            "run doctor again as the user davy serve runs as",
        )),
    }
}

/// The check of store `c` at `now_ms`, `None` without a component.
fn read(c: &Connection, now_ms: i64) -> Result<Option<Check>> {
    // A store older than migration 34 has no table to read.
    let components: i64 = c.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE name='status_components'",
        [],
        |r| r.get(0),
    )?;
    if components == 0 {
        return Ok(None);
    }
    let any: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM status_components)", [], |r| {
        r.get(0)
    })?;
    if !any {
        return Ok(None);
    }
    Ok(Some(check(rollup::oldest_due(c, now_ms)?, now_ms)))
}

/// The check for `oldest`, the oldest day still to roll at `now_ms`.
fn check(oldest: Option<Day>, now_ms: i64) -> Check {
    match oldest {
        Some(day) if day.start() < now_ms - LAG_MS => not_ok(
            NAME,
            Status::Warn,
            format!(
                "the oldest day still to roll is {}, {} days back, so checks and \
                 incidents older than 30 days are kept until it is rolled",
                day.date(),
                Day::of(now_ms).0 - day.0
            ),
            "keep davy serve running; its sweep rolls the oldest days first",
        ),
        Some(day) => ok(NAME, format!("rolling from {}", day.date())),
        None => ok(NAME, "every closed day is rolled"),
    }
}

#[cfg(test)]
#[path = "doctor_status_tests.rs"]
mod tests;
