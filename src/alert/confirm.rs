//! E-mail recipients who confirm before a channel mails them. Whoever adds
//! a channel picks the address, so without this a server could be made to
//! send alerts to anyone. With `--confirm-email-recipients` a new e-mail
//! channel stays unconfirmed until its recipient opens the link Davy mails,
//! and it gets no notice until then. Whether a new channel waits is decided
//! as it is stored, by whether the server asked recipients once
//! (`confirm_asks`), so nothing changes for a server whose channels only
//! its operator adds, and the CLI needs no running server. From the first
//! start with the flag on the database remembers it, and only a recipient
//! or the operator confirms what waits.
//!
//! The link holds a random token, kept only as a hash, that works once and
//! for [`LINK_MS`]. One mailbox, by its [`key`], gets at most one
//! confirmation mail per [`RESEND_MS`], whatever channels name it, so
//! removing and adding a channel sends no more mail than resending does.
//! The server sends at most [`MAILS_PER_HOUR`] in all.

use crate::{event::Timestamp, store::Outcome};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _, params};
use std::collections::HashSet;

/// Every channel stored before confirmation existed was added by its
/// operator and already gets alerts, so it counts as confirmed. A row of
/// `confirmations` is one confirmation mail, with the [`key`] of its
/// address. It keeps its key for an hour after its channel is gone or its
/// link was replaced, as the record that limits the next mails. A mail the
/// SMTP server refused is marked `failed`: it reached nobody, so it counts
/// for neither the server's mails of the hour nor `davy channel resend`,
/// but it spaces the server's own tries for its mailbox an hour apart. The
/// row of `confirm_asks` says the server asked recipients once.
pub const MIGRATION: &str = "ALTER TABLE channels ADD COLUMN confirmed_at INTEGER;
UPDATE channels SET confirmed_at=created_at;
CREATE TABLE confirmations(id INTEGER PRIMARY KEY, channel_id INTEGER, mailbox TEXT NOT NULL, hash BLOB UNIQUE, expires_at INTEGER NOT NULL, sent_at INTEGER NOT NULL, failed INTEGER NOT NULL DEFAULT 0);
CREATE INDEX confirmations_channel ON confirmations(channel_id);
CREATE INDEX confirmations_mailbox ON confirmations(mailbox, sent_at);
CREATE INDEX confirmations_sent ON confirmations(sent_at);
CREATE TABLE confirm_asks(id INTEGER PRIMARY KEY CHECK(id=1), since INTEGER NOT NULL);";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP TABLE confirm_asks; DROP TABLE confirmations; ALTER TABLE channels DROP COLUMN confirmed_at;";

/// How long a link works: a recipient may read the mail the next morning.
pub const LINK_MS: i64 = 24 * 60 * 60 * 1000;
/// How long a mailbox waits for its next confirmation mail.
pub const RESEND_MS: i64 = HOUR_MS;
/// The confirmation mails the server sends in an hour, whatever the
/// mailboxes. Whoever can add channels reaches this many strangers an hour
/// at most, and an operator who adds more recipients waits an hour.
pub const MAILS_PER_HOUR: i64 = 20;
/// The mails a channel gets without the operator: the first, and one more
/// once its link expired, for a mail lost between storing its link and
/// sending it. `davy channel resend` starts the count again.
pub const AUTO_LINKS: i64 = 2;
/// The one answer for every link that does not confirm, so the page tells
/// a guesser nothing about which tokens or channels exist.
pub const NOT_VALID: &str =
    "This link is not valid: it expired, was used, or a newer one was sent.";
const HOUR_MS: i64 = 60 * 60 * 1000;

/// A write the confirmation flow asks of the writer.
#[derive(Debug)]
pub enum Change {
    /// The confirmation mail with the token of `hash` is about to go to
    /// `address` for `channel`. Refused when the channel needs none, when
    /// it has a link that works or had [`AUTO_LINKS`], or when its mailbox
    /// or the server had too many mails this hour.
    Issue {
        channel: i64,
        address: String,
        hash: [u8; 32],
        at: Timestamp,
    },
    /// The mail of [`Change::Issue`] was not sent, so the channel wants
    /// another one once its mailbox may have one.
    Unsent { channel: i64 },
    /// A recipient opened the link of the token with `hash`.
    Open { hash: [u8; 32], at: Timestamp },
    /// The server asks recipients, from `at` on. The first one confirms
    /// every channel that waits, as it was added while the server did not
    /// ask.
    Ask { at: Timestamp },
    /// The server does not ask recipients, so every waiting channel is
    /// confirmed, unless the server asked before: then only the operator
    /// confirms them, with [`vouch`].
    Trust { at: Timestamp },
}

/// The address as the limits count it, so that spellings of one mailbox
/// share one: lowercase, without a `+tag`, which most providers deliver to
/// the untagged mailbox, and with an IDNA domain in its ASCII form. Gmail
/// also ignores dots in the name, and `googlemail.com` is `gmail.com`.
#[must_use]
pub fn key(address: &str) -> String {
    let (local, domain) = address.rsplit_once('@').unwrap_or((address, ""));
    let local = local
        .split_once('+')
        .map_or(local, |(mailbox, _tag)| mailbox)
        .to_lowercase();
    let domain = match url::Host::parse(domain) {
        Ok(url::Host::Domain(ascii)) => ascii,
        _ => domain.to_lowercase(),
    };
    if matches!(domain.as_str(), "gmail.com" | "googlemail.com") {
        return format!("{}@gmail.com", local.replace('.', ""));
    }
    format!("{local}@{domain}")
}

/// Applies `change`. The inner error is a refusal.
pub fn apply(c: &Connection, change: &Change) -> Result<Outcome> {
    match change {
        Change::Issue {
            channel,
            address,
            hash,
            at,
        } => issue(c, *channel, address, hash, *at),
        Change::Unsent { channel } => {
            c.execute(
                "UPDATE confirmations SET failed=1 WHERE channel_id=?1 AND hash IS NOT NULL",
                [channel],
            )?;
            detach(c, *channel)?;
            Ok(Ok(()))
        }
        Change::Open { hash, at } => open(c, hash, *at),
        Change::Ask { at } => {
            // What waits from before the server asked was added while it
            // did not, so it is confirmed like every channel then.
            if c.execute(
                "INSERT OR IGNORE INTO confirm_asks(id,since) VALUES (1,?1)",
                [at],
            )? == 1
            {
                confirm_waiting(c, *at)?;
            }
            Ok(Ok(()))
        }
        Change::Trust { at } => {
            if !asks(c)? {
                confirm_waiting(c, *at)?;
            }
            Ok(Ok(()))
        }
    }
}

fn confirm_waiting(c: &Connection, at: Timestamp) -> Result<usize> {
    let confirmed = c.execute(
        "UPDATE channels SET confirmed_at=?1 WHERE confirmed_at IS NULL",
        [at],
    )?;
    c.execute(
        "UPDATE confirmations SET channel_id=NULL,hash=NULL WHERE channel_id IS NOT NULL",
        [],
    )?;
    Ok(confirmed)
}

fn issue(
    c: &Connection,
    channel: i64,
    address: &str,
    hash: &[u8; 32],
    at: Timestamp,
) -> Result<Outcome> {
    c.execute(
        "DELETE FROM confirmations WHERE channel_id IS NULL AND sent_at<=?1",
        [at.saturating_sub(HOUR_MS.max(RESEND_MS))],
    )?;
    // A link that expired stops counting as one, but its row still counts
    // against AUTO_LINKS.
    c.execute(
        "UPDATE confirmations SET hash=NULL WHERE channel_id=?1 AND expires_at<=?2",
        params![channel, at],
    )?;
    let issued = c.execute(
        "INSERT INTO confirmations(channel_id,mailbox,hash,expires_at,sent_at)
         SELECT ?1,?2,?3,?4,?5 WHERE EXISTS (SELECT 1 FROM channels WHERE id=?1 AND kind='email'
           AND confirmed_at IS NULL AND url='mailto:'||?6)
         AND NOT EXISTS (SELECT 1 FROM confirmations WHERE channel_id=?1 AND hash IS NOT NULL)
         AND (SELECT count(*) FROM confirmations WHERE channel_id=?1)<?7
         AND NOT EXISTS (SELECT 1 FROM confirmations WHERE mailbox=?2 AND sent_at>?5-?8)
         AND (SELECT count(*) FROM confirmations WHERE sent_at>?5-?9 AND failed=0)<?10",
        params![
            channel,
            key(address),
            &hash[..],
            at.saturating_add(LINK_MS),
            at,
            address,
            AUTO_LINKS,
            RESEND_MS,
            HOUR_MS,
            MAILS_PER_HOUR
        ],
    )?;
    Ok(if issued == 1 {
        Ok(())
    } else {
        Err(format!("channel {channel} wants no confirmation mail now"))
    })
}

/// Confirms the channel of the token with `hash` and forgets the token, so
/// a link works once. The row stays an hour, so it still counts against the
/// limits.
fn open(c: &Connection, hash: &[u8; 32], at: Timestamp) -> Result<Outcome> {
    let channel: Option<i64> = c
        .query_row(
            "SELECT k.channel_id FROM confirmations k JOIN channels ch ON ch.id=k.channel_id
             WHERE k.hash=?1 AND k.expires_at>?2 AND ch.confirmed_at IS NULL",
            params![&hash[..], at],
            |r| r.get(0),
        )
        .optional()?;
    let Some(channel) = channel else {
        return Ok(Err(NOT_VALID.to_owned()));
    };
    c.execute(
        "UPDATE channels SET confirmed_at=?2 WHERE id=?1",
        params![channel, at],
    )?;
    detach(c, channel)?;
    Ok(Ok(()))
}

/// Whether the token with `hash` would confirm a channel at `now`, read
/// before a press costs a write.
pub fn live(c: &Connection, hash: &[u8; 32], now: Timestamp) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM confirmations k JOIN channels ch ON ch.id=k.channel_id
         WHERE k.hash=?1 AND k.expires_at>?2 AND ch.confirmed_at IS NULL)",
        params![&hash[..], now],
        |r| r.get(0),
    )?)
}

/// Cuts the mails of `channel` loose from it: their links stop working and
/// they only limit the next mails. Also for a channel that is removed, so a
/// later channel with its ID gets none of them.
pub fn detach(c: &Connection, channel: i64) -> Result<()> {
    c.execute(
        "UPDATE confirmations SET channel_id=NULL,hash=NULL WHERE channel_id=?1",
        [channel],
    )?;
    Ok(())
}

/// Whether a channel waits for confirmation.
pub fn pending(c: &Connection) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM channels WHERE confirmed_at IS NULL)",
        [],
        |r| r.get(0),
    )?)
}

/// Whether the server asked recipients once. Until the operator confirms
/// every waiting channel with [`vouch`], a server that stops asking leaves
/// them waiting.
pub fn asks(c: &Connection) -> Result<bool> {
    Ok(
        c.query_row("SELECT EXISTS(SELECT 1 FROM confirm_asks)", [], |r| {
            r.get(0)
        })?,
    )
}

/// The operator confirms channel `id`, or with `None` every waiting channel
/// and forgets that the server asked, so a server without
/// `--confirm-email-recipients` confirms new channels itself again. Returns
/// how many it confirmed. The inner error is a refusal.
pub fn vouch(
    c: &Connection,
    id: Option<i64>,
    at: Timestamp,
) -> Result<std::result::Result<usize, String>> {
    let Some(id) = id else {
        c.execute("DELETE FROM confirm_asks", [])?;
        return Ok(Ok(confirm_waiting(c, at)?));
    };
    let confirmed: Option<bool> = c
        .query_row(
            "SELECT confirmed_at IS NOT NULL FROM channels WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    match confirmed {
        None => Ok(Err(format!("no channel {id}"))),
        Some(true) => Ok(Err(format!("channel {id} is confirmed"))),
        Some(false) => {
            c.execute(
                "UPDATE channels SET confirmed_at=?2 WHERE id=?1",
                params![id, at],
            )?;
            detach(c, id)?;
            Ok(Ok(1))
        }
    }
}

/// The unconfirmed e-mail channels to mail at `now`, with their address:
/// those without a link that works and with fewer than [`AUTO_LINKS`], one
/// per mailbox that may have a mail, and no more than the server may still
/// send this hour.
pub fn wanted(c: &Connection, now: Timestamp) -> Result<Vec<(i64, String)>> {
    let (sent, _) = sent_this_hour(c, now)?;
    let room = usize::try_from(MAILS_PER_HOUR.saturating_sub(sent)).unwrap_or(0);
    let mut q = c.prepare(
        "SELECT ch.id,substr(ch.url,8) FROM channels ch
         WHERE ch.kind='email' AND ch.confirmed_at IS NULL
         AND NOT EXISTS (SELECT 1 FROM removed_projects r WHERE r.id=ch.project_id)
         AND NOT EXISTS (SELECT 1 FROM confirmations k WHERE k.channel_id=ch.id AND k.expires_at>?1)
         AND (SELECT count(*) FROM confirmations k WHERE k.channel_id=ch.id)<?2
         ORDER BY ch.id",
    )?;
    let channels = q
        .query_map(params![now, AUTO_LINKS], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    let mut mailboxes = HashSet::new();
    let mut wanted = Vec::new();
    for (id, address) in channels {
        if wanted.len() >= room {
            break;
        }
        let mailbox = key(&address);
        if last_mail(c, &mailbox, true)?.is_none_or(|last| last <= now.saturating_sub(RESEND_MS))
            && mailboxes.insert(mailbox)
        {
            wanted.push((id, address));
        }
    }
    Ok(wanted)
}

/// The mails the server sent in the hour before `now`, without those the
/// SMTP server refused, and when the oldest of them was sent.
fn sent_this_hour(c: &Connection, now: Timestamp) -> Result<(i64, Option<Timestamp>)> {
    Ok(c.query_row(
        "SELECT count(*),min(sent_at) FROM confirmations WHERE sent_at>?1 AND failed=0",
        [now.saturating_sub(HOUR_MS)],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// When `mailbox` last had a mail, with `failed` also one that the SMTP
/// server refused.
fn last_mail(c: &Connection, mailbox: &str, failed: bool) -> Result<Option<Timestamp>> {
    Ok(c.query_row(
        "SELECT max(sent_at) FROM confirmations WHERE mailbox=?1 AND (?2 OR failed=0)",
        params![mailbox, failed],
        |r| r.get(0),
    )?)
}

/// Replaces the link of e-mail channel `id` with a new one, which the
/// server mails, and says when. A mail the SMTP server refused does not
/// count. The inner error is a refusal: no such channel, one that is
/// confirmed, or a mailbox that had a mail less than [`RESEND_MS`] ago.
pub fn resend(
    c: &Connection,
    id: i64,
    now: Timestamp,
) -> Result<std::result::Result<String, String>> {
    let row: Option<(String, bool, String, bool)> = c
        .query_row(
            "SELECT ch.kind,ch.confirmed_at IS NOT NULL,substr(ch.url,8),
             EXISTS(SELECT 1 FROM confirmations k WHERE k.channel_id=ch.id AND k.hash IS NOT NULL AND k.expires_at>?2)
             FROM channels ch WHERE ch.id=?1",
            params![id, now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((kind, confirmed, address, works)) = row else {
        return Ok(Err(format!("no channel {id}")));
    };
    if kind != "email" {
        return Ok(Err(format!("channel {id} is not an e-mail channel")));
    }
    if confirmed {
        return Ok(Err(format!("channel {id} is confirmed")));
    }
    let mailbox = key(&address);
    if let Some(last) =
        last_mail(c, &mailbox, false)?.filter(|last| *last > now.saturating_sub(RESEND_MS))
    {
        let minutes = minutes_until(last.saturating_add(RESEND_MS), now);
        let why = if works {
            "and its link still works"
        } else {
            "for this or another channel"
        };
        return Ok(Err(format!(
            "a confirmation mail went to {address} less than an hour ago {why}, try again in {minutes} min"
        )));
    }
    c.execute(
        "DELETE FROM confirmations WHERE mailbox=?1 AND failed=1",
        [&mailbox],
    )?;
    detach(c, id)?;
    Ok(Ok(match sent_this_hour(c, now)? {
        (sent, Some(oldest)) if sent >= MAILS_PER_HOUR => format!(
            "the server sent its {MAILS_PER_HOUR} confirmation mails of the last hour, \
             so a running server mails the new link to {address} in {} min at the soonest",
            minutes_until(oldest.saturating_add(HOUR_MS), now)
        ),
        _ => format!(
            "a running server with --confirm-email-recipients mails the new link to {address} now"
        ),
    }))
}

/// Whole minutes from `now` to `at`, rounded up.
fn minutes_until(at: Timestamp, now: Timestamp) -> i64 {
    (at.saturating_sub(now) + 59_999).div_euclid(60_000)
}

#[cfg(test)]
#[path = "confirm_tests.rs"]
mod tests;
