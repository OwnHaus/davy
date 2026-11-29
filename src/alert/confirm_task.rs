//! The server's side of [`super::confirm`]: records that the server asks
//! and mails each link, or confirms what waits when the server does not
//! ask recipients and never did.

use super::{
    Mail,
    confirm::{self, Change},
    mail::Smtp,
};
use crate::{event::Timestamp, store::Job, tasks, time};
use rusqlite::Connection;
use std::time::Duration;

/// How the server mails e-mail channels.
#[derive(Clone, Default)]
pub struct Mailing {
    /// Without it e-mail notices fail and no confirmation mail goes out.
    pub smtp: Option<Smtp>,
    /// Whether a new e-mail channel waits until its recipient confirms.
    pub confirm: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Work {
    Ask,
    Trust,
    Mail { channel: i64, address: String },
}

/// Records that the server asks recipients when `mailing` does, before
/// the server is ready, so a channel added from then on waits for its
/// recipient and one added before stays confirmed. Warns once when it asks
/// without a way to mail.
pub async fn start(writer: &crate::store::Sender, mailing: &Mailing) -> anyhow::Result<()> {
    if let Some(warning) = unmailed(mailing) {
        crate::self_report::warn("confirmations", warning);
    }
    if mailing.confirm {
        let ask = Job::Confirm(Change::Ask { at: time::now_ms() });
        crate::store::submit(writer, ask).await.map_err(|e| {
            anyhow::anyhow!("recording that the server asks e-mail recipients: {e}")
        })?;
    }
    Ok(())
}

/// Why no confirmation mail goes out, when the server asks recipients
/// and has no SMTP server.
fn unmailed(mailing: &Mailing) -> Option<&'static str> {
    (mailing.confirm && mailing.smtp.is_none()).then_some(
        "--confirm-email-recipients mails no link without an SMTP server, so new e-mail channels \
         wait: set DAVY_SMTP_URL or DATA/smtp-url with --mail-from, or confirm them with davy channel confirm",
    )
}

/// Every `period`, mails the links that are wanted, or confirms what
/// waits when `mailing` does not ask recipients. A link points at
/// `public_url`. Runs until aborted.
pub async fn run(
    c: Connection,
    mailing: Mailing,
    writer: crate::store::Sender,
    period: Duration,
    public_url: url::Url,
) {
    let Mailing { smtp, confirm } = mailing;
    let mails = confirm && smtp.is_some();
    if !confirm {
        still_waiting(&c);
    }
    tasks::poll(
        "confirmations",
        period,
        usize::MAX,
        move || due(&c, confirm, mails, time::now_ms()),
        |work| match work {
            Work::Ask | Work::Trust => None,
            Work::Mail { channel, .. } => Some(*channel),
        },
        move |work| send(work, smtp.clone(), writer.clone(), public_url.clone()),
    )
    .await;
}

/// Says once that channels keep waiting: the server asked recipients
/// before, so starting it without the flag confirms nobody.
fn still_waiting(c: &Connection) {
    match confirm::asks(c).and_then(|asks| Ok(asks && confirm::pending(c)?)) {
        Ok(false) => {}
        Ok(true) => crate::self_report::warn(
            "confirmations",
            "the server asked e-mail recipients before, so the channels that wait keep waiting \
             without --confirm-email-recipients: davy channel confirm confirms them",
        ),
        Err(e) => crate::self_report::error(
            "confirmations",
            format_args!("reading the waiting channels: {e:#}"),
        ),
    }
}

fn due(c: &Connection, confirm: bool, mails: bool, now: Timestamp) -> anyhow::Result<Vec<Work>> {
    let asks = confirm::asks(c)?;
    if !confirm {
        return Ok(if !asks && confirm::pending(c)? {
            vec![Work::Trust]
        } else {
            Vec::new()
        });
    }
    // Recorded before the first mail, so doctor and a later start know it
    // as soon as any recipient could.
    if !asks {
        return Ok(vec![Work::Ask]);
    }
    if !mails {
        return Ok(Vec::new());
    }
    Ok(confirm::wanted(c, now)?
        .into_iter()
        .map(|(channel, address)| Work::Mail { channel, address })
        .collect())
}

/// Stores the hash before the mail goes out, so a link always works once
/// it arrives. A mail that fails gives its turn back, and the address gets
/// the next one when it may.
async fn send(work: Work, smtp: Option<Smtp>, writer: crate::store::Sender, public_url: url::Url) {
    let at = time::now_ms();
    let (channel, address) = match work {
        Work::Ask => {
            return crate::store::queue_and_wait(&writer, Job::Confirm(Change::Ask { at })).await;
        }
        Work::Trust => {
            return crate::store::queue_and_wait(&writer, Job::Confirm(Change::Trust { at })).await;
        }
        Work::Mail { channel, address } => (channel, address),
    };
    let Some(smtp) = smtp else {
        return;
    };
    let token = match crate::secret::random_hex() {
        Ok(token) => token,
        Err(e) => return failed(channel, &e),
    };
    let change = Change::Issue {
        channel,
        address: address.clone(),
        hash: crate::tokens::hash(&token),
        at,
    };
    if crate::store::submit(&writer, Job::Confirm(change))
        .await
        .is_err()
    {
        return;
    }
    let link = format!(
        "{}/confirm/{token}",
        public_url.as_str().trim_end_matches('/')
    );
    let sent = match serde_json::to_string(&mail(&link, channel, at)) {
        Ok(payload) => smtp.send(&address, &payload).await,
        Err(e) => Err(e.to_string()),
    };
    if let Err(e) = sent {
        failed(channel, &e);
        crate::store::queue_and_wait(&writer, Job::Confirm(Change::Unsent { channel })).await;
    }
}

fn failed(channel: i64, e: &dyn std::fmt::Display) {
    crate::self_report::error(
        "confirmations",
        format_args!("the confirmation mail of channel {channel} was not sent: {e}"),
    );
}

/// The mail names no project and no other channel: its reader may not be
/// the one who added the channel.
pub(super) fn mail(link: &str, channel: i64, at: Timestamp) -> Mail {
    Mail {
        subject: "Confirm alerts from Davy".to_owned(),
        text: format!(
            "A Davy server was set up to send its alerts to this address. Open this link to confirm, \
             it works once within 24 hours:\n\n{link}\n\nUntil it is opened, no alert goes to this \
             address. If you did not expect this mail, ignore it.\n"
        ),
        message_id: format!("confirm.{channel}.{at}"),
    }
}

#[cfg(test)]
#[path = "confirm_task_tests.rs"]
mod tests;
