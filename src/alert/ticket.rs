//! A ticket a person opens by hand from an issue's page in the web UI, on
//! a GitHub or Linear channel, and a link a person forgets. Both run in
//! the writer, behind `--unstable-rules`, with the person's ledger row.
//! Every check runs before the first write, so a refusal changes nothing.
//! See "Web UI" under "Alert rules and integrations" in docs/design.md.

use super::{
    Kind,
    notice::one_line,
    store::{MAX_UNSENT, unsent},
    tracker::{NEXT_ROUND, Stored, longest_run, round, ticket_id, title},
};
use crate::{event::Timestamp, time};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Serialize;

/// The issue and the channel a by-hand change was about, for its ledger
/// row: the issue's project and the tracker's kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct About {
    pub slug: String,
    pub kind: Kind,
}

/// A ticket of an issue as its page shows it, one still opening included.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "IssueLink"))]
pub struct Link {
    pub channel: i64,
    /// `github` or `linear`.
    #[cfg_attr(test, ts(as = "Kind"))]
    pub tracker: &'static str,
    /// `opening` until the tracker answered, then `open`.
    pub state: String,
    /// The ticket's page, an https page of the tracker's host only.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub url: Option<String>,
    /// `#482` on GitHub, `ENG-12` on Linear, once open.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub id: Option<String>,
    pub opened_at: String,
    /// The person's e-mail, or `rule 7`.
    pub by: String,
}

/// A tracker channel the issue has no ticket in yet, which a person may
/// open one in: its kind and where it opens, never its URL or key.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "IssueTracker"))]
pub struct Tracker {
    pub channel: i64,
    #[cfg_attr(test, ts(as = "Kind"))]
    pub kind: &'static str,
    /// `acme/shop` for GitHub, the start of the team's id for Linear.
    pub to: String,
    /// When the last ticket asked for here failed for good, and why: the
    /// tracker's answer, cut. Gone once a person forgets a ticket here.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub failed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub failed: Option<String>,
}

/// Every link of `issue`, opening ones included, the oldest first.
pub fn links(c: &Connection, issue: i64) -> Result<Vec<Link>> {
    Ok(c.prepare_cached(
        "SELECT channel_id,kind,state,url,external_id,created_at,created_by FROM issue_links
         WHERE issue_id=?1 ORDER BY created_at,channel_id",
    )?
    .query_map([issue], |r| {
        Ok(Link {
            channel: r.get(0)?,
            tracker: r.get::<_, Kind>(1)?.as_str(),
            state: r.get(2)?,
            url: r.get(3)?,
            id: r.get(4)?,
            opened_at: time::rfc3339_ms(r.get(5)?),
            by: r.get(6)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}

/// The confirmed tracker channels of the project of `issue` or of every
/// project that hold no link of `issue`, by id.
pub fn trackers(c: &Connection, issue: i64) -> Result<Vec<Tracker>> {
    type Row = (
        i64,
        Kind,
        String,
        Option<String>,
        Option<Timestamp>,
        Option<String>,
    );
    let rows: Vec<Row> = c
        .prepare_cached(TRACKERS)?
        .query_map([issue], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows
        .into_iter()
        .map(|(channel, kind, url, config, failed_at, failed)| Tracker {
            channel,
            kind: kind.as_str(),
            to: super::store::to(kind, &url, config.as_deref()).unwrap_or_else(|| "?".to_owned()),
            failed_at: failed_at.map(time::rfc3339_ms),
            failed,
        })
        .collect())
}

/// The tracker channels of [`trackers`] with the failure of each round:
/// at most 100 channels exist, so the scan of `channels` is short.
pub(super) const TRACKERS: &str =
    "SELECT ch.id,ch.kind,ch.url,ch.config,r.failed_at,r.failed FROM channels ch
     LEFT JOIN issue_link_rounds r ON r.issue_id=?1 AND r.channel_id=ch.id
     WHERE ch.kind IN ('github','linear') AND ch.confirmed_at IS NOT NULL
       AND (ch.project_id IS NULL OR ch.project_id=(SELECT project_id FROM issues WHERE id=?1))
       AND NOT EXISTS(SELECT 1 FROM issue_links l WHERE l.issue_id=?1 AND l.channel_id=ch.id)
     ORDER BY ch.id";

/// The issue a ticket is for: its project, by id and slug, and what the
/// ticket says of it.
struct Issue {
    project: i64,
    slug: String,
    title: String,
    level: String,
    culprit: Option<String>,
}

fn find(c: &Connection, id: i64) -> Result<std::result::Result<Issue, String>> {
    let found = c
        .prepare_cached(
            "SELECT i.project_id,p.slug,i.title,i.level,i.culprit FROM issues i
             JOIN projects p ON p.id=i.project_id WHERE i.id=?1",
        )?
        .query_row([id], |r| {
            Ok(Issue {
                project: r.get(0)?,
                slug: r.get(1)?,
                title: r.get(2)?,
                level: r.get(3)?,
                culprit: r.get(4)?,
            })
        })
        .optional()?;
    Ok(match found {
        Some(i) if crate::removal::accepts(c, i.project)? => Ok(i),
        _ => Err(format!("no issue {id}")),
    })
}

/// Queues a ticket for `issue` on tracker channel `channel` that `by`
/// asked for at `at`, whose page is under `base`: its `opening` link and
/// its `tracker.open` row. Refused for no such issue or channel, a channel
/// that opens no tickets, is another project's or waits for its
/// confirmation, a link there already, and a full outbox.
pub fn open(
    c: &Connection,
    (issue_id, channel): (i64, i64),
    by: &str,
    base: &str,
    at: Timestamp,
) -> Result<std::result::Result<About, String>> {
    let issue = match find(c, issue_id)? {
        Ok(issue) => issue,
        Err(why) => return Ok(Err(why)),
    };
    let (kind, added) = match tracker(c, channel, &issue)? {
        Ok(found) => found,
        Err(why) => return Ok(Err(why)),
    };
    let about = About {
        slug: issue.slug.clone(),
        kind,
    };
    if let Some(state) = link_state(c, issue_id, channel)? {
        return Ok(Err(if state == "opening" {
            format!("the ticket of issue {issue_id} in channel {channel} is opening already")
        } else {
            format!("issue {issue_id} has a ticket in channel {channel} already")
        }));
    }
    if unsent(c, channel, "rule")? >= MAX_UNSENT {
        return Ok(Err(format!(
            "channel {channel} has {MAX_UNSENT} notices waiting: try again once they are sent"
        )));
    }
    c.prepare_cached(
        "INSERT INTO issue_links(issue_id,channel_id,kind,state,created_at,created_by)
         VALUES (?1,?2,?3,'opening',?4,?5)",
    )?
    .execute(params![issue_id, channel, kind, at, by])?;
    let id = ticket_id(issue_id, channel, added, round(c, issue_id, channel)?);
    let marker = (kind == Kind::GitHub).then(|| format!("davy:{id}"));
    let stored = Stored::Open {
        issue: issue_id,
        title: title(&issue.title, issue_id),
        body: body(issue_id, &issue, base, marker.as_deref()),
        created: at,
        id: (kind == Kind::Linear).then_some(id),
        marker,
    };
    c.prepare_cached(
        "INSERT INTO notifications(channel_id,type,payload,created_at,next_at,issue,project_id,firing_id)
         VALUES (?1,'tracker.open',?2,?3,?3,NULL,?4,NULL)",
    )?
    .execute(params![
        channel,
        serde_json::to_string(&stored)?,
        at,
        issue.project
    ])?;
    Ok(Ok(about))
}

/// The kind of tracker channel `channel` and when it was added, if
/// `issue` may get a ticket there.
fn tracker(
    c: &Connection,
    channel: i64,
    issue: &Issue,
) -> Result<std::result::Result<(Kind, Timestamp), String>> {
    let found: Option<(Option<i64>, Kind, bool, Timestamp)> = c
        .prepare_cached(
            "SELECT project_id,kind,confirmed_at IS NOT NULL,created_at FROM channels WHERE id=?1",
        )?
        .query_row([channel], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    Ok(match found {
        None => Err(format!("no channel {channel}")),
        Some((_, kind, ..)) if !kind.tracker() => Err(format!(
            "channel {channel} is {}, which opens no tickets: only GitHub and Linear do",
            kind.as_str()
        )),
        Some((Some(of), ..)) if of != issue.project => Err(format!(
            "channel {channel} belongs to another project than {}",
            issue.slug
        )),
        Some((_, _, false, _)) => Err(format!(
            "channel {channel} waits for its recipient to confirm it"
        )),
        Some((_, kind, true, added)) => Ok((kind, added)),
    })
}

fn link_state(c: &Connection, issue: i64, channel: i64) -> Result<Option<String>> {
    Ok(
        c.prepare_cached("SELECT state FROM issue_links WHERE issue_id=?1 AND channel_id=?2")?
            .query_row([issue, channel], |r| r.get(0))
            .optional()?,
    )
}

/// A by-hand ticket's body: Davy's words and the link to the issue, then
/// what the event's sender wrote in a fenced block longer than any run of
/// backticks in it, and for GitHub the marker a lookup finds the ticket
/// by. It does not name the person.
fn body(id: i64, issue: &Issue, base: &str, marker: Option<&str>) -> String {
    let mut details = vec![
        format!("title: {}", one_line(&issue.title)),
        format!("issue_id: {id}"),
        format!("level: {}", one_line(&issue.level)),
    ];
    details.extend(
        issue
            .culprit
            .as_deref()
            .map(|c| format!("culprit: {}", one_line(c))),
    );
    let details = details.join("\n");
    let fence = "`".repeat(longest_run(&details, '`').max(2) + 1);
    let mut body = format!(
        "Davy opened this issue: a person asked for it on the page of issue {id} of {}.\n\n{base}/ui/issues/{id}\n\n{fence}\n{details}\n{fence}\n",
        issue.slug
    );
    if let Some(marker) = marker {
        body.push_str("\n<!-- ");
        body.push_str(marker);
        body.push_str(" -->\n");
    }
    body
}

/// Forgets the open ticket of `issue` in `channel`, so a later firing or
/// a person can open another, and starts the next round, so that one is a
/// new ticket. The ticket stays in the tracker. Refused for no such link,
/// and for one still opening, whose row is queued.
pub fn unlink(
    c: &Connection,
    (issue_id, channel): (i64, i64),
) -> Result<std::result::Result<About, String>> {
    let issue = match find(c, issue_id)? {
        Ok(issue) => issue,
        Err(why) => return Ok(Err(why)),
    };
    let found: Option<(Kind, String)> = c
        .prepare_cached("SELECT kind,state FROM issue_links WHERE issue_id=?1 AND channel_id=?2")?
        .query_row([issue_id, channel], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let kind = match found {
        None => {
            return Ok(Err(format!(
                "issue {issue_id} has no ticket in channel {channel}"
            )));
        }
        Some((_, state)) if state == "opening" => {
            return Ok(Err(format!(
                "the ticket of issue {issue_id} in channel {channel} is still opening: forget it once it is open"
            )));
        }
        Some((kind, _)) => kind,
    };
    c.prepare_cached("DELETE FROM issue_links WHERE issue_id=?1 AND channel_id=?2")?
        .execute([issue_id, channel])?;
    c.prepare_cached(NEXT_ROUND)?.execute([issue_id, channel])?;
    Ok(Ok(About {
        slug: issue.slug,
        kind,
    }))
}
