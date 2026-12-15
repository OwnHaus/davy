//! The commands that speak to the public: incident, update, maintenance
//! and publish. Each shows the preview and asks `[y/N]` before it
//! publishes, refuses without a terminal unless `--yes`, and publishes by
//! the digest of the preview it showed, so only read text goes out.

use super::{print, refused, slug, text, write};
use crate::{
    ledger::Who,
    status::{
        Change, Effect, Impact, Kind, MAX_BODY, MAX_TITLE, NoticeState,
        store::{self, NewNotice, NewUpdate, Preview},
    },
    time,
};
use anyhow::{Context as _, Result, anyhow, bail};
use clap::Args;
use rusqlite::Connection;
use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
};

/// What the three publishing commands share.
#[derive(Args)]
pub struct Ask {
    /// Publish without asking.
    #[arg(long, conflicts_with = "draft")]
    yes: bool,
    /// Store a draft and ask nothing. `davy status publish` publishes it.
    #[arg(long)]
    draft: bool,
    #[arg(long)]
    data: PathBuf,
}

#[derive(Args)]
pub struct Incident {
    /// The page's slug.
    page: String,
    /// What the public reads as its headline, such as `API errors`.
    #[arg(long)]
    title: String,
    /// none, minor, major or critical: a label, as only the components'
    /// effects change their states.
    #[arg(long)]
    impact: String,
    /// A component's ID, with `=` and its effect: degraded_performance,
    /// partial_outage or major_outage. Without one, minor and none give
    /// degraded_performance, major partial_outage and critical
    /// major_outage. Repeat it for each component.
    #[arg(long = "component", required = true)]
    components: Vec<String>,
    /// The first update's text.
    #[arg(long)]
    message: String,
    /// When it began, an RFC 3339 time or a span back such as 2h, at most
    /// 29 days back. Default: when it is published.
    #[arg(long)]
    started: Option<String>,
    #[command(flatten)]
    ask: Ask,
}

#[derive(Args)]
pub struct Update {
    /// The notice's ID, from `davy status show`.
    notice: i64,
    /// investigating, identified, monitoring or resolved for an incident,
    /// scheduled, in_progress or completed for a maintenance.
    #[arg(long)]
    state: String,
    /// The update's text.
    #[arg(long)]
    message: String,
    /// A new label for an incident: none, minor, major or critical.
    #[arg(long)]
    impact: Option<String>,
    /// Names the notice's components anew, as incident --component.
    #[arg(long = "component")]
    components: Vec<String>,
    #[command(flatten)]
    ask: Ask,
}

#[derive(Args)]
pub struct Maintenance {
    /// The page's slug.
    page: String,
    /// What the public reads as its headline, such as `Database upgrade`.
    #[arg(long)]
    title: String,
    /// The start of the window, an RFC 3339 time with its offset, such as
    /// 2026-12-13T02:00:00Z. A span such as 2h is refused, as "in two
    /// hours" and "two hours ago" read alike.
    #[arg(long)]
    from: String,
    /// The end of the window, an RFC 3339 time with its offset. A window
    /// that ended is published as completed.
    #[arg(long)]
    until: String,
    /// A component's ID. Repeat it for each component.
    #[arg(long = "component", required = true)]
    components: Vec<i64>,
    /// The text of the notice's first update.
    #[arg(long)]
    message: String,
    #[command(flatten)]
    ask: Ask,
}

#[derive(Args)]
pub struct Publish {
    /// The ID that `davy status drafts` prints.
    draft: i64,
    /// The digest of the preview you read. --yes needs it.
    #[arg(long)]
    digest: Option<String>,
    /// Publish without asking. Needs --digest.
    #[arg(long)]
    yes: bool,
    /// Publish a draft older than an update published since.
    #[arg(long)]
    force: bool,
    #[arg(long)]
    data: PathBuf,
}

fn impact(s: &str) -> Result<Impact> {
    Impact::parse(s).ok_or_else(|| anyhow!("--impact is none, minor, major or critical, not {s:?}"))
}

/// `ID` or `ID=effect`, with `default` when the effect is left out.
fn component(s: &str, default: Effect) -> Result<(i64, Effect)> {
    let (id, effect) = s.split_once('=').map_or((s, None), |(id, e)| (id, Some(e)));
    let id = id
        .parse::<i64>()
        .with_context(|| format!("--component is ID or ID=effect, not {s:?}"))?;
    let effect = match effect {
        None => default,
        Some(e) => Effect::parse(e).ok_or_else(|| {
            anyhow!(
                "--component {s}: an effect is degraded_performance, partial_outage, \
                 major_outage or under_maintenance"
            )
        })?,
    };
    Ok((id, effect))
}

/// A time flag in Unix milliseconds.
fn at(flag: &str, s: &str, now: i64) -> Result<i64> {
    time::instant(s, now.saturating_mul(1_000_000))
        .map(|ns| ns.div_euclid(1_000_000))
        .map_err(|why| anyhow!("--{flag}: {why}"))
}

/// A time flag in Unix milliseconds, an RFC 3339 time with its offset only.
fn time_at(flag: &str, s: &str) -> Result<i64> {
    time::flag_ms(flag, s).map_err(anyhow::Error::msg)
}

/// Refuses before anything is written when the command would ask and
/// there is no terminal to ask on.
fn can_ask(command: &str, ask: &Ask, terminal: bool) -> Result<()> {
    need_terminal(
        &format!("davy status {command}"),
        ask.yes || ask.draft || terminal,
        "add --yes to publish, or --draft to store a draft",
    )
}

/// Refuses `command`, which asks before it publishes, unless it `can` ask
/// or need not, and says what to add: `flags`.
pub fn need_terminal(command: &str, can: bool, flags: &str) -> Result<()> {
    if can {
        return Ok(());
    }
    bail!("{command} asks before it publishes, and there is no terminal to ask on: {flags}")
}

/// Asks `question` on `answer`, `[y/N]`.
fn yes(err: &mut impl Write, answer: &mut dyn BufRead, question: &str) -> Result<bool> {
    write!(err, "{question} [y/N] ")?;
    err.flush()?;
    let mut line = String::new();
    answer.read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub fn incident(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    a: Incident,
    now: i64,
) -> Result<()> {
    can_ask("incident", &a.ask, answer.is_some())?;
    let impact = impact(&a.impact)?;
    let n = NewNotice {
        page: slug(&a.page)?,
        kind: Kind::Incident,
        title: text::<MAX_TITLE>("title", &a.title)?,
        impact,
        components: a
            .components
            .iter()
            .map(|s| component(s, impact.effect()))
            .collect::<Result<_>>()?,
        state: NoticeState::Investigating,
        body: text::<MAX_BODY>("message", &a.message)?,
        window: None,
        started: a.started.map(|s| at("started", &s, now)).transpose()?,
    };
    let summary = format!("drafted the incident {}", store::quoted(&a.title));
    let what = store::about_page(&n.page, &summary);
    let c = crate::store::open(&a.ask.data)?;
    let p = write(&c, now, "status_draft", what, |c| {
        store::draft_notice(c, &Who::Cli, now, &n)
    })?;
    then_publish(out, err, answer, &c, &a.ask, &p, now)
}

pub fn maintenance(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    a: &Maintenance,
    now: i64,
) -> Result<()> {
    can_ask("maintenance", &a.ask, answer.is_some())?;
    let window = (time_at("from", &a.from)?, time_at("until", &a.until)?);
    let n = NewNotice {
        page: slug(&a.page)?,
        kind: Kind::Maintenance,
        title: text::<MAX_TITLE>("title", &a.title)?,
        impact: Impact::None,
        components: a
            .components
            .iter()
            .map(|id| (*id, Effect::UnderMaintenance))
            .collect(),
        state: NoticeState::planned(window, now),
        body: text::<MAX_BODY>("message", &a.message)?,
        window: Some(window),
        started: None,
    };
    let summary = format!("drafted the maintenance {}", store::quoted(&a.title));
    let what = store::about_page(&n.page, &summary);
    let c = crate::store::open(&a.ask.data)?;
    let p = write(&c, now, "status_draft", what, |c| {
        store::draft_notice(c, &Who::Cli, now, &n)
    })?;
    then_publish(out, err, answer, &c, &a.ask, &p, now)
}

pub fn update(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    a: &Update,
    now: i64,
) -> Result<()> {
    can_ask("update", &a.ask, answer.is_some())?;
    let state = NoticeState::parse(&a.state).ok_or_else(|| {
        anyhow!(
            "--state is investigating, identified, monitoring or resolved for an incident, \
             scheduled, in_progress or completed for a maintenance, not {:?}",
            a.state
        )
    })?;
    let new_impact = a.impact.as_deref().map(impact).transpose()?;
    let c = crate::store::open(&a.ask.data)?;
    let Some(notice) = store::notice(&c, a.notice)? else {
        bail!("no notice {}", a.notice);
    };
    let default = match notice.kind {
        Kind::Maintenance => Effect::UnderMaintenance,
        Kind::Incident => new_impact.unwrap_or(notice.impact).effect(),
    };
    let components: Vec<(i64, Effect)> = a
        .components
        .iter()
        .map(|s| component(s, default))
        .collect::<Result<_>>()?;
    let u = NewUpdate {
        notice: a.notice,
        state,
        body: text::<MAX_BODY>("message", &a.message)?,
        change: Change {
            impact: new_impact,
            components: (!components.is_empty()).then_some(components),
            window: None,
        },
    };
    let what = store::about("notice", a.notice, "drafted an update");
    let p = write(&c, now, "status_draft", what, |c| {
        store::draft_update(c, &Who::Cli, now, &u)
    })?;
    then_publish(out, err, answer, &c, &a.ask, &p, now)
}

/// After a draft: with `--draft` prints it and stops, else asks unless
/// `--yes` and publishes it by its digest. A "no" discards it, as the
/// command was asked to publish and no one asked for a draft.
fn then_publish(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    c: &Connection,
    ask: &Ask,
    p: &Preview,
    now: i64,
) -> Result<()> {
    if ask.draft {
        print::preview(out, p)?;
        writeln!(
            out,
            "publish it with: davy status publish {} --digest {}",
            p.draft, p.digest
        )?;
        return Ok(());
    }
    if !asked_publish(out, err, answer, c, ask.yes, p, now)? {
        bail!("not published, and draft {} is discarded", p.draft);
    }
    Ok(())
}

/// Shows the preview of draft `p` and asks on `answer` unless `yes`, then
/// publishes it by its digest and prints what it published. False after
/// a "no", which discards the draft, as it was stored only to be
/// published. A refused publish fails, after what the refusal needs read.
pub fn asked_publish(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    c: &Connection,
    yes: bool,
    p: &Preview,
    now: i64,
) -> Result<bool> {
    if !asked(err, answer, yes, p, "publish it?")? {
        let what = store::about("draft", p.draft, "discarded");
        write(c, now, "status_discard", what, |c| {
            store::discard(c, &Who::Cli, p.draft)
        })?;
        return Ok(false);
    }
    publish_read(out, err, c, p, now)?;
    Ok(true)
}

/// Shows the preview of draft `p` and asks `question` on `answer`. True
/// with no question and no preview when `yes`.
pub fn asked(
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    yes: bool,
    p: &Preview,
    question: &str,
) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    print::preview(err, p)?;
    let answer = answer.ok_or_else(|| anyhow!("no terminal to ask on"))?;
    self::yes(err, answer, question)
}

/// Publishes draft `p`, which was read or `--yes` stands for, by its
/// digest, and prints what it published. A refused publish fails, after
/// what the refusal needs read.
pub fn publish_read(
    out: &mut impl Write,
    err: &mut impl Write,
    c: &Connection,
    p: &Preview,
    now: i64,
) -> Result<()> {
    let what = store::about("draft", p.draft, "published");
    let result = store::recorded(c, &Who::Cli, now, "status_publish", what, |c| {
        store::publish(c, &Who::Cli, now, p.draft, &p.digest, false)
    })?;
    let why = match result {
        Ok(done) => return published(out, &done),
        Err(why) => why,
    };
    // A draft refused only as stale is kept, as the refusal names it and
    // the --force that publishes it once the newer update is read. Any
    // other refusal discards it, as it was stored only to be published.
    if refusal(err, c, p.draft, &p.digest)? {
        bail!("{why}");
    }
    let what = store::about("draft", p.draft, "discarded");
    let discarded = store::recorded(c, &Who::Cli, now, "status_discard", what, |c| {
        store::discard(c, &Who::Cli, p.draft)
    })?;
    match discarded {
        Ok(()) => bail!("{why}; draft {} is discarded", p.draft),
        Err(kept) => bail!("{why}; draft {} is kept, as {kept}", p.draft),
    }
}

/// Prints that update `p` was published.
pub fn published(out: &mut impl Write, p: &Preview) -> Result<()> {
    writeln!(
        out,
        "published update {} of {} {} on status page {}",
        p.draft,
        p.kind.as_str(),
        p.notice,
        p.page
    )?;
    Ok(())
}

pub fn publish(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    a: Publish,
    now: i64,
) -> Result<()> {
    if a.yes && a.digest.is_none() {
        bail!(
            "davy status publish --yes needs --digest D, the digest of the preview you read, \
             so a publish without a question still publishes only read text"
        );
    }
    if !a.yes && answer.is_none() {
        bail!(
            "davy status publish asks before it publishes, and there is no terminal to ask on: \
             add --yes with --digest D, the digest of the preview you read"
        );
    }
    let c = crate::store::open(&a.data)?;
    let Some(p) = store::preview(&c, a.draft)? else {
        bail!("no draft {}", a.draft);
    };
    let stale = p.newer.is_some() && !a.force;
    // A stale draft goes straight to its refusal, which shows the newer
    // update, as asking first would ask about text that is out of date.
    if !a.yes && !stale {
        print::preview(err, &p)?;
        let answer = answer.ok_or_else(|| anyhow!("no terminal to ask on"))?;
        if !yes(err, answer, "publish it?")? {
            bail!("not published, and draft {} is kept", a.draft);
        }
    }
    let digest = a.digest.unwrap_or_else(|| p.digest.clone());
    let what = store::about("draft", a.draft, "published");
    let result = store::recorded(&c, &Who::Cli, now, "status_publish", what, |c| {
        store::publish(c, &Who::Cli, now, a.draft, &digest, a.force)
    })?;
    if result.is_err() {
        refusal(err, &c, a.draft, &digest)?;
    }
    published(out, &refused(result)?)
}

/// Shows what a refused publish needs read: the update published after
/// the draft, if one was, then the draft's new preview when it is no
/// longer the one `digest` names. True when the draft is only stale.
fn refusal(err: &mut impl Write, c: &Connection, draft: i64, digest: &str) -> Result<bool> {
    let Some(fresh) = store::preview(c, draft)? else {
        return Ok(false);
    };
    if let Some(newer) = fresh.newer {
        print::newer(err, c, fresh.notice, newer)?;
    }
    if fresh.digest != digest {
        print::preview(err, &fresh)?;
    }
    Ok(fresh.newer.is_some() && fresh.digest == digest)
}

pub fn discard(out: &mut impl Write, data: &Path, draft: i64, now: i64) -> Result<()> {
    let c = crate::store::open(data)?;
    let what = store::about("draft", draft, "discarded");
    write(&c, now, "status_discard", what, |c| {
        store::discard(c, &Who::Cli, draft)
    })?;
    writeln!(out, "draft {draft} discarded")?;
    Ok(())
}
