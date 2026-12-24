//! Channel rows. The tables are created by the migrations in `crate::store`.

pub use super::attempt::delivered;
use super::{
    Channel, Destination, Kind, Notice, Secret,
    digest::{Digest, Entry, Held, WINDOW_MS},
};
use crate::{event::Timestamp, store::Outcome};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use url::Url;

pub const MAX_CHANNELS: i64 = 100;
/// A channel that is down for a day fills up, and its oldest notices are the
/// ones a team needs, so new ones are counted and dropped.
pub(super) const MAX_UNSENT: i64 = 100;
/// Feedback has a few places of its own on top of those, so a flood of it
/// cannot push out the alerts.
const MAX_UNSENT_FEEDBACK: i64 = 5;

#[derive(Debug, PartialEq, Eq)]
pub struct Added {
    pub id: i64,
    /// The signing secret of a webhook, shown once.
    pub secret: Option<Secret>,
}

/// Stores a channel for `project`, or for every project when `None`. With
/// `feedback` it also gets what agents report with `submit_feedback`. An
/// e-mail channel starts unconfirmed only once the server asked recipients,
/// see [`super::confirm`], so the CLI decides without a running server.
pub fn add(
    c: &Connection,
    project: Option<i64>,
    to: &Destination,
    feedback: bool,
    now: Timestamp,
) -> Result<Added> {
    let secret = match to {
        Destination::Webhook(_) => Some(Secret::random()?),
        Destination::PagerDuty { key, .. }
        | Destination::GitHub { token: key, .. }
        | Destination::Linear { key, .. } => Some(key.clone()),
        Destination::Slack(_) | Destination::Email(_) | Destination::Teams(_) => None,
    };
    let inserted = c.execute(
        ADD,
        params![
            project,
            to.kind(),
            to.url(),
            secret.as_ref().map(Secret::as_str),
            feedback,
            now,
            MAX_CHANNELS,
            to.config()?
        ],
    )?;
    anyhow::ensure!(
        inserted == 1,
        "a data directory holds at most {MAX_CHANNELS} channels"
    );
    Ok(Added {
        id: c.last_insert_rowid(),
        // A PagerDuty key or a tracker's token is the operator's own, and
        // never shown again.
        secret: secret.filter(|_| to.kind() == Kind::Webhook),
    })
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename = "Channel")]
pub struct Listed {
    pub id: i64,
    /// `None` for a channel of every project.
    pub project: Option<String>,
    pub kind: Kind,
    /// The host of a webhook or Slack URL, because the whole URL of a Slack
    /// webhook is a credential, or the address of an e-mail channel.
    pub to: String,
    pub feedback: bool,
    pub unsent: i64,
    pub failed: i64,
    /// Issue, feedback and operator notices not stored because their class
    /// was full. Only someone who can make issues or operator alerts moves it.
    pub dropped: i64,
    /// Notices of monitors made by check-ins not stored because 100 waited.
    /// Anyone with a public DSN can raise it, so it has its own count.
    pub sdk_dropped: i64,
    /// False for an e-mail channel whose recipient has not opened the
    /// confirmation link, which gets no notice until then.
    pub confirmed: bool,
}

/// Every channel, oldest first.
pub fn list(c: &Connection) -> Result<Vec<Listed>> {
    let mut q = c.prepare(
        "SELECT ch.id,p.slug,ch.kind,ch.url,ch.feedback,
         (SELECT count(*) FROM notifications n WHERE n.channel_id=ch.id AND n.sent_at IS NULL AND n.failed_at IS NULL),
         (SELECT count(*) FROM notifications n WHERE n.channel_id=ch.id AND n.failed_at IS NOT NULL),
         ch.dropped,ch.sdk_dropped,ch.confirmed_at IS NOT NULL,ch.config
         FROM channels ch LEFT JOIN projects p ON p.id=ch.project_id ORDER BY ch.id",
    )?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Kind>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, bool>(4)?,
            [r.get::<_, i64>(5)?, r.get(6)?, r.get(7)?, r.get(8)?],
            r.get::<_, bool>(9)?,
            r.get::<_, Option<String>>(10)?,
        ))
    })?;
    rows.map(|row| {
        let (
            id,
            project,
            kind,
            url,
            feedback,
            [unsent, failed, dropped, sdk_dropped],
            confirmed,
            config,
        ) = row?;
        let to = to(kind, &url, config.as_deref())
            .with_context(|| format!("channel {id} has no host or address in its URL"))?;
        Ok(Listed {
            id,
            project,
            kind,
            to,
            feedback,
            unsent,
            failed,
            dropped,
            sdk_dropped,
            confirmed,
        })
    })
    .collect()
}

/// Where a channel of `kind` with `url` and `config` sends: the host of a
/// webhook, a Slack or a Teams URL, the address of an e-mail channel, the
/// region of a PagerDuty channel, `acme/shop` for GitHub, the first 8
/// characters of a Linear team's UUID, or the host of a URL Davy did not
/// store.
pub fn to(kind: Kind, url: &str, config: Option<&str>) -> Option<String> {
    let host = || {
        Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
    };
    match kind {
        Kind::Email => url.strip_prefix("mailto:").map(str::to_owned),
        Kind::Webhook | Kind::Slack | Kind::Teams => host(),
        Kind::PagerDuty => super::pagerduty::Region::of(url)
            .map(|r| r.as_str().to_owned())
            .or_else(host),
        Kind::GitHub => super::tracker::Repo::of_url(url)
            .map(|r| r.as_str())
            .or_else(host),
        Kind::Linear => super::tracker::Config::read(config)
            .ok()
            .and_then(|c| c.team)
            .map(|team| team.chars().take(8).collect())
            .or_else(host),
    }
}

/// The kind of channel `id` and where it sends, see [`to`], or `None` when
/// there is no such channel.
pub fn kind_and_to(c: &Connection, id: i64) -> Result<Option<(Kind, String)>> {
    let row: Option<(Kind, String, Option<String>)> = c
        .prepare_cached("SELECT kind, url, config FROM channels WHERE id=?1")?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    Ok(row.map(|(kind, url, config)| {
        let to = to(kind, &url, config.as_deref()).unwrap_or_else(|| "?".to_owned());
        (kind, to)
    }))
}

/// Deletes a channel with its notifications and its place in every rule.
/// False when there is none. A live rule this leaves without a channel is
/// paused first by [`crate::rules::store::without_channel`], which callers
/// that report on rules run before this. The links of a tracker channel
/// that are still opening go, as their rows go; open ones stay, as their
/// tickets do. `id_floor` keeps the highest id removed, so a channel added
/// later never takes it, nor the links, ledger lines and commands that
/// name it.
pub fn remove(c: &Connection, id: i64) -> Result<bool> {
    super::confirm::detach(c, id)?;
    c.execute("DELETE FROM rule_targets WHERE channel_id=?1", [id])?;
    c.execute(
        "DELETE FROM issue_links WHERE channel_id=?1 AND state='opening'",
        [id],
    )?;
    let removed = c.execute("DELETE FROM channels WHERE id=?1", [id])? == 1;
    if removed {
        c.prepare_cached(FLOOR)?.execute([id])?;
    }
    Ok(removed)
}

/// Adds a channel under the limit ?7, with an id above any a channel had.
pub(super) const ADD: &str = "INSERT INTO channels(id,project_id,kind,url,secret,feedback,created_at,confirmed_at,config)
     SELECT max(coalesce((SELECT max(id) FROM channels),0),coalesce((SELECT id FROM id_floor WHERE name='channels'),0))+1,
     ?1,?2,?3,?4,?5,?6,iif(?2='email' AND EXISTS(SELECT 1 FROM confirm_asks),NULL,?6),?8 WHERE (SELECT count(*) FROM channels) < ?7";
/// Raises the floor of channel ids to ?1.
pub(super) const FLOOR: &str = "INSERT INTO id_floor(name, id) VALUES ('channels', ?1)
     ON CONFLICT DO UPDATE SET id=max(id, excluded.id)";

/// Queues `notice` for every channel of `project` and of all projects. Call
/// it in the transaction that makes the change it reports.
pub fn notify(c: &Connection, project: i64, notice: &Notice, at: Timestamp) -> Result<()> {
    fan_out(c, project, true, notice, at)
}

/// Queues `notice` for the channels of `project` alone, not for those of
/// all projects. Call it in the transaction that makes the change it reports.
pub fn notify_project(c: &Connection, project: i64, notice: &Notice, at: Timestamp) -> Result<()> {
    fan_out(c, project, false, notice, at)
}

/// Whether [`notify`] would store `notice` for `project` on every channel
/// it goes to, none of them full for its class, so it drops nothing.
pub fn room(c: &Connection, project: i64, notice: &Notice) -> Result<bool> {
    let lane = lane(c, notice)?;
    let class = lane_class(lane);
    for (id, kind) in targets(c, project, true)? {
        if kind.takes(lane) && unsent(c, id, class)? >= MAX_UNSENT {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The confirmed channels a notice of `project` goes to, none for a project
/// being removed, which stops alerting at once, see src/removal.rs.
fn targets(c: &Connection, project: i64, all_projects: bool) -> Result<Vec<(i64, Kind)>> {
    if !crate::removal::accepts(c, project)? {
        return Ok(Vec::new());
    }
    let channels = c
        .prepare_cached(
            "SELECT id,kind FROM channels WHERE (project_id=?1 OR (?2 AND project_id IS NULL))
             AND confirmed_at IS NOT NULL ORDER BY id",
        )?
        .query_map(params![project, all_projects], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(channels)
}

fn fan_out(
    c: &Connection,
    project: i64,
    all_projects: bool,
    notice: &Notice,
    at: Timestamp,
) -> Result<()> {
    let channels = targets(c, project, all_projects)?;
    if channels.is_empty() {
        return Ok(());
    }
    let slug: String = c.query_row("SELECT slug FROM projects WHERE id=?1", [project], |r| {
        r.get(0)
    })?;
    for (id, kind) in channels {
        queue(c, id, kind, Some((project, &slug)), notice, at)?;
    }
    Ok(())
}

/// Queues `notice` for every channel added with `--feedback`, or counts it
/// as dropped when the channel already has [`MAX_UNSENT_FEEDBACK`] unsent.
pub fn notify_feedback(c: &Connection, notice: &Notice, at: Timestamp) -> Result<()> {
    let channels: Vec<(i64, Kind, i64)> = c
        .prepare(
            "SELECT ch.id,ch.kind,(SELECT count(*) FROM notifications n WHERE n.channel_id=ch.id
               AND n.type='feedback' AND n.sent_at IS NULL AND n.failed_at IS NULL)
             FROM channels ch WHERE ch.feedback=1 AND ch.confirmed_at IS NOT NULL
             AND NOT EXISTS(SELECT 1 FROM removed_projects r WHERE r.id=ch.project_id) ORDER BY ch.id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, kind, unsent) in channels {
        if unsent >= MAX_UNSENT_FEEDBACK {
            c.execute("UPDATE channels SET dropped=dropped+1 WHERE id=?1", [id])?;
            continue;
        }
        queue(c, id, kind, None, notice, at)?;
    }
    Ok(())
}

/// Queues a test notice for channel `id`, and for a PagerDuty channel its
/// resolve after it. The inner error is a refusal: no
/// such channel, one whose recipient has not confirmed yet on a server
/// that asks recipients, or a PagerDuty channel whose outbox has no room
/// for both, as a test incident whose resolve was dropped stays open.
pub fn test(c: &Connection, id: i64, at: Timestamp) -> Result<Outcome> {
    let Some((kind, project, confirmed, removing)) = c
        .query_row(
            "SELECT ch.kind,p.id,p.slug,ch.confirmed_at IS NOT NULL,
               EXISTS(SELECT 1 FROM removed_projects r WHERE r.id=ch.project_id)
             FROM channels ch LEFT JOIN projects p ON p.id=ch.project_id WHERE ch.id=?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, Kind>(0)?,
                    r.get::<_, Option<i64>>(1)?
                        .zip(r.get::<_, Option<String>>(2)?),
                    r.get::<_, bool>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(Err(format!("no channel {id}")));
    };
    if removing {
        return Ok(Err(format!(
            "channel {id} belongs to a project being removed"
        )));
    }
    if !confirmed {
        if super::confirm::asks(c)? {
            return Ok(Err(format!(
                "channel {id} gets nothing until its recipient opens the confirmation link: \
                 davy channel resend {id} sends a new one, davy channel confirm {id} confirms it \
                 for an address you vouch for"
            )));
        }
        // A server that never asked confirms a waiting channel itself, so
        // the test need not wait for its next poll.
        super::confirm::vouch(c, Some(id), at)?.map_err(anyhow::Error::msg)?;
    }
    if kind == Kind::PagerDuty && unsent(c, id, "operator")? > MAX_UNSENT - 2 {
        return Ok(Err(format!(
            "channel {id} has no room for a test and its resolve, as its outbox is full: \
             try again once it has sent"
        )));
    }
    let about = project.as_ref().map(|(p, slug)| (*p, slug.as_str()));
    let queued = queue(c, id, kind, about, &Notice::Test, at)?;
    if queued && kind == Kind::PagerDuty {
        // A PagerDuty test opens an incident; its resolve, sent next,
        // closes it again.
        let trigger = c.last_insert_rowid();
        queue(c, id, kind, about, &Notice::TestResolved { trigger }, at)?;
    }
    Ok(Ok(()))
}

/// Whether a channel of `kind` takes `notice` as [`queue`] would store it:
/// PagerDuty takes no notice of a monitor made by check-ins, for one.
pub(super) fn takes(c: &Connection, kind: Kind, notice: &Notice) -> Result<bool> {
    Ok(kind.takes(lane(c, notice)?))
}

/// The type a notice is stored under: `monitor.digest` for a notice of a
/// monitor made by check-ins, else its own.
fn lane(c: &Connection, notice: &Notice) -> Result<&'static str> {
    Ok(if super::monitor_digest::sdk(c, notice)? {
        "monitor.digest"
    } else {
        notice.kind()
    })
}

/// The rows of `class` that wait on `channel`. Feedback counts every row
/// but the SDK ones, so it never pushes out an alert.
pub(super) fn unsent(c: &Connection, channel: i64, class: &str) -> Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM notifications WHERE channel_id=?1 AND sent_at IS NULL AND failed_at IS NULL
           AND CASE WHEN type='monitor.digest' THEN 'sdk' WHEN type IN ('issue.new','issue.regressed','issue.cap') THEN 'issue'
             WHEN type IN ('rule.fired','rule.resolved','tracker.open') THEN 'rule' WHEN type='monitor.expiring' THEN 'expiry' WHEN type='feedback' THEN 'feedback' ELSE 'operator' END
           IN (?2, iif(?2='feedback','issue',NULL), iif(?2='feedback','operator',NULL), iif(?2='feedback','expiry',NULL), iif(?2='feedback','rule',NULL))",
        params![channel, class],
        |r| r.get(0),
    )?)
}

/// The outbox budget a notice of `kind` counts against.
fn lane_class(kind: &str) -> &'static str {
    match kind {
        "monitor.digest" => "sdk",
        // A DSN holder sets off issue.cap too, once an hour per project.
        "issue.new" | "issue.regressed" | "issue.cap" => "issue",
        // Bounded by each rule's cap, and never behind a flood of issues.
        "rule.fired" | "rule.resolved" | "tracker.open" => "rule",
        "feedback" => "feedback",
        // Hundreds of monitors behind one certificate warn at once, and a
        // down alert must never wait for room behind them.
        "monitor.expiring" => "expiry",
        _ => "operator",
    }
}

/// Stores one notification row, or counts it as dropped when the channel
/// already has [`MAX_UNSENT`] of its class: issue notices with the cap on
/// new issues, SDK monitor notices, expiry warnings, rule notices and the
/// operator's own monitor and test notices each have their own. A dropped SDK notice counts in `sdk_dropped`, any other in
/// `dropped`. Feedback does not count against an alert, so it cannot push
/// one out. The body holds the row's ID, so the row is stored first. An
/// issue notice of a project is due when the channel's waiting issue rows
/// are, or [`WINDOW_MS`] after `at` when none waits, and keeps its issue for
/// a digest. Any other notice is due at once. `about` is the project the
/// notice is about, by id and slug, whose removal deletes the row. False
/// when the row was dropped.
pub(super) fn queue(
    c: &Connection,
    channel: i64,
    kind: Kind,
    about: Option<(i64, &str)>,
    notice: &Notice,
    at: Timestamp,
) -> Result<bool> {
    let project = about.map(|(_, slug)| slug);
    let lane = lane(c, notice)?;
    if !kind.takes(lane) {
        return Ok(false);
    }
    let sdk = lane == "monitor.digest";
    // Each class has its own 100 rows, so a DSN holder who makes new issues
    // or flaps SDK monitors cannot crowd out a CLI or HTTP monitor notice.
    let class = lane_class(lane);
    if unsent(c, channel, class)? >= MAX_UNSENT {
        // A DSN holder can fill the SDK class at will, so its losses are
        // kept apart: `dropped` then still says an operator alert was lost.
        let count = match class {
            "sdk" => "UPDATE channels SET sdk_dropped=sdk_dropped+1 WHERE id=?1",
            _ => "UPDATE channels SET dropped=dropped+1 WHERE id=?1",
        };
        c.execute(count, [channel])?;
        return Ok(false);
    }
    let held = notice
        .issue()
        .zip(project)
        .map(|(issue, project)| {
            serde_json::to_string(&Held {
                project: project.to_owned(),
                issue: issue.clone(),
            })
        })
        .transpose()?;
    c.execute(
        "INSERT INTO notifications(channel_id,type,payload,created_at,next_at,issue,project_id,firing_id)
         VALUES (?1,?2,'',?3,CASE WHEN ?2='monitor.digest' THEN coalesce((SELECT min(next_at) FROM notifications WHERE channel_id=?1 AND type='monitor.digest' AND sent_at IS NULL AND failed_at IS NULL AND attempts=0),?3+?5) WHEN ?4 IS NULL THEN ?3 ELSE coalesce((SELECT max(next_at)
           FROM notifications WHERE channel_id=?1 AND issue IS NOT NULL AND attempts=0
           AND sent_at IS NULL AND failed_at IS NULL AND next_at>?3),?3+?5) END,?4,?6,?7)",
        params![channel, lane, at, held, WINDOW_MS, about.map(|(id, _)| id), notice.firing()],
    )?;
    let id = c.last_insert_rowid();
    c.execute(
        "UPDATE notifications SET payload=?2 WHERE id=?1",
        params![
            id,
            notice.render(if sdk { Kind::Webhook } else { kind }, id, project, at)?
        ],
    )?;
    Ok(true)
}

/// A notification ready to send.
#[derive(Debug)]
pub struct Due {
    pub id: i64,
    /// The other rows of a digest, marked with this one.
    pub merged: Vec<i64>,
    pub channel: i64,
    /// The channel, or why its stored row cannot be one, so the send fails
    /// this row for good.
    pub to: Result<Channel, String>,
    pub payload: String,
    /// The tries before this one: a tracker looks for the ticket of a try
    /// that may have opened it.
    pub attempts: i64,
}

/// The oldest unsent alert of each channel, or its oldest feedback when no
/// alert waits, when it is due by `now`. A row waiting for its retry holds
/// back the newer alerts of its channel, so a receiver never gets
/// `monitor.up` before its `monitor.down`. An expiry warning never holds
/// back an issue or another monitor alert, and feedback never holds back an
/// alert. Issue rows that wait for their window hold back nothing. When
/// their window ends they go out together, as one [`Digest`] when there are
/// several, with links that start at `public_url`. A rule's notice is due
/// only with `rules`, set by `--unstable-rules`; without it the row waits
/// and holds back nothing. So are a ticket and every row of a Teams,
/// PagerDuty, GitHub or Linear channel, kinds that come with rules.
pub fn due(c: &Connection, now: Timestamp, public_url: &Url, rules: bool) -> Result<Vec<Due>> {
    let mut q = c.prepare(
        "SELECT n.id,ch.id,ch.kind,ch.url,ch.secret,n.payload,n.attempts,n.issue IS NOT NULL,n.type='monitor.digest',ch.config
         FROM channels ch JOIN notifications n ON n.id=(SELECT id FROM notifications
           WHERE channel_id=ch.id AND sent_at IS NULL AND failed_at IS NULL
           AND (?2 OR type NOT IN ('rule.fired','rule.resolved','tracker.open'))
           AND (type<>'monitor.digest' OR (next_at<=?1 AND ch.sdk_next_at<=?1))
           ORDER BY issue IS NOT NULL AND attempts=0 AND next_at>?1,type='monitor.digest',type='monitor.expiring',type='feedback',id LIMIT 1)
         WHERE n.next_at<=?1 AND ch.confirmed_at IS NOT NULL AND (?2 OR ch.kind NOT IN ('teams','pagerduty','github','linear'))
         ORDER BY n.id",
    )?;
    let rows = q.query_map(params![now, rules], |r| {
        Ok((
            [r.get::<_, i64>(0)?, r.get(1)?, r.get(6)?],
            r.get::<_, Kind>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, bool>(7)?,
            r.get::<_, bool>(8)?,
            r.get::<_, Option<String>>(9)?,
        ))
    })?;
    rows.map(|row| {
        let ([id, channel, attempts], kind, url, secret, payload, issue, sdk, config) = row?;
        let mut due = Due {
            id,
            merged: Vec::new(),
            channel,
            to: super::attempt::channel_of(channel, kind, url, secret, config.as_deref()),
            payload,
            attempts,
        };
        if issue && let Some((digest, merged)) = digest(c, channel, attempts, now)? {
            due.payload = digest.render(kind, public_url)?;
            due.merged = merged;
        }
        if sdk {
            super::monitor_digest::render(c, &mut due, kind, now)?;
        }
        Ok(due)
    })
    .collect()
}

/// The digest of the issue rows of `channel` due with its oldest one, with
/// the IDs of the rows after the first, read in one query so the rows marked
/// sent are the rows the body shows. `None` when the oldest goes out alone.
/// Only one group of a channel has been tried at a time, because only its
/// oldest row is sent, so the rows with the oldest one's `attempts` are the
/// rows of a failed digest, or of windows that have ended.
fn digest(
    c: &Connection,
    channel: i64,
    attempts: i64,
    now: Timestamp,
) -> Result<Option<(Digest, Vec<i64>)>> {
    let mut q = c.prepare(
        "SELECT id,created_at,type,issue FROM notifications WHERE channel_id=?1
         AND issue IS NOT NULL AND sent_at IS NULL AND failed_at IS NULL
         AND attempts=?2 AND next_at<=?3 ORDER BY id",
    )?;
    let rows = q.query_map(params![channel, attempts, now], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Timestamp>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut first = None;
    let mut entries = Vec::new();
    let mut merged = Vec::new();
    for row in rows {
        let (id, at, kind, held) = row?;
        if first.is_some() {
            merged.push(id);
        }
        first.get_or_insert((id, at));
        let Held { project, issue } = serde_json::from_str(&held)
            .with_context(|| format!("notification {id} holds no issue"))?;
        entries.push(Entry {
            regressed: kind == "issue.regressed",
            project,
            issue,
        });
    }
    Ok(match first {
        Some((id, at)) if !merged.is_empty() => Some((Digest { id, at, entries }, merged)),
        _ => None,
    })
}
