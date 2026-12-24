//! What the notifier reads of a channel row to send, and what the writer
//! stores of each try: sent with a tracker's link, scheduled again, or
//! failed for good. See "Alerts" and "GitHub and Linear" in
//! docs/design.md.

use super::{Channel, Failed, Kind, Secret, Sent, retry_after, tracker};
use crate::{event::Timestamp, net::MAX_ERROR_CHARS};
use anyhow::Result;
use rusqlite::{
    Connection, OptionalExtension as _, params,
    types::{Assign, FromSql, FromSqlError, FromSqlResult, ToSql, ValueRef},
};
use std::time::Duration;

/// The shortest wait a rate limit sets, so a `retry-after: 0` cannot make
/// the notifier spin.
const MIN_WAIT: Duration = Duration::from_secs(1);
/// The longest, so a rate limit cannot hold a channel for a day.
pub(super) const MAX_WAIT: Duration = Duration::from_secs(3600);

/// The channel a row goes to, or why it cannot be sent, which fails that
/// row alone and leaves every other channel's rows due.
pub(super) fn channel_of(
    channel: i64,
    kind: Kind,
    url: String,
    secret: Option<String>,
    config: Option<&str>,
) -> Result<Channel, String> {
    // A hand edit of the store can leave what is no key, which goes
    // nowhere, as `davy doctor` says. Why it is none, its length, is for
    // `davy channel add` to say, so the row's error leaves it out.
    let key = |secret: Option<String>| {
        let invalid = || format!("{} channel {channel} has no valid key", kind.as_str());
        let secret =
            secret.ok_or_else(|| format!("{} channel {channel} has no key", kind.as_str()))?;
        super::key::parse_for(secret.as_bytes(), "it", kind).map_err(|_why| invalid())
    };
    let config = || {
        tracker::Config::read(config)
            .map_err(|why| format!("{} channel {channel}: {why}", kind.as_str()))
    };
    Ok(match (kind, secret) {
        (Kind::Webhook, Some(secret)) => Channel::Webhook {
            url,
            secret: Secret::load(secret),
        },
        (Kind::Slack, _) => Channel::Slack { url },
        (Kind::Teams, _) => Channel::Teams { url },
        (Kind::PagerDuty, secret) => Channel::PagerDuty {
            url,
            key: key(secret)?,
        },
        (Kind::GitHub, secret) => Channel::GitHub {
            url,
            token: key(secret)?,
            labels: config()?.labels,
        },
        (Kind::Linear, secret) => Channel::Linear {
            url,
            key: key(secret)?,
            team: config()?
                .team
                .ok_or_else(|| format!("linear channel {channel} has no team"))?,
        },
        (Kind::Email, _) => Channel::Email {
            to: url
                .strip_prefix("mailto:")
                .ok_or_else(|| format!("e-mail channel {channel} has no mailto: URL"))?
                .to_owned(),
        },
        (Kind::Webhook, None) => return Err(format!("webhook channel {channel} has no secret")),
    })
}

/// Records one attempt to send rows `ids` at `at`, every row of a digest
/// alike. A failure keeps the error, cut to 200 characters, and schedules
/// the next try or marks the row failed, at once for one no try can mend.
pub fn delivered(c: &Connection, ids: &[i64], at: Timestamp, result: &Sent) -> Result<()> {
    for &id in ids {
        attempted(c, id, at, result)?;
    }
    Ok(())
}

/// Marks row `id` sent at `at`, storing the ticket a tracker opened in the
/// same transaction, or records its failure. A rate limit's wait raises
/// the schedule's, never shortens it, and the try counts. A ticket's row that fails for good
/// takes its `opening` link with it.
fn attempted(c: &Connection, id: i64, at: Timestamp, result: &Sent) -> Result<()> {
    super::monitor_digest::attempted(c, id, at)?;
    let (error, again, named) = match result {
        Ok(link) => {
            c.execute(
                "UPDATE notifications SET attempts=attempts+1,sent_at=?2 WHERE id=?1",
                params![id, at],
            )?;
            if let Some(link) = link {
                tracker::linked(c, id, link)?;
            }
            return Ok(());
        }
        Err(Failed { error, again, wait }) => (
            error.chars().take(MAX_ERROR_CHARS).collect::<String>(),
            *again,
            *wait,
        ),
    };
    let Some(attempts) = c
        .query_row(
            "SELECT attempts FROM notifications WHERE id=?1",
            [id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    let attempts = attempts.saturating_add(1);
    let wait = retry_after(u32::try_from(attempts).unwrap_or(u32::MAX))
        .filter(|_| again)
        .map(|scheduled| named.map_or(scheduled, |w| w.clamp(MIN_WAIT, MAX_WAIT).max(scheduled)))
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    if let Some(wait) = wait {
        c.execute(
            "UPDATE notifications SET attempts=?2,next_at=?3,last_error=?4 WHERE id=?1",
            params![id, attempts, at.saturating_add(wait), error],
        )?;
    } else {
        tracker::abandoned(c, id, at, &error)?;
        c.execute(
            "UPDATE notifications SET attempts=?2,failed_at=?3,last_error=?4 WHERE id=?1",
            params![id, attempts, at, error],
        )?;
    }
    Ok(())
}

impl ToSql for Kind {
    fn to_sql(&self, a: Assign<'_>) -> rusqlite::Result<()> {
        self.as_str().to_sql(a)
    }
}

impl FromSql for Kind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let s = value.as_str()?;
        [
            Self::Webhook,
            Self::Slack,
            Self::Email,
            Self::Teams,
            Self::PagerDuty,
            Self::GitHub,
            Self::Linear,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == s)
        .ok_or_else(|| FromSqlError::Other(format!("unknown channel kind {s:?}").into()))
    }
}
