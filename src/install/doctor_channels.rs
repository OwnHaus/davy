//! The doctor check `channels`: each e-mail channel whose recipient has
//! not confirmed yet, which gets no alert until then. A channel waits only
//! once the server asked recipients, and then only a recipient or the
//! operator confirms it. One that waits on a server that never asked, from
//! a database written before that rule, is confirmed by the server.

use super::{Check, Status, not_ok, ok};
use crate::alert::store::{self, Listed};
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
        Ok((store::list(&c)?, crate::alert::confirm::asks(&c)?))
    }) {
        Ok((channels, asks)) => {
            let mails = data.join(super::SMTP_FILE).exists();
            check(&channels, asks, mails, d)
        }
        Err(e) => not_ok(
            NAME,
            Status::Warn,
            format!("the channels were not read: {e:#}"),
            format!("make {d} readable by the user doctor runs as"),
        ),
    }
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
