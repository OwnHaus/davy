//! Removing a project (`docs/design.md`, "Removing a project"). `davy
//! project remove` marks the project in `removed_projects`, in one small
//! transaction with its ledger row: that revokes its key, stops its
//! monitors and channels, and drops the notices waiting to go out about
//! it but the PagerDuty resolves, which still close the incidents it
//! opened (`crate::alert::resolves`). The passes that delete expired data
//! delete the rest: the error sweep counts every event and user feedback
//! row of the project as expired, the log writer reads its retention as 0
//! days, and [`sweep`] deletes what is left in batches once the error sweep
//! is done, its monitors and channels included, a channel once no notice
//! waits on it. [`forget`] deletes the project's row,
//! in a writer job of its own, once nothing is left and a full log
//! retention pass proved its logs cut. Only a person removes a project, at
//! the CLI: no MCP tool, route or page does.

use crate::{
    ledger::{self, Entry, What, Who},
    self_report, store, text, time,
};
use anyhow::{Result, bail};
use jiff::civil::Date;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, Write},
    path::{Path, PathBuf},
};

mod sweep;
pub(crate) use sweep::OWNED;
pub use sweep::{BATCH, BUDGET, forget, sweep};

/// Migration 32. A row stays after its project is gone, so no new project
/// takes its id, no late count is stored for it, and log retention cuts
/// its id for good. `stuck` says why the project's row could not go yet,
/// and `logs_cut` that a full log retention pass cut every log it could
/// have, see [`LATE_MS`]. The indexes let [`sweep`] find the
/// project's monitors, channels, searches and notices, and the rows that
/// point at them, without reading a whole table. Monitors, channels and
/// incidents change rarely, and a search or a notice is one row per call
/// or per alert, so the indexes cost ingest nothing.
pub const MIGRATION: &str = "CREATE TABLE removed_projects(id INTEGER PRIMARY KEY, slug TEXT NOT NULL, removed_at INTEGER NOT NULL, stuck TEXT, stuck_at INTEGER, logs_cut INTEGER NOT NULL DEFAULT 0 CHECK(logs_cut IN (0, 1)));
CREATE INDEX monitors_project ON monitors(project_id);
CREATE INDEX channels_project ON channels(project_id);
CREATE INDEX incidents_monitor ON incidents(monitor_id);
CREATE INDEX searches_project ON searches(project_id) WHERE project_id IS NOT NULL;
ALTER TABLE notifications ADD COLUMN project_id INTEGER;
CREATE INDEX notifications_channel ON notifications(channel_id);
CREATE INDEX notifications_project ON notifications(project_id) WHERE project_id IS NOT NULL;";
/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP INDEX notifications_project; DROP INDEX notifications_channel; ALTER TABLE notifications DROP COLUMN project_id; DROP INDEX searches_project; DROP INDEX incidents_monitor; DROP INDEX channels_project; DROP INDEX monitors_project; DROP TABLE removed_projects;";

/// How long after its removal a log of the project can still reach the
/// log writer, in ms: a server knows a key for 5 s, a body may take 30 s
/// to arrive, and the queue to the log writer holds seconds of logs. A log
/// takes the day it arrived on, so a full log retention pass on a day that
/// began this long after the removal cut every log of the project.
pub const LATE_MS: i64 = 300_000;

/// The tables [`left`] counts before [`OWNED`], each through an index that
/// starts with `project_id`.
const FIRST: [&str; 6] = [
    "events",
    "issues",
    "user_feedback",
    "monitors",
    "channels",
    "rules",
];

/// `davy project remove`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// The project's slug.
    pub slug: String,
    #[arg(long)]
    pub data: PathBuf,
    /// Remove without asking, as standard input that is not a terminal
    /// needs.
    #[arg(long)]
    pub yes: bool,
}

/// Records and bytes of logs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Size {
    pub records: u64,
    pub bytes: u64,
}

/// What a project still holds: rows per table, the tables with none left
/// out, its logs on hot and on cold days as ingest counted them and
/// retention has not cut yet, and why its row could not go, when it could
/// not. `logs_cut` is set once the project is being removed: whether a full
/// log retention pass cut every log of it, counted or not. `traces_cut` is
/// the same for spans, and `metrics_cut` for metrics. `resolves` are the PagerDuty resolves that still
/// wait on its channels, which keep them until then.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Left {
    pub rows: BTreeMap<&'static str, i64>,
    pub hot: Size,
    pub cold: Size,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logs_cut: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traces_cut: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics_cut: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stuck: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolves: Option<crate::alert::resolves::Waiting>,
}

/// Where a slug stands.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    Live(i64),
    Removing(i64),
    Removed(i64),
    Unknown,
}

/// Removes the project `args.slug`, after it has shown on `err` what goes
/// and asked on `answer`, and prints where the removal stands. Run again,
/// it prints what is left, or that the project is gone: `removed` once no
/// row of it is left and a full log retention pass cut every log of it.
pub fn run(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    args: &Args,
) -> Result<()> {
    let c = store::open_current(&args.data)?;
    let slug = args.slug.as_str();
    let id = match find(&c, slug)? {
        Found::Unknown => bail!("unknown project {slug:?}"),
        Found::Removed(id) => return print(out, id, slug, "removed", None),
        Found::Removing(id) => {
            let left = left(&c, &args.data, id, time::now_ms())?;
            show(
                err,
                &format!(
                    "project {} (id {id}) is being removed, and still holds:",
                    shown(slug)
                ),
                &left,
            )?;
            return print(out, id, slug, "removing", Some(&left));
        }
        Found::Live(id) => id,
    };
    if let Some(own) = self_report::own::find(&c)?
        && own.id == id
    {
        bail!(
            "project {slug:?} is Davy's own, where it records its warnings, errors and crashes: davy serve would make it again, and davy serve --no-self-report stops it from recording"
        );
    }
    let left = left(&c, &args.data, id, time::now_ms())?;
    show(
        err,
        &format!("project {} (id {id}) holds:", shown(slug)),
        &left,
    )?;
    confirm(err, answer, args.yes, slug)?;
    let now = time::now_ms();
    let metrics = crate::metrics::writer::dir(&args.data).is_dir();
    let lost = remove_as(&c, id, slug, now, metrics)?.map_err(anyhow::Error::msg)?;
    if let Some(line) = crate::alert::resolves::dropped(lost) {
        writeln!(err, "{line}")?;
    }
    if let Some(waiting) = crate::alert::resolves::waiting(&c, id, now)? {
        writeln!(err, "{}", resolves_line(&waiting))?;
    }
    print(out, id, slug, "removing", Some(&left))
}

/// Records that project `id` of a server that never stored a metric has
/// none to cut: no metric retention runs there to say so, and its row
/// would wait for one for good.
fn no_metrics(c: &Connection, id: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE removed_projects SET metrics_cut=1 WHERE id=?1",
        [id],
    )?;
    c.execute("UPDATE metric_days SET cut=1 WHERE project_id=?1", [id])?;
    Ok(())
}

/// [`no_metrics`] for every project being removed, at the start of a
/// server without a metric directory: one removed before this Davy kept
/// metrics, or while another server's data directory held some, would
/// wait for a metric retention pass that never runs.
pub fn no_metrics_stored(c: &Connection) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE metric_days SET cut=1 WHERE cut=0
         AND project_id IN (SELECT id FROM removed_projects WHERE metrics_cut=0)",
        [],
    )?;
    tx.execute(
        "UPDATE removed_projects SET metrics_cut=1 WHERE metrics_cut=0",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// The slug for a terminal.
fn shown(slug: &str) -> String {
    format!("{:?}", text::printable(slug, char::REPLACEMENT_CHARACTER))
}

fn find(c: &Connection, slug: &str) -> Result<Found> {
    if let Some((id, removing)) = c
        .query_row(
            "SELECT id, id IN (SELECT id FROM removed_projects) FROM projects WHERE slug=?1",
            [slug],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
    {
        return Ok(if removing {
            Found::Removing(id)
        } else {
            Found::Live(id)
        });
    }
    let removed = c
        .query_row(
            "SELECT max(id) FROM removed_projects WHERE slug=?1",
            [slug],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(removed.map_or(Found::Unknown, Found::Removed))
}

/// Whether the writer stores a client's data for `project`: false once its
/// removal started, for what was queued before its key was revoked. A
/// project that never existed is not this function's to judge: the
/// database refuses its data, and the job fails as it did before.
pub fn accepts(c: &Connection, project: i64) -> Result<bool> {
    Ok(
        c.prepare_cached("SELECT NOT EXISTS(SELECT 1 FROM removed_projects WHERE id=?1)")?
            .query_row([project], |r| r.get(0))?,
    )
}

/// What project `id` holds in the store and in the logs of `data`, at
/// `now`.
pub fn left(c: &Connection, data: &Path, id: i64, now: i64) -> Result<Left> {
    let mut out = Left::default();
    for table in FIRST {
        let n: i64 = c.query_row(
            &format!("SELECT count(*) FROM {table} WHERE project_id=?1"),
            [id],
            |r| r.get(0),
        )?;
        if n > 0 {
            out.rows.insert(table, n);
        }
    }
    for owned in &OWNED {
        let n = sweep::count(c, owned, id)?;
        if n > 0 {
            out.rows.insert(owned.table, n);
        }
    }
    if let Some((stuck, cut, traces, metrics)) = c
        .query_row(
            "SELECT stuck, logs_cut, traces_cut, metrics_cut FROM removed_projects WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
    {
        out.stuck = stuck;
        out.logs_cut = Some(cut);
        out.resolves = crate::alert::resolves::waiting(c, id, now)?;
        out.traces_cut = crate::traces::store::dir(data).is_dir().then_some(traces);
        out.metrics_cut = crate::metrics::writer::dir(data)
            .is_dir()
            .then_some(metrics);
    }
    let cold: BTreeSet<Date> = crate::logs::store::cold::cold_days(&crate::logs::dir(data))?
        .into_iter()
        .collect();
    let mut q =
        c.prepare("SELECT day, records, bytes FROM log_days WHERE project_id=?1 AND cut=0")?;
    let rows = q.query_map([id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (day, records, bytes) = row?;
        let on = if day.parse().is_ok_and(|d: Date| cold.contains(&d)) {
            &mut out.cold
        } else {
            &mut out.hot
        };
        on.records += u64::try_from(records).unwrap_or(0);
        on.bytes += u64::try_from(bytes).unwrap_or(0);
    }
    Ok(out)
}

/// Why the project's PagerDuty channels stay: the resolves that wait on
/// them, and when the last is sent or failed for good at the latest.
fn resolves_line(waiting: &crate::alert::resolves::Waiting) -> String {
    let (n, resolves) = match waiting.count {
        1 => (1, "resolve waits"),
        n => (n, "resolves wait"),
    };
    format!(
        "pagerduty: {n} {resolves} to go out, and keep its PagerDuty channels until sent or failed for good, by {} at the latest",
        waiting.by
    )
}

/// Writes `head` and what `left` counts, a line each, to `err`.
fn show(err: &mut impl Write, head: &str, left: &Left) -> Result<()> {
    writeln!(err, "{head}")?;
    for (table, n) in &left.rows {
        writeln!(err, "  {table}: {n}")?;
    }
    for (days, size) in [("hot", left.hot), ("cold", left.cold)] {
        writeln!(
            err,
            "  logs on {days} days: {} records, {}",
            size.records,
            text::size(size.bytes)
        )?;
    }
    if left.logs_cut == Some(false) {
        writeln!(
            err,
            "  logs: cut by the first full log retention pass on a UTC day after the removal"
        )?;
    }
    if left.traces_cut == Some(false) {
        writeln!(
            err,
            "  spans: cut by the first full trace retention pass after the removal"
        )?;
    }
    if left.metrics_cut == Some(false) {
        writeln!(
            err,
            "  metrics: cut by a full metric retention pass three to four days after the removal"
        )?;
    }
    if let Some(waiting) = &left.resolves {
        writeln!(err, "  {}", resolves_line(waiting))?;
    }
    if let Some(stuck) = &left.stuck {
        writeln!(err, "  stuck: {stuck}")?;
    }
    writeln!(
        err,
        "source maps stay: they are stored by debug ID, for every project"
    )?;
    Ok(())
}

/// Asks on `answer` unless `yes`. An error unless the answer is yes, and
/// when there is no terminal to ask on.
fn confirm(
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    yes: bool,
    slug: &str,
) -> Result<()> {
    if yes {
        return Ok(());
    }
    let Some(answer) = answer else {
        bail!(
            "davy project remove asks before it deletes, and there is no terminal to ask on: add --yes to remove project {slug:?}"
        );
    };
    write!(
        err,
        "remove project {} and all of the above? [y/N] ",
        shown(slug)
    )?;
    err.flush()?;
    let mut line = String::new();
    answer.read_line(&mut line)?;
    if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("project {slug:?} stays");
    }
    Ok(())
}

fn print(
    out: &mut impl Write,
    id: i64,
    slug: &str,
    state: &str,
    left: Option<&Left>,
) -> Result<()> {
    let mut shown = json!({"id": id, "project": slug, "state": state});
    if let Some(left) = left {
        shown["left"] = json!(left);
    }
    writeln!(out, "{}", text::json(&shown, false)?)?;
    Ok(())
}

/// Marks project `id` removed at `at_ms`, which revokes its key and stops
/// its monitors and channels, deletes the notices waiting to go out about
/// it or on its channels, those queued before migration 32 included, but
/// the PagerDuty resolves, queues for its PagerDuty channels and those of
/// all projects the resolve of each incident it leaves open there, and
/// gives how many of those a full outbox dropped, and deletes its drop
/// rules, in one transaction with its ledger row. The rest
/// waits for [`sweep`], so the transaction stays small at any size. A project another run marked first leaves no
/// row, and a project gone meanwhile is refused.
pub fn remove(c: &Connection, id: i64, slug: &str, at_ms: i64) -> Result<Result<usize, String>> {
    remove_as(c, id, slug, at_ms, true)
}

/// [`remove`] on a server whose data directory holds metrics when
/// `metrics`. Without, the project has no metric to cut, which the same
/// transaction records.
pub fn remove_as(
    c: &Connection,
    id: i64,
    slug: &str,
    at_ms: i64,
    metrics: bool,
) -> Result<Result<usize, String>> {
    ledger::recorded_as(c, |tx| {
        let exists = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )?;
        if !exists {
            return Ok((Err(format!("unknown project {slug:?}")), None));
        }
        if !accepts(tx, id)? {
            return Ok((Ok(0), None));
        }
        tx.execute(
            "INSERT INTO removed_projects(id, slug, removed_at) VALUES (?1, ?2, ?3)",
            params![id, slug, at_ms],
        )?;
        if !metrics {
            no_metrics(tx, id)?;
        }
        // Its monitors' components show no data from now, and their times
        // leave the pages' `updated`.
        crate::status::store::project_changed(tx, id, at_ms)?;
        // The resolves waiting on its PagerDuty channels and on those of all
        // projects still go out, and then PagerDuty hears of each incident
        // it leaves open, once its other waiting rows made room.
        crate::alert::resolves::keep(tx, id)?;
        tx.execute(UNSENT, [id])?;
        let shown = format!("[{slug}] ");
        tx.execute(
            UNSENT_BEFORE,
            params![slug, shown, crate::alert::slack(&shown)],
        )?;
        let lost = crate::alert::resolves::project_removed(tx, id, at_ms)?;
        tx.execute("DELETE FROM drop_rules WHERE project_id=?1", [id])?;
        let what = What {
            project: Some(slug.to_owned()),
            issue: None,
            target: Some(format!("project {id}")),
            summary: "removed the project and its data".to_owned(),
        };
        Ok((
            Ok(lost),
            Some(Entry::of(Who::Cli, "project_remove", what).destructive()),
        ))
    })
}

/// Deletes the notices waiting to go out about project ?1, on any channel,
/// and on its channels, feedback included, but the resolves on its
/// PagerDuty channels that `crate::alert::resolves::keep` gave to no
/// project: they close incidents that would stay open. At most 100 of a
/// class wait per channel, and 100 channels at most, so this stays small.
pub(crate) const UNSENT: &str =
    "DELETE FROM notifications WHERE sent_at IS NULL AND failed_at IS NULL
     AND (project_id=?1 OR channel_id IN (SELECT id FROM channels WHERE project_id=?1))
     AND NOT (project_id IS NULL
       AND (type IN ('rule.resolved','monitor.up')
         OR (type='test' AND json_extract(payload,'$.event_action')='resolve'))
       AND channel_id IN (SELECT id FROM channels WHERE project_id=?1
         AND kind='pagerduty' AND confirmed_at IS NOT NULL))";
/// Deletes the notices waiting to go out about project ?1, by slug, that
/// were queued before migration 32 gave a row its project: those of a
/// channel of all projects. Their body names the project: the `project` of
/// a webhook, and the start of the text of an e-mail, ?2, or of a Slack
/// message, ?3, `[shop] `. It reads the waiting rows alone, through
/// `notifications_pending`, a few hundred per channel at most.
const UNSENT_BEFORE: &str =
    "DELETE FROM notifications WHERE sent_at IS NULL AND failed_at IS NULL AND project_id IS NULL
     AND CASE WHEN json_type(payload, '$.project') IS NOT NULL THEN json_extract(payload, '$.project')=?1
       WHEN json_type(payload, '$.subject') IS NOT NULL THEN substr(json_extract(payload, '$.text'), 1, length(?2))=?2
       ELSE substr(json_extract(payload, '$.text'), 1, length(?3))=?3 END";
#[cfg(test)]
#[path = "removal/gate_tests.rs"]
mod gate_tests;
#[cfg(test)]
#[path = "removal/resolves_tests.rs"]
mod resolves_tests;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
#[path = "removal_tests.rs"]
mod tests;
