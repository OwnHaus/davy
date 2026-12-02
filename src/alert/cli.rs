//! `davy channel`: where alerts go. Writes from its own process, like the
//! other commands that change the database.

use super::{Destination, EmailAddress, confirm, store};
use crate::{monitor::CheckUrl, text, time};
use clap::{ArgGroup, Subcommand, ValueEnum};
use std::{borrow::Cow, io::Write, path::PathBuf};

#[derive(Subcommand)]
pub enum Channel {
    /// Adds a webhook, a Slack incoming webhook or an e-mail address for
    /// --project or --all. Prints the channel's ID, and for a webhook its
    /// signing secret, shown only this once.
    Add(ChannelAdd),
    /// Prints each channel with its unsent, failed and dropped notices, the
    /// notices of monitors made by check-ins that it dropped, and whether
    /// its recipient confirmed.
    List {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Deletes a channel with its notices.
    Remove {
        /// The ID that `davy channel list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
    },
    /// Queues a test notice for one channel. A running server sends it.
    Test {
        /// The ID that `davy channel list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
    },
    /// Replaces the confirmation link of an unconfirmed e-mail channel and
    /// prints when a running server mails the new one; the old one stops
    /// working. One address gets at most one confirmation mail an hour, and
    /// the server sends at most 20 an hour.
    Resend {
        /// The ID that `davy channel list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
    },
    /// Confirms an e-mail channel without its recipient, for an address the
    /// operator vouches for. With --all, confirms every waiting channel and
    /// forgets that the server asked recipients, so a server started
    /// without --confirm-email-recipients confirms new channels itself again.
    #[command(group(ArgGroup::new("which").required(true).args(["id", "all"])))]
    Confirm {
        /// The ID that `davy channel list` prints.
        id: Option<i64>,
        /// Every channel that waits for its recipient, instead of one ID.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        data: PathBuf,
    },
}

#[derive(clap::Args)]
#[command(group(ArgGroup::new("scope").required(true).args(["project", "all"])))]
pub struct ChannelAdd {
    /// How alerts are sent.
    kind: ChannelKind,
    /// The URL of a webhook or Slack channel, or the address of an e-mail one.
    to: String,
    /// Alerts for this project slug only.
    #[arg(long)]
    project: Option<String>,
    /// Alerts for every project, including ones created later.
    #[arg(long)]
    all: bool,
    /// Also sends what agents report with the MCP tool submit_feedback.
    #[arg(long)]
    feedback: bool,
    #[arg(long)]
    data: PathBuf,
}

#[derive(Clone, Copy, ValueEnum)]
enum ChannelKind {
    Webhook,
    Slack,
    Email,
}

pub fn run(out: &mut impl Write, command: Channel) -> anyhow::Result<()> {
    match command {
        Channel::Add(args) => add(out, &args)?,
        Channel::List { data, json } => list(out, &data, json)?,
        Channel::Remove { id, data } => {
            anyhow::ensure!(
                store::remove(&crate::store::open(&data)?, id)?,
                "no channel {id}"
            );
        }
        Channel::Test { id, data } => {
            let mut c = crate::store::open(&data)?;
            let tx = c.transaction()?;
            store::test(&tx, id, time::now_ms())?.map_err(anyhow::Error::msg)?;
            tx.commit()?;
        }
        Channel::Resend { id, data } => {
            let mut c = crate::store::open(&data)?;
            let tx = c.transaction()?;
            let when = confirm::resend(&tx, id, time::now_ms())?.map_err(anyhow::Error::msg)?;
            tx.commit()?;
            writeln!(out, "{when}")?;
        }
        Channel::Confirm { id, all: _, data } => {
            let mut c = crate::store::open(&data)?;
            let tx = c.transaction()?;
            let confirmed = confirm::vouch(&tx, id, time::now_ms())?.map_err(anyhow::Error::msg)?;
            tx.commit()?;
            writeln!(out, "{confirmed} confirmed")?;
        }
    }
    Ok(())
}

/// Adds a channel, with the check that its project is live in the same
/// transaction, so a removal that commits in between cannot leave a
/// channel the removal sweep has to find.
fn add(out: &mut impl Write, args: &ChannelAdd) -> anyhow::Result<()> {
    let mut c = crate::store::open(&args.data)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let project = match &args.project {
        Some(slug) => Some(crate::store::live_project(&tx, slug)?.map_err(anyhow::Error::msg)?),
        None => None,
    };
    let to = match args.kind {
        ChannelKind::Webhook => CheckUrl::parse(&args.to).map(Destination::Webhook),
        ChannelKind::Slack => CheckUrl::parse(&args.to).map(Destination::Slack),
        ChannelKind::Email => EmailAddress::parse(&args.to).map(Destination::Email),
    }
    .map_err(anyhow::Error::msg)?;
    let added = store::add(&tx, project, &to, args.feedback, time::now_ms())?;
    tx.commit()?;
    match added.secret {
        Some(secret) => writeln!(out, "{}\t{}", added.id, secret.as_str())?,
        None => writeln!(out, "{}", added.id)?,
    }
    Ok(())
}

fn list(out: &mut impl Write, data: &std::path::Path, json: bool) -> anyhow::Result<()> {
    let channels = store::list(&crate::store::open(data)?)?;
    if json {
        writeln!(out, "{}", serde_json::to_string(&channels)?)?;
        return Ok(());
    }
    for ch in channels {
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            ch.id,
            ch.project.as_deref().map_or(Cow::Borrowed("*"), safe),
            ch.kind.as_str(),
            safe(&ch.to),
            ch.unsent,
            ch.failed,
            ch.dropped,
            ch.sdk_dropped,
            if ch.confirmed {
                "confirmed"
            } else {
                "unconfirmed"
            }
        )?;
    }
    Ok(())
}

/// Text from ingest with every control character replaced by U+FFFD, so a
/// stored string cannot move the cursor, retitle the terminal or split a line.
fn safe(s: &str) -> Cow<'_, str> {
    text::printable(s, char::REPLACEMENT_CHARACTER)
}
