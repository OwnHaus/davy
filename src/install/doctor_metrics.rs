//! The doctor check `metrics`: the day directories of the metric store as
//! the check `logs` reads those of logs, whether `streams.bin` reads,
//! every cold metric block's checksum, and the projects at their series
//! cap today. See "Retention, cold tier, backup and removal" under
//! "Metrics" in docs/design.md.

use super::{Check, Status, cold::plural, not_ok, ok, worse};
use crate::{
    logs::store::cold::Verified,
    metrics::{cap_store, cold, cumulative::saved},
};
use anyhow::Result;
use jiff::civil::Date;
use rusqlite::{Connection, params};
use std::path::Path;

const NAME: &str = "metrics";

/// The check for the data directory `data`, which `d` names for a shell,
/// with `today` the UTC day still open.
pub(super) fn metrics(data: &Path, d: &str, today: Date) -> Check {
    let root = crate::metrics::writer::dir(data);
    if !root.is_dir() {
        return ok(NAME, "no metric is stored yet");
    }
    let mut found = Found::default();
    found.strays(&root);
    found.streams(&root);
    found.cold(&root);
    if data.join(crate::store::DB_FILE).exists() {
        match crate::query::open(data).and_then(|c| capped(&c, today)) {
            Ok(slugs) => found.capped(&slugs, d),
            Err(e) => found.warn(
                format!("the series of today were not read: {e:#}"),
                format!("make {d} readable by the user doctor runs as"),
            ),
        }
    }
    found.check()
}

/// What the check found: a status, the facts, and a fix for each warning.
struct Found {
    status: Status,
    said: Vec<String>,
    fixes: Vec<String>,
}

impl Default for Found {
    fn default() -> Self {
        Self {
            status: Status::Ok,
            said: Vec::new(),
            fixes: Vec::new(),
        }
    }
}

impl Found {
    fn warn(&mut self, said: String, fix: String) {
        self.status = worse(self.status, Status::Warn);
        self.said.push(said);
        self.fixes.push(fix);
    }

    fn check(self) -> Check {
        let detail = self.said.join("; ");
        if self.fixes.is_empty() {
            ok(NAME, detail)
        } else {
            not_ok(NAME, self.status, detail, self.fixes.join("; "))
        }
    }

    /// The entries named like a day that are not a day's directory.
    fn strays(&mut self, root: &Path) {
        let r = super::sh(&root.to_string_lossy());
        match crate::logs::store::strays(root) {
            Err(e) => self.warn(
                format!("{e:#}"),
                format!("make {r} readable by the user Davy runs as"),
            ),
            Ok(strays) if strays.is_empty() => self
                .said
                .push("every day of metrics is a directory of its own".to_owned()),
            Ok(strays) => {
                let each: Vec<String> = strays
                    .iter()
                    .map(|s| format!("{:?} {}", s.name, s.why))
                    .collect();
                self.warn(
                    format!("not read, written or deleted: {}", each.join("; ")),
                    format!("move each out of {r}, or put the day's own directory in its place"),
                );
            }
        }
    }

    /// Whether `streams.bin`, when there is one, reads whole. A start
    /// that cannot read it takes every cumulative stream anew. An empty
    /// one is what a start that read it and could not remove it leaves:
    /// no warning, the streams start anew either way.
    fn streams(&mut self, root: &Path) {
        let file = saved::file(root);
        let mut bytes = Vec::new();
        let read = crate::logs::store::cold::stub::open_regular(&file)
            .and_then(|mut f| Ok(std::io::Read::read_to_end(&mut f, &mut bytes)?));
        match read {
            Ok(_) => {}
            Err(e) if crate::logs::store::cold::source::missing(&e) => return,
            Err(e) => return self.unread(&file, &e),
        }
        if bytes.is_empty() {
            return self.said.push(
                "streams.bin is empty, so the next start takes each cumulative stream anew"
                    .to_owned(),
            );
        }
        match saved::saved_at(&bytes) {
            Ok(_) => self.said.push("streams.bin reads".to_owned()),
            Err(e) => self.unread(&file, &e),
        }
    }

    fn unread(&mut self, file: &Path, e: &anyhow::Error) {
        let f = super::sh(&file.to_string_lossy());
        self.warn(
            format!(
                "{f} does not read, so the next start takes each cumulative stream anew: {e:#}"
            ),
            format!("remove {f}, or make it readable by the user Davy runs as"),
        );
    }

    /// Every cold block's checksum, as the check `traces` reads cold span
    /// files.
    fn cold(&mut self, root: &Path) {
        let (hours, minutes) = match cold::verify(root) {
            Ok(v) => v,
            Err(e) => {
                let r = super::sh(&root.to_string_lossy());
                return self.warn(
                    format!("cold metric files not read: {e:#}"),
                    format!("make {r} readable by the user doctor runs as"),
                );
            }
        };
        for (v, what) in [(&hours, "hour"), (&minutes, "minute")] {
            self.verified(v, what);
        }
    }

    fn verified(&mut self, v: &Verified, what: &str) {
        if v.files == 0 {
            return;
        }
        let blocks = plural(v.blocks, "cold block", "cold blocks");
        let files = plural(v.files, &format!("{what} file"), &format!("{what} files"));
        let remote = if v.remote > 0 {
            format!(
                ", {} in the object store",
                plural(v.remote, "file", "files")
            )
        } else {
            String::new()
        };
        if v.bad_count == 0 {
            let said = format!("{blocks} in {files}{remote}, every checksum matches");
            return self.said.push(said);
        }
        let more = if v.bad_count > v.bad.len() as u64 {
            "; and more"
        } else {
            ""
        };
        let bad = plural(v.bad_count, "file or block", "files or blocks");
        self.warn(
            format!(
                "{blocks} in {files}{remote}, {bad} failed the check, and a metric read skips each and counts it: {}{more}",
                v.bad.join("; ")
            ),
            "restore each file named from a backup, or delete it to drop its metrics".to_owned(),
        );
    }

    /// Names the projects at their series cap today.
    fn capped(&mut self, slugs: &[String], d: &str) {
        if slugs.is_empty() {
            return self
                .said
                .push("no project is at its series cap today".to_owned());
        }
        self.warn(
            format!(
                "at the series cap today, so new series fold into their overflow series: {}",
                slugs.join(", ")
            ),
            format!("davy project quota SLUG --data {d} --metric-series N raises a project's cap"),
        );
    }
}

/// The slugs of the projects whose series today reached their cap, or
/// that folded a series today.
fn capped(c: &Connection, today: Date) -> Result<Vec<String>> {
    let default = i64::from(cap_store::default(c)?);
    let mut q = c.prepare(
        "SELECT p.slug FROM metric_days d JOIN projects p ON p.id=d.project_id
         WHERE d.day=?1 AND p.id NOT IN (SELECT id FROM removed_projects)
           AND (d.series >= coalesce(p.metric_series, ?2) OR d.overflow > 0)
         ORDER BY p.slug",
    )?;
    let rows = q.query_map(params![today.to_string(), default], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
#[path = "doctor_metrics_tests.rs"]
mod tests;
