//! The doctor check `quotas`: each project at or past a daily quota today,
//! which ingest refuses until midnight UTC. A project near its quota is
//! left to the warn alert. A project with its traces off is named with
//! what it refused today, as its spans are answered as taken and leave
//! no other trace.

use super::{Check, Status, not_ok, ok, sh};
use crate::{
    quota::{self, status},
    usage,
};
use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;

const NAME: &str = "quotas";

/// The quotas of the data directory `data`, which `d` names for a shell,
/// against what each project stored today at `now_ns`.
pub(super) fn quotas(data: &Path, d: &str, now_ns: i64) -> Check {
    if !data.join(crate::store::DB_FILE).exists() {
        return check(&[], d);
    }
    match crate::query::open(data).and_then(|c| read(&c, now_ns)) {
        Ok(projects) => check(&projects, d),
        Err(e) => not_ok(
            NAME,
            Status::Warn,
            format!("the quotas were not read: {e:#}"),
            format!("make {d} readable by the user doctor runs as"),
        ),
    }
}

/// Each project with a quota of its own, past the default span or metric
/// quota or with its traces off, by slug.
fn read(c: &Connection, now_ns: i64) -> Result<Vec<(String, status::Status)>> {
    let mut all = status::all(c, now_ns)?;
    let mut q = c.prepare("SELECT id, slug FROM projects ORDER BY slug")?;
    let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, slug) = row?;
        if let Some(s) = all
            .remove(&id)
            .filter(|s| s.settings.has_quota() || s.refusing(2) || s.refusing(3) || s.traces_off())
        {
            out.push((slug, s));
        }
    }
    Ok(out)
}

/// A warning naming each quota reached, else how many projects have one,
/// and each project with its traces off.
fn check(projects: &[(String, status::Status)], d: &str) -> Check {
    let off: Vec<String> = projects
        .iter()
        .filter(|(_, s)| s.traces_off())
        .map(|(slug, s)| {
            let [spans, requests] = s.traces_off;
            format!("{slug} has traces off, refused {spans} spans and {requests} requests today")
        })
        .collect();
    let noted = |text: String| {
        if off.is_empty() {
            text
        } else {
            format!("{text}; {}", off.join("; "))
        }
    };
    let quotas = projects
        .iter()
        .filter(|(_, s)| s.settings.has_quota() || s.refusing(2) || s.refusing(3))
        .count();
    let mut reached = Vec::new();
    let mut fix = None;
    for (slug, s) in projects {
        for (i, signal) in quota::CAPPED.into_iter().enumerate() {
            let Some(cap) = s.cap(i).filter(|cap| s.today[i] >= *cap) else {
                continue;
            };
            let logs = signal == usage::Signal::Logs;
            let (flag, value) = match signal {
                usage::Signal::Logs => ("logs", "SIZE"),
                usage::Signal::Spans => ("spans", "N"),
                usage::Signal::Metrics => ("metrics", "N"),
                _ => ("errors", "N"),
            };
            let shown = |n: u64| if logs { usage::human(n) } else { n.to_string() };
            reached.push(format!(
                "{slug} used {} of its {} {flag} quota today ({}%)",
                shown(s.today[i]),
                shown(cap),
                status::percent(s.today[i], cap),
            ));
            fix.get_or_insert_with(|| {
                format!(
                    "davy project quota {} --data {d} --{flag} {value}",
                    sh(slug)
                )
            });
        }
    }
    if let Some(fix) = fix {
        let detail = format!(
            "{}; ingest refuses it until midnight UTC",
            reached.join("; ")
        );
        return not_ok(NAME, Status::Warn, noted(detail), fix);
    }
    let detail = match quotas {
        0 => "no project has a quota".to_owned(),
        1 => "1 project has a quota, not reached today".to_owned(),
        n => format!("{n} projects have a quota, none reached today"),
    };
    ok(NAME, noted(detail))
}

#[cfg(test)]
#[path = "doctor_quota_tests.rs"]
mod tests;
