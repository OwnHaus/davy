//! What the GitHub and Linear channels share: where they send, what a
//! channel row keeps of them, the ticket a `tracker.open` row asks for, and
//! the `issue_links` row that holds one ticket per issue and channel. The
//! requests themselves are in [`super::github`] and [`super::linear`]. See
//! "GitHub and Linear" in docs/design.md.

use super::{Kind, Notice, fired::Fired};
use crate::{event::Timestamp, text, time};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

/// The start of every GitHub URL a channel stores.
const GITHUB_REPOS: &str = "https://api.github.com/repos/";
/// The one URL of every Linear channel.
pub const LINEAR_URL: &str = "https://api.linear.app/graphql";
/// The most labels a GitHub channel sets, and the most characters of each,
/// GitHub's own limit for a label's name.
const MAX_LABELS: usize = 10;
const MAX_LABEL: usize = 50;
/// The most characters of a ticket's title.
const MAX_TITLE: usize = 200;
/// The most characters of a link Davy stores from an answer.
pub(super) const MAX_LINK: usize = 300;

/// Migration 44. `config` holds the GitHub labels and the Linear team; a
/// link names its channel without a foreign key, so it outlives it.
pub const MIGRATION: &str = "ALTER TABLE channels ADD COLUMN config TEXT;
CREATE TABLE issue_links(issue_id INTEGER NOT NULL REFERENCES issues(id), channel_id INTEGER NOT NULL,
  kind TEXT NOT NULL, state TEXT NOT NULL CHECK(state IN ('opening','open')), url TEXT, external_id TEXT,
  created_at INTEGER NOT NULL, created_by TEXT NOT NULL, PRIMARY KEY(issue_id, channel_id)) WITHOUT ROWID;
CREATE INDEX issue_links_channel ON issue_links(channel_id);";

/// What takes migration 44 back, for the tests that build an older store.
pub const UNDO: &str = "DROP INDEX issue_links_channel; DROP TABLE issue_links; \
ALTER TABLE channels DROP COLUMN config;";

/// Migration 45. The round of an issue and a tracker channel counts the
/// tickets a person forgot there, so the next one gets another id, see
/// [`ticket_id`]; `failed_at` and `failed` say why the last try failed for
/// good, until a person forgets a ticket there. No foreign key names the
/// channel, as in `issue_links`.
pub const ROUNDS: &str =
    "CREATE TABLE issue_link_rounds(issue_id INTEGER NOT NULL REFERENCES issues(id),
  channel_id INTEGER NOT NULL, round INTEGER NOT NULL DEFAULT 0, failed_at INTEGER, failed TEXT,
  PRIMARY KEY(issue_id, channel_id)) WITHOUT ROWID;";

/// What takes migration 45 back.
pub const ROUNDS_UNDO: &str = "DROP TABLE issue_link_rounds;";

/// What takes migrations 48 to 43 back, for the tests that build a store
/// from before alert rules.
#[cfg(test)]
pub fn undo_through_rules() -> String {
    format!(
        "{} {} {} {ROUNDS_UNDO} {UNDO} {}",
        crate::metrics::migration::UNDO,
        crate::accounts::sso::ROLES_UNDO,
        crate::accounts::sso::SIDS_UNDO,
        crate::rules::store::UNDO
    )
}

/// The round of an issue and channel, 0 before any.
pub(super) const ROUND: &str =
    "SELECT round FROM issue_link_rounds WHERE issue_id=?1 AND channel_id=?2";
/// Starts the next round after a person forgot the ticket, and drops an
/// older failure, which a ticket that opened since answered.
pub(super) const NEXT_ROUND: &str = "INSERT INTO issue_link_rounds(issue_id,channel_id,round)
     VALUES (?1,?2,1) ON CONFLICT DO UPDATE SET round=round+1,failed_at=NULL,failed=NULL";
/// Keeps why the last try failed for good, for the issue's page, unless
/// the issue is gone.
pub(super) const FAILED: &str =
    "INSERT INTO issue_link_rounds(issue_id,channel_id,failed_at,failed)
     SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM issues WHERE id=?1)
     ON CONFLICT DO UPDATE SET failed_at=excluded.failed_at,failed=excluded.failed";

/// The round of `issue` on `channel`: how many of its tickets there a
/// person forgot.
pub(super) fn round(c: &Connection, issue: i64, channel: i64) -> Result<i64> {
    Ok(c.prepare_cached(ROUND)?
        .query_row([issue, channel], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}

/// A GitHub repository, `OWNER/REPO`, as GitHub allows the names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    owner: String,
    name: String,
}

impl Repo {
    /// The repository `s` names, or why it names none.
    pub fn parse(s: &str) -> Result<Self, String> {
        let refused = || {
            format!(
                "{} is not a GitHub repository: give OWNER/REPO, such as acme/shop",
                crate::rules::words::quoted(s)
            )
        };
        let (owner, name) = s.split_once('/').ok_or_else(refused)?;
        let owner_ok = (1..=39).contains(&owner.len())
            && owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        let name_ok = (1..=100).contains(&name.len())
            && !matches!(name, "." | "..")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !owner_ok || !name_ok {
            return Err(refused());
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    /// The repository of a stored URL, `None` for one Davy did not store.
    #[must_use]
    pub fn of_url(url: &str) -> Option<Self> {
        let path = url.strip_prefix(GITHUB_REPOS)?.strip_suffix("/issues")?;
        Self::parse(path).ok()
    }

    /// The URL its issues are opened at.
    #[must_use]
    pub fn url(&self) -> String {
        format!("{GITHUB_REPOS}{}/{}/issues", self.owner, self.name)
    }

    /// `acme/shop`.
    #[must_use]
    pub fn as_str(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// A Linear team by its UUID, in lower case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Team(String);

impl Team {
    pub fn parse(s: &str) -> Result<Self, String> {
        uuid::Uuid::try_parse(s)
            .ok()
            .filter(|_| s.len() == 36)
            .map(|u| Self(u.hyphenated().to_string()))
            .ok_or_else(|| {
                "a Linear team is given by its UUID, such as 9cfb482a-81e3-4154-b5b9-2c805e70a726: \
                 Linear shows it with the command \"Copy model UUID\" on the team's settings"
                    .to_owned()
            })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A GitHub label given with `--label`, or why it is none.
pub fn label(s: &str) -> Result<String, String> {
    let count = s.chars().count();
    if count == 0 || count > MAX_LABEL || s.trim() != s || s.chars().any(text::invisible) {
        return Err(format!(
            "a GitHub label has 1 to {MAX_LABEL} characters a person can see, without spaces around them"
        ));
    }
    Ok(s.to_owned())
}

/// The labels of a GitHub channel, or why there are too many.
pub fn labels(given: &[String]) -> Result<Vec<String>, String> {
    if given.len() > MAX_LABELS {
        return Err(format!(
            "a GitHub channel sets at most {MAX_LABELS} labels, and got {}",
            given.len()
        ));
    }
    let mut labels = Vec::new();
    for l in given {
        let l = label(l)?;
        if !labels.contains(&l) {
            labels.push(l);
        }
    }
    Ok(labels)
}

/// The `config` column of a tracker channel: JSON that holds no secret.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

impl Config {
    /// The config of a stored row, or why it cannot be one.
    pub fn read(stored: Option<&str>) -> Result<Self, String> {
        let config: Self = match stored {
            Some(s) => serde_json::from_str(s).map_err(|_not_json| "its config is not readable")?,
            None => Self::default(),
        };
        labels(&config.labels)?;
        Ok(config)
    }
}

/// A ticket a tracker opened: its page, when the answer named one Davy
/// trusts, and its id there, `#482` or `ENG-482`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub url: Option<String>,
    pub id: String,
}

/// `url` when it is a page of `host` over https, with no port and no user,
/// so a link in the UI leads only where the tracker is.
pub(super) fn trusted(url: &str, host: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    (url.len() <= MAX_LINK
        && parsed.scheme() == "https"
        && parsed.host_str() == Some(host)
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then(|| parsed.to_string())
}

/// What a `tracker.open` or test row of a tracker holds: no credential,
/// which the notifier adds when it sends.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
pub(super) enum Stored {
    /// Open one ticket for issue `issue`.
    Open {
        issue: i64,
        title: String,
        body: String,
        /// When the row was queued: a GitHub lookup lists issues since.
        created: Timestamp,
        /// `davy:<ticket id>`, the end of a GitHub body, see [`ticket_id`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        marker: Option<String>,
        /// The UUID Linear gets as the issue's own id, see [`ticket_id`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// A test: read, and open nothing.
    Read,
}

impl Stored {
    pub(super) fn parse(payload: &str) -> Option<Self> {
        serde_json::from_str(payload).ok()
    }
}

/// The stored row of `notice` for a tracker channel of `kind`, queued at
/// `at`. An error for a notice a tracker does not take, which
/// [`Kind::takes`] keeps from it.
pub(super) fn stored(
    notice: &Notice,
    kind: Kind,
    project: Option<&str>,
    at: Timestamp,
) -> serde_json::Result<String> {
    let stored = match notice {
        Notice::TrackerOpen { fired, id } => {
            let marker = (kind == Kind::GitHub).then(|| format!("davy:{id}"));
            let issue = fired.subject.issue().ok_or_else(|| {
                serde::ser::Error::custom("a tracker opens tickets for issues only")
            })?;
            Stored::Open {
                issue: issue.id,
                title: title(&issue.title, issue.id),
                body: body(fired, project, marker.as_deref()),
                created: at,
                id: (kind == Kind::Linear).then(|| id.clone()),
                marker,
            }
        }
        Notice::Test => Stored::Read,
        other => {
            return Err(serde::ser::Error::custom(format_args!(
                "a tracker channel takes no {}",
                other.kind()
            )));
        }
    };
    serde_json::to_string(&stored)
}

/// A ticket's title: the issue's, with every control character and bidi
/// mark a space and a zero-width space after each `@` and `#`, so no
/// tracker reads a mention or a reference to another issue, then cut, so
/// the escapes count against the length. An empty title becomes
/// `Davy issue 91`.
pub(super) fn title(title: &str, issue: i64) -> String {
    let line = text::printable(title, ' ');
    let line = line.trim();
    if line.is_empty() {
        return format!("Davy issue {issue}");
    }
    line.replace('@', "@\u{200B}")
        .replace('#', "#\u{200B}")
        .chars()
        .take(MAX_TITLE)
        .collect()
}

/// A ticket's body: Davy's own words and the link to the issue, then the
/// details from the event's sender in a fenced block longer than any run
/// of backticks in them, so they render no link, image or mention, and
/// for GitHub the marker a lookup finds the ticket by.
pub(super) fn body(fired: &Fired, project: Option<&str>, marker: Option<&str>) -> String {
    let issue = fired.subject.issue().map_or(0, |i| i.id);
    let of = project.map(|p| format!(" of {p}")).unwrap_or_default();
    let details = fired
        .details()
        .into_iter()
        .filter(|(name, _)| *name != "link")
        .map(|(name, value)| format!("{name}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    let fence = "`".repeat(longest_run(&details, '`').max(2) + 1);
    let mut body = format!(
        "Davy opened this issue: alert rule {} fired for issue {issue}{of}.\n\n{}\n\n{fence}\n{details}\n{fence}\n",
        fired.rule.id, fired.link
    );
    if let Some(marker) = marker {
        body.push_str("\n<!-- ");
        body.push_str(marker);
        body.push_str(" -->\n");
    }
    body
}

/// The most `c` in a row in `s`.
pub(super) fn longest_run(s: &str, c: char) -> usize {
    let (mut most, mut run) = (0, 0);
    for ch in s.chars() {
        run = if ch == c { run + 1 } else { 0 };
        most = most.max(run);
    }
    most
}

/// Whether a listed issue's body is the one of `marker`: it holds it
/// anywhere, as a person who edits the ticket may add text after it.
pub(super) fn marked(body: &str, marker: &str) -> bool {
    body.contains(&format!("<!-- {marker} -->"))
}

/// The id of the one ticket of `issue` on `channel`, which was added at
/// `added`, in round `round`: a UUID v4 from a hash of the four, so every
/// row of the pair in a round, one queued after an earlier row failed
/// included, sends the same Linear id and GitHub marker and finds a ticket
/// an earlier try opened unseen. A ticket a person forgot starts the next
/// round, so the next one is a new ticket, not the forgotten one found
/// again. Round 0 hashes what it did before rounds. Channel ids are never
/// reused, and `added` keeps two servers apart.
pub(super) fn ticket_id(issue: i64, channel: i64, added: Timestamp, round: i64) -> String {
    let text = if round == 0 {
        format!("davy ticket {issue} {channel} {added}")
    } else {
        format!("davy ticket {issue} {channel} {added} {round}")
    };
    let hash = blake3::hash(text.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .hyphenated()
        .to_string()
}

/// Queues a ticket for the issue `notice` fired for, on tracker channel
/// `channel` of `kind`, unless the issue already has a link there: inserts
/// its `opening` link and queues `tracker.open` in the transaction of the
/// firing. False when nothing was queued: no issue, a link already, or a
/// full outbox, which takes the new link back.
pub(super) fn open(
    c: &Connection,
    channel: i64,
    kind: Kind,
    about: (i64, &str),
    notice: &Notice,
    at: Timestamp,
) -> Result<bool> {
    let Notice::RuleFired(fired) = notice else {
        return Ok(false);
    };
    let Some(issue) = fired.subject.issue() else {
        return Ok(false);
    };
    let inserted = c
        .prepare_cached(
            "INSERT OR IGNORE INTO issue_links(issue_id,channel_id,kind,state,created_at,created_by)
             VALUES (?1,?2,?3,'opening',?4,?5)",
        )?
        .execute(params![
            issue.id,
            channel,
            kind,
            at,
            format!("rule {}", fired.rule.id)
        ])?;
    if inserted == 0 {
        return Ok(false);
    }
    let added: Timestamp = c
        .prepare_cached("SELECT created_at FROM channels WHERE id=?1")?
        .query_row([channel], |r| r.get(0))?;
    let ticket = Notice::TrackerOpen {
        fired: fired.clone(),
        id: ticket_id(issue.id, channel, added, round(c, issue.id, channel)?),
    };
    let queued = super::store::queue(c, channel, kind, Some(about), &ticket, at)?;
    if !queued {
        forget(c, issue.id, channel)?;
    }
    Ok(queued)
}

/// Deletes the `opening` link of `issue` on `channel`, so a later firing
/// can try again.
fn forget(c: &Connection, issue: i64, channel: i64) -> Result<()> {
    c.prepare_cached(
        "DELETE FROM issue_links WHERE issue_id=?1 AND channel_id=?2 AND state='opening'",
    )?
    .execute([issue, channel])?;
    Ok(())
}

/// The channel and issue of outbox row `row` when it is a `tracker.open`.
fn ticket_row(c: &Connection, row: i64) -> Result<Option<(i64, i64)>> {
    let found: Option<(i64, String)> = c
        .prepare_cached(
            "SELECT channel_id,payload FROM notifications WHERE id=?1 AND type='tracker.open'",
        )?
        .query_row([row], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(
        found.and_then(|(channel, payload)| match Stored::parse(&payload)? {
            Stored::Open { issue, .. } => Some((channel, issue)),
            Stored::Read => None,
        }),
    )
}

/// Stores the ticket `link` that row `row` opened or found, in the
/// transaction that marks the row sent.
pub(super) fn linked(c: &Connection, row: i64, link: &Link) -> Result<()> {
    if let Some((channel, issue)) = ticket_row(c, row)? {
        c.prepare_cached(
            "UPDATE issue_links SET state='open',url=?3,external_id=?4
             WHERE issue_id=?1 AND channel_id=?2 AND state='opening'",
        )?
        .execute(params![issue, channel, link.url, link.id])?;
    }
    Ok(())
}

/// Deletes the `opening` link of row `row`, which failed for good at `at`
/// with `error`, so a later firing can try again in the same round, and
/// keeps why for the issue's page.
pub(super) fn abandoned(c: &Connection, row: i64, at: Timestamp, error: &str) -> Result<()> {
    if let Some((channel, issue)) = ticket_row(c, row)? {
        forget(c, issue, channel)?;
        c.prepare_cached(FAILED)?
            .execute(params![issue, channel, at, error])?;
    }
    Ok(())
}

/// A ticket of an issue, as `issue_context` shows it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Opened {
    /// `github` or `linear`.
    pub tracker: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub id: String,
    pub opened_at: String,
}

/// The open tickets of `issue`, the oldest first. One still `opening`
/// names no ticket yet, so it is left out.
pub fn links(c: &Connection, issue: i64) -> Result<Vec<Opened>> {
    Ok(c.prepare_cached(
        "SELECT kind,url,external_id,created_at FROM issue_links
             WHERE issue_id=?1 AND state='open' ORDER BY created_at,channel_id",
    )?
    .query_map([issue], |r| {
        Ok(Opened {
            tracker: r.get(0)?,
            url: r.get(1)?,
            id: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            opened_at: time::rfc3339_ms(r.get(3)?),
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}
