//! What a report reads from the database for the forecast, per project.

use crate::{retention, usage::forecast};
use anyhow::Result;
use jiff::civil::Date;
use rusqlite::Connection;

/// What each project received and keeps of errors, error events received
/// from `from` on.
pub(super) fn errors(
    c: &Connection,
    from: Date,
    kept: &[(i64, retention::Retention)],
) -> Result<Vec<forecast::ProjectErrors>> {
    let daily = super::super::errors_since(c, from)?;
    let stored = super::super::stored::events(c)?;
    Ok(kept
        .iter()
        .filter_map(|(id, k)| {
            let rows: Vec<_> = daily.iter().filter(|d| d.project == *id).collect();
            let row = rows.first()?;
            Some(forecast::ProjectErrors {
                slug: k.project.clone(),
                created: row.created,
                first: row.first,
                daily: rows.iter().map(|d| (d.day, d.count)).collect(),
                stored: stored.get(id).copied().unwrap_or(0),
                days: k.errors.days.get(),
            })
        })
        .collect())
}

/// Raw bytes per index day of every project, from [`forecast::LOOK_BACK`]
/// days or `longest` days before `today` on, the more, oldest first.
pub(super) fn raw_days(
    c: &Connection,
    today: Date,
    kept: &[(i64, retention::Retention)],
    longest: u32,
) -> Result<Vec<forecast::RawDay>> {
    let back = forecast::LOOK_BACK.max(i64::from(longest));
    let from = jiff::Span::new()
        .try_days(back)
        .ok()
        .and_then(|span| today.checked_sub(span).ok())
        .unwrap_or(Date::MIN);
    let mut out: Vec<forecast::RawDay> = Vec::new();
    for (day, id, bytes, cut) in super::super::stored::since(c, from)? {
        let Some((_, k)) = kept.iter().find(|(i, _)| *i == id) else {
            continue;
        };
        let row = (k.project.clone(), bytes, cut);
        match out.last_mut() {
            Some(last) if last.day == day => last.projects.push(row),
            _ => out.push(forecast::RawDay {
                day,
                projects: vec![row],
            }),
        }
    }
    Ok(out)
}

/// What the trace part of the forecast reads from the database: the
/// spans counted per index day from [`forecast::LOOK_BACK`] days before
/// `today` on, and the longest trace retention of any project, the
/// server's `default` without a project. `None` on a server without
/// `--unstable-traces`, whose `default` is `None`.
pub(super) fn traces(
    c: &Connection,
    today: Date,
    kept: &[(i64, retention::Retention)],
    default: Option<retention::Days>,
) -> Result<Option<(Vec<forecast::TraceDay>, u32)>> {
    let Some(default) = default else {
        return Ok(None);
    };
    let from = today.checked_sub(jiff::Span::new().days(forecast::LOOK_BACK))?;
    let longest = kept
        .iter()
        .filter_map(|(_, k)| k.traces.as_ref().map(|t| t.days.get()))
        .max()
        .unwrap_or(default.get());
    Ok(Some((super::super::stored::trace_days(c, from)?, longest)))
}
