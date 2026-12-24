//! The doctor check `channels`: each e-mail channel whose recipient has
//! not confirmed yet, which gets no alert until then. A channel waits only
//! once the server asked recipients, and then only a recipient or the
//! operator confirms it. One that waits on a server that never asked, from
//! a database written before that rule, is confirmed by the server. And
//! each PagerDuty channel that can send nothing, as its stored URL is not
//! an events host of PagerDuty or its key is not a key, and each GitHub or
//! Linear channel whose repository, team or token is not one.

use super::{Check, Status, not_ok, ok};
use crate::alert::{
    pagerduty::Region,
    store::{self, Listed},
};
use rusqlite::hooks::{AuthContext, Authorization};
use std::path::Path;

const NAME: &str = "channels";

/// The channels of the data directory `data`, which `d` names for a shell.
pub(super) fn channels(data: &Path, d: &str) -> Check {
    if !data.join(crate::store::DB_FILE).exists() {
        return check(&[], false, true, d);
    }
    match crate::query::open(data).and_then(|mut c| {
        // The reader hides channel URLs from agent SQL. Doctor runs for the
        // operator, who may see the addresses, and runs only this query.
        c.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
        Ok((
            store::list(&c)?,
            crate::alert::confirm::asks(&c)?,
            unsendable(&c)?,
            untrackable(&c)?,
        ))
    }) {
        Ok((channels, asks, unsendable, untrackable)) => {
            let mails = data.join(super::SMTP_FILE).exists();
            let check = with_unsendable(check(&channels, asks, mails, d), &unsendable, d);
            with_untrackable(check, &untrackable, d)
        }
        Err(e) => not_ok(
            NAME,
            Status::Warn,
            format!("the channels were not read: {e:#}"),
            format!("make {d} readable by the user doctor runs as"),
        ),
    }
}

/// The ids of the PagerDuty channels that can send nothing: one whose URL
/// is not an events host of PagerDuty, where its key does not belong, or
/// whose key is not 32 letters and digits, which PagerDuty refuses. Davy
/// stores neither; a hand edit of the store can.
fn unsendable(c: &rusqlite::Connection) -> rusqlite::Result<Vec<i64>> {
    let mut q =
        c.prepare("SELECT id,url,secret FROM channels WHERE kind='pagerduty' ORDER BY id")?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut ids = vec![];
    for row in rows {
        let (id, url, key) = row?;
        let key = key.is_some_and(|k| crate::alert::key::parse(k.as_bytes(), "it").is_ok());
        if Region::of(&url).is_none() || !key {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The ids of the GitHub and Linear channels that can send nothing: one
/// whose stored URL is not a repository of the GitHub API or the Linear
/// API, whose token is not one, or a Linear one without its team. Davy
/// stores none of these; a hand edit of the store can.
fn untrackable(c: &rusqlite::Connection) -> rusqlite::Result<Vec<i64>> {
    let mut q = c.prepare(
        "SELECT id,kind,url,secret,config FROM channels WHERE kind IN ('github','linear') ORDER BY id",
    )?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, crate::alert::Kind>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut ids = vec![];
    for row in rows {
        let (id, kind, url, token, config) = row?;
        let token =
            token.is_some_and(|t| crate::alert::key::parse_for(t.as_bytes(), "it", kind).is_ok());
        let config = crate::alert::tracker::Config::read(config.as_deref());
        let to = if kind == crate::alert::Kind::GitHub {
            crate::alert::tracker::Repo::of_url(&url).is_some() && config.is_ok()
        } else {
            url == crate::alert::tracker::LINEAR_URL
                && config.is_ok_and(|c| {
                    c.team
                        .as_deref()
                        .is_some_and(|t| crate::alert::tracker::Team::parse(t).is_ok())
                })
        };
        if !token || !to {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// `check`, or a warning naming the GitHub and Linear channels `ids`,
/// followed by what `check` says and its fix when it is not ok.
fn with_untrackable(check: Check, ids: &[i64], d: &str) -> Check {
    let Some(first) = ids.first() else {
        return check;
    };
    let names: Vec<String> = ids.iter().map(i64::to_string).collect();
    let mut detail = format!(
        "github and linear channels that send nothing, as the stored repository, team or token \
         is not one: {}",
        names.join(", ")
    );
    let mut fix = format!(
        "remove channel {first} with davy channel remove {first} --data {d}, then add it again \
         with davy channel add github OWNER/REPO, or linear TEAM, --project SLUG --key-file FILE \
         --unstable-rules --data {d}"
    );
    if check.status != Status::Ok {
        detail = format!("{detail}; {}", check.detail);
        if let Some(then) = check.fix {
            fix = format!("{fix}; {then}");
        }
    }
    not_ok(NAME, Status::Warn, detail, fix)
}

/// `check`, or a warning naming the PagerDuty channels `ids`, followed by
/// what `check` says and its fix when it is not ok.
fn with_unsendable(check: Check, ids: &[i64], d: &str) -> Check {
    let Some(first) = ids.first() else {
        return check;
    };
    let names: Vec<String> = ids.iter().map(i64::to_string).collect();
    let mut detail = format!(
        "pagerduty channels that send nothing, as the stored URL is not an events host of PagerDuty \
         or the key is not one: {}",
        names.join(", ")
    );
    let mut fix = format!(
        "remove channel {first} with davy channel remove {first} --data {d}, then add it again \
         with davy channel add pagerduty --project SLUG --key-file FILE --unstable-rules --data {d}"
    );
    if check.status != Status::Ok {
        detail = format!("{detail}; {}", check.detail);
        if let Some(then) = check.fix {
            fix = format!("{fix}; {then}");
        }
    }
    not_ok(NAME, Status::Warn, detail, fix)
}

/// A warning naming each unconfirmed channel, else how many there are.
/// `asks` says the server asked recipients once, `mails` that it has an
/// SMTP server to mail them the link.
fn check(channels: &[Listed], asks: bool, mails: bool, d: &str) -> Check {
    let waiting: Vec<&Listed> = channels.iter().filter(|ch| !ch.confirmed).collect();
    let Some(first) = waiting.first() else {
        return match channels.len() {
            0 => ok(NAME, "no channel, alerts go nowhere"),
            1 => ok(NAME, "1 channel, confirmed"),
            n => ok(NAME, format!("{n} channels, all confirmed")),
        };
    };
    let names: Vec<String> = waiting
        .iter()
        .map(|ch| format!("{} ({})", ch.id, ch.to))
        .collect();
    let names = names.join(", ");
    let (n, of, id) = (waiting.len(), channels.len(), first.id);
    if !asks {
        return not_ok(
            NAME,
            Status::Warn,
            format!(
                "{n} of {of} channels wait, though the server never asked their recipient: {names}"
            ),
            format!(
                "start davy serve, which confirms them, \
                 or confirm them with davy channel confirm --all --data {d}"
            ),
        );
    }
    let waits = format!(
        "{n} of {of} channels get no alert until their recipient opens the confirmation link: {names}"
    );
    if !mails {
        return not_ok(
            NAME,
            Status::Warn,
            format!(
                "no SMTP URL in {d}/{}, so a server without DAVY_SMTP_URL mails no confirmation link, \
                 and {n} of {of} channels get no alert until their recipient opens it: {names}",
                super::SMTP_FILE
            ),
            format!(
                "write the SMTP URL to {d}/{} and run davy setup with --mail-from (docs/install.md, step 5), \
                 then restart the server, or confirm it yourself with davy channel confirm {id} --data {d}",
                super::SMTP_FILE
            ),
        );
    }
    not_ok(
        NAME,
        Status::Warn,
        waits,
        format!(
            "ask the recipient to open the link, send a new one with davy channel resend {id} --data {d}, \
             or confirm it yourself with davy channel confirm {id} --data {d}"
        ),
    )
}

#[cfg(test)]
#[path = "doctor_channels_tests.rs"]
mod tests;
