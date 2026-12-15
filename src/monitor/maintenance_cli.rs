//! `davy maintenance`: windows that hold the down alerts of monitors
//! ("Maintenance windows" in `docs/design.md`). Writes from its own
//! process, like `davy monitor`.

use super::maintenance::{Note, Scope, When, millis, span_text};
use super::maintenance_announce::{self as announce, Announce};
use super::maintenance_list::{self, Listed};
use super::maintenance_store::{self as store, Change, NewWindow, Refused};
use super::schedule::{Crontab, Zone};
use crate::event::Timestamp;
use crate::status::cli::{publish::need_terminal, slug, text};
use crate::status::{MAX_BODY, MAX_TITLE};
use crate::time::{self, rfc3339_ms};
use anyhow::{Result, bail};
use clap::{ArgGroup, Args, Subcommand};
use rusqlite::{Connection, OptionalExtension};
use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Args)]
pub struct MaintenanceArgs {
    /// Turns on `davy maintenance`, which is not finished.
    #[arg(long, global = true, hide = true)]
    pub unstable_uptime: bool,
    #[command(subcommand)]
    pub command: Maintenance,
}

#[derive(Subcommand)]
pub enum Maintenance {
    /// Holds the down alerts of monitors for a span, or on a schedule with
    /// --cron. Checks keep running. Prints the window's ID and its next
    /// span. With --announce, also tells the readers of a status page.
    Add(Box<Add>),
    /// Prints each window with its schedule, state, next span and the
    /// incidents it holds.
    List {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Moves the end of a one-off window, or sets the length of the runs of
    /// a recurring one. Prints what add prints. On an announced window,
    /// asks to publish the new end on its notice.
    Edit(EditArgs),
    /// Ends a one-off window now, or the run in progress of a recurring
    /// one, and sends the alerts it held at the next sweep. On an announced
    /// window, asks to publish its notice as completed.
    End {
        /// The ID that `davy maintenance list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
        #[command(flatten)]
        update: Update,
    },
    /// Deletes a window, and sends the alerts it held at the next sweep.
    /// On an announced window, asks to publish its notice as completed.
    Remove {
        /// The ID that `davy maintenance list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
        #[command(flatten)]
        update: Update,
    },
}

#[derive(Args)]
#[command(group(ArgGroup::new("scope").required(true).args(["monitor", "project"])))]
pub struct Add {
    #[arg(long)]
    data: PathBuf,
    /// A monitor the window covers, by the ID `davy monitor list` prints.
    /// Repeat it for more, up to 100.
    #[arg(long, value_name = "ID")]
    monitor: Vec<i64>,
    /// Covers every monitor of the project, those added later included.
    #[arg(long, value_name = "SLUG")]
    project: Option<String>,
    /// The start, an RFC 3339 time with its offset, such as
    /// 2026-12-13T02:00:00Z, at most 2 years ahead. Default now.
    #[arg(long, value_parser = from_time, conflicts_with = "cron")]
    from: Option<Timestamp>,
    /// The end, an RFC 3339 time with its offset, at most 7 days after the
    /// start.
    #[arg(long, value_parser = until_time, requires = "from",
          conflicts_with_all = ["length", "cron"])]
    until: Option<Timestamp>,
    /// How long the window lasts, or each run of --cron, such as 30m or 2h.
    #[arg(long = "for", id = "length", value_name = "D", value_parser = duration,
          required_unless_present = "until")]
    length: Option<Duration>,
    /// A run starts at each minute this crontab matches, such as
    /// "0 3 * * SUN".
    #[arg(long, value_name = "EXPR", value_parser = crontab)]
    cron: Option<Crontab>,
    /// The time zone of --cron, such as Europe/Prague. Default UTC.
    #[arg(long, value_parser = zone, requires = "cron")]
    zone: Option<Zone>,
    /// Why, for the list and the ledger, up to 200 characters.
    #[arg(long, value_parser = note)]
    note: Option<Note>,
    /// Also drafts a maintenance notice for the window's span on this
    /// status page, naming its components whose monitors the window
    /// covers, and asks before it publishes. A one-off window only.
    #[arg(long, value_name = "PAGE", conflicts_with = "cron",
          requires_all = ["title", "message"])]
    announce: Option<String>,
    /// The notice's headline, such as `Database upgrade`.
    #[arg(long, requires = "announce")]
    title: Option<String>,
    /// The text of the notice's first update.
    #[arg(long, requires = "announce")]
    message: Option<String>,
    /// Publish the notice without asking.
    #[arg(long, requires = "announce")]
    yes: bool,
}

/// What `edit`, `end` and `remove` publish on the notice of an announced
/// window.
#[derive(Args)]
pub struct Update {
    /// The text of the notice's update. Default: one that says the new end,
    /// or that the maintenance is complete or cancelled.
    #[arg(long)]
    message: Option<String>,
    /// Publish the update without asking.
    #[arg(long)]
    yes: bool,
}

#[derive(Args)]
#[command(group(ArgGroup::new("change").required(true).args(["until", "length"])))]
pub struct EditArgs {
    /// The ID that `davy maintenance list` prints.
    id: i64,
    #[arg(long)]
    data: PathBuf,
    /// The new end of a one-off window, an RFC 3339 time with its offset.
    #[arg(long, value_parser = until_time)]
    until: Option<Timestamp>,
    /// The new length of a one-off window from its start, or of each run of
    /// a recurring one.
    #[arg(long = "for", id = "length", value_name = "D", value_parser = duration)]
    length: Option<Duration>,
    #[command(flatten)]
    update: Update,
}

fn duration(s: &str) -> Result<Duration, String> {
    time::duration(s).ok_or_else(|| format!("expected 30m, 2h or 1d, got {s:?}"))
}

fn from_time(s: &str) -> Result<Timestamp, String> {
    time::flag_ms("from", s)
}

fn until_time(s: &str) -> Result<Timestamp, String> {
    time::flag_ms("until", s)
}

fn crontab(s: &str) -> Result<Crontab, String> {
    Crontab::parse(s).ok_or_else(|| {
        format!("expected five crontab fields that can match, such as \"0 3 * * SUN\", got {s:?}")
    })
}

fn zone(s: &str) -> Result<Zone, String> {
    Zone::parse(s)
        .ok_or_else(|| format!("expected an IANA time zone such as Europe/Prague, got {s:?}"))
}

fn note(s: &str) -> Result<Note, String> {
    Note::parse(s)
}

/// Runs `args` now, with the terminal on stdin, if there is one, to ask
/// on.
pub fn main(out: &mut impl Write, args: MaintenanceArgs) -> Result<()> {
    let mut terminal = crate::status::cli::terminal();
    let answer = terminal.as_mut().map(|t| t as &mut dyn BufRead);
    run(out, &mut std::io::stderr(), answer, args, time::now_ms())
}

/// Runs `args` at `now`. A change the store refuses fails with its reason
/// after its ledger row. A command that publishes on a status page asks
/// on `answer`, and without one refuses unless `--yes`.
pub fn run(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    args: MaintenanceArgs,
    now: Timestamp,
) -> Result<()> {
    if !args.unstable_uptime {
        bail!("davy maintenance is not finished, so it is off in this release");
    }
    match args.command {
        Maintenance::Add(args) => add((out, err), answer, *args, now),
        Maintenance::List { data, json } => list(out, &data, json, now),
        Maintenance::Edit(args) => edit((out, err), answer, &args, now),
        Maintenance::End { id, data, update } => {
            let c = crate::store::open(&data)?;
            let follow = follow_of(&c, ("end", id), &update, answer, now)?;
            refused(store::end(&c, now, id)?)?;
            writeln!(out, "{id}\tended at {}", rfc3339_ms(now))?;
            announce::follow(out, err, &c, id, follow, now)
        }
        Maintenance::Remove { id, data, update } => {
            let c = crate::store::open(&data)?;
            let follow = follow_of(&c, ("remove", id), &update, answer, now)?;
            announce::remove((out, err), &c, id, follow, (&data, now))
        }
    }
}

/// A refusal of the store as the command's error.
fn refused<T>(r: Refused<T>) -> Result<T> {
    r.map_err(anyhow::Error::msg)
}

fn add(
    (out, err): (&mut impl Write, &mut impl Write),
    answer: Option<&mut dyn BufRead>,
    args: Add,
    now: Timestamp,
) -> Result<()> {
    let announcing = announcing(&args)?;
    if announcing.is_some() {
        need_terminal(
            "davy maintenance add --announce",
            args.yes || answer.is_some(),
            "add --yes to publish",
        )?;
    }
    let c = crate::store::open(&args.data)?;
    let scope = match &args.project {
        Some(slug) => Scope::Project(project(&c, slug)?),
        None => Scope::Monitors(args.monitor),
    };
    // Clap takes --cron with --for only, and --until or --for otherwise,
    // never both, so the last arm does not run.
    let when = match (args.cron, args.until, args.length) {
        (Some(cron), None, Some(length)) => When::Every {
            cron,
            zone: args.zone.unwrap_or_else(Zone::utc),
            length,
            cut_at: None,
        },
        (None, Some(until), None) => When::Once {
            from: args.from.unwrap_or(now),
            until,
        },
        (None, None, Some(length)) => {
            let from = args.from.unwrap_or(now);
            When::Once {
                from,
                until: from.saturating_add(millis(length)),
            }
        }
        _ => bail!("a window takes --until or --for, and --cron takes --for"),
    };
    let window = NewWindow {
        scope,
        when,
        note: args.note,
    };
    let Some(a) = announcing else {
        let id = refused(store::add(&c, now, &window)?)?;
        return shown(out, &c, id, now);
    };
    let id = announce::add((out, err), answer, &c, now, &window, &a)?;
    shown(out, &c, id, now)
}

/// The notice `add --announce` drafts, with its flags checked before
/// anything is written. Clap takes --title and --message only with
/// --announce, and needs both with it.
fn announcing(args: &Add) -> Result<Option<Announce>> {
    let Some(page) = &args.announce else {
        return Ok(None);
    };
    Ok(Some(Announce {
        page: slug(page)?,
        title: text::<MAX_TITLE>("title", args.title.as_deref().unwrap_or_default())?,
        body: text::<MAX_BODY>("message", args.message.as_deref().unwrap_or_default())?,
        yes: args.yes,
    }))
}

fn edit(
    (out, err): (&mut impl Write, &mut impl Write),
    answer: Option<&mut dyn BufRead>,
    args: &EditArgs,
    now: Timestamp,
) -> Result<()> {
    let c = crate::store::open(&args.data)?;
    // Clap takes exactly one of the two, so the last arm does not run.
    let change = match (args.until, args.length) {
        (Some(until), None) => Change::Until(until),
        (None, Some(length)) => Change::For(length),
        _ => bail!("edit takes --until or --for"),
    };
    let follow = follow_of(&c, ("edit", args.id), &args.update, answer, now)?;
    refused(store::edit(&c, now, args.id, change)?)?;
    shown(out, &c, args.id, now)?;
    announce::follow(out, err, &c, args.id, follow, now)
}

fn follow_of<'a>(
    c: &Connection,
    of: (&str, i64),
    u: &Update,
    answer: Option<&'a mut dyn BufRead>,
    now: Timestamp,
) -> Result<announce::Follow<'a>> {
    announce::follow_of(c, of, (u.yes, u.message.as_deref()), answer, now)
}

/// Prints window `id` and its next span, `-` when it has none.
fn shown(out: &mut impl Write, c: &Connection, id: i64, now: Timestamp) -> Result<()> {
    let next = store::window(c, id)?.and_then(|w| w.next(now));
    let next = next.map_or_else(|| "-".to_owned(), span_text);
    writeln!(out, "{id}\t{next}")?;
    Ok(())
}

/// The id of the project `slug`. One being removed is the store's to
/// refuse, with its ledger row.
fn project(c: &Connection, slug: &str) -> Result<i64> {
    c.query_row("SELECT id FROM projects WHERE slug=?1", [slug], |r| {
        r.get(0)
    })
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("unknown project {slug:?}"))
}

fn list(out: &mut impl Write, data: &Path, json: bool, now: Timestamp) -> Result<()> {
    let mut c = crate::store::open(data)?;
    let windows: Vec<Listed> = maintenance_list::list(&c.transaction()?, now)?;
    if json {
        writeln!(out, "{}", serde_json::to_string(&windows)?)?;
        return Ok(());
    }
    for w in &windows {
        writeln!(out, "{}", maintenance_list::line(w))?;
    }
    Ok(())
}
