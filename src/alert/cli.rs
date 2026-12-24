//! `davy channel`: where alerts go. Writes from its own process, like the
//! other commands that change the database.

use super::{Destination, EmailAddress, Kind, confirm, store};
use crate::{monitor::CheckUrl, text, time};
use clap::{ArgGroup, Subcommand, ValueEnum};
use rusqlite::OptionalExtension as _;
use std::{borrow::Cow, io::Write, path::PathBuf};

#[derive(Subcommand)]
pub enum Channel {
    /// Adds a webhook, a Slack incoming webhook or an e-mail address for
    /// --project or --all. Prints the channel's ID, and for a webhook its
    /// signing secret, shown only this once. A PagerDuty key is never
    /// printed.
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
    /// Sets whether a channel gets issue notices, all, or hears of issues
    /// through alert rules only, rules. Not finished.
    #[command(hide = true)]
    Issues {
        /// The ID that `davy channel list` prints.
        id: i64,
        /// all, for the notices of new and regressed issues, or rules, to
        /// hear of issues through alert rules only.
        setting: IssuesSetting,
        #[arg(long)]
        data: PathBuf,
        /// Turns on `davy channel issues`, which is not finished.
        #[arg(long, hide = true)]
        unstable_rules: bool,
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
    to: Option<String>,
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
    /// The file that holds the integration key of a PagerDuty channel, the
    /// token of a GitHub one or the API key of a Linear one, or - for
    /// standard input.
    #[arg(long, hide = true)]
    key_file: Option<PathBuf>,
    /// The PagerDuty region of the service: us, the default, or eu.
    #[arg(long, hide = true)]
    region: Option<RegionArg>,
    /// A label each issue a GitHub channel opens carries, up to 10.
    #[arg(long = "label", hide = true)]
    labels: Vec<String>,
    /// Turns on the kinds teams, pagerduty, github and linear, which come
    /// with alert rules and are not finished.
    #[arg(long, hide = true)]
    unstable_rules: bool,
}

/// What `davy channel issues` sets.
#[derive(Clone, Copy, ValueEnum)]
pub enum IssuesSetting {
    /// The channel gets the notices of new and regressed issues.
    All,
    /// It hears of issues through alert rules only.
    Rules,
}

#[derive(Clone, Copy, ValueEnum)]
enum ChannelKind {
    Webhook,
    Slack,
    Email,
    #[value(hide = true)]
    Teams,
    #[value(name = "pagerduty", hide = true)]
    PagerDuty,
    #[value(name = "github", hide = true)]
    GitHub,
    #[value(hide = true)]
    Linear,
}

/// The `--region` of a PagerDuty channel.
#[derive(Clone, Copy, ValueEnum)]
enum RegionArg {
    Us,
    Eu,
}

pub fn run(out: &mut impl Write, command: Channel) -> anyhow::Result<()> {
    match command {
        Channel::Add(args) => add(out, &args)?,
        Channel::List { data, json } => list(out, &data, json)?,
        Channel::Remove { id, data } => remove(out, &data, id, time::now_ms())?,
        Channel::Issues {
            id,
            setting,
            data,
            unstable_rules,
        } => {
            anyhow::ensure!(
                unstable_rules,
                "davy channel issues is not finished, so it is off in this release"
            );
            let rules_only = matches!(setting, IssuesSetting::Rules);
            let c = crate::store::open_current(&data)?;
            anyhow::ensure!(
                crate::rules::store::set_issues(&c, id, rules_only)?,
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

/// Removes channel `id` at `now` with its place in every alert rule, in
/// one transaction, and prints each rule it took the channel from. A live
/// rule left without a channel is paused, and that leaves a row in the
/// ledger, as `davy rule pause` does. A PagerDuty channel's outbox goes
/// with it, resolves included, so the command says that incidents it
/// opened stay open in PagerDuty, and a tracker channel's that the issues
/// it opened stay open in the tracker.
pub fn remove(
    out: &mut impl Write,
    data: &std::path::Path,
    id: i64,
    now: i64,
) -> anyhow::Result<()> {
    let mut c = crate::store::open(data)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let kind: Option<Kind> = tx
        .query_row("SELECT kind FROM channels WHERE id=?1", [id], |r| r.get(0))
        .optional()?;
    let untold = crate::rules::store::without_channel(&tx, id, now)?;
    anyhow::ensure!(store::remove(&tx, id)?, "no channel {id}");
    for rule in untold.iter().filter(|r| r.paused) {
        let mut row = crate::ledger::Entry::of(
            crate::ledger::Who::Cli,
            "rule_pause",
            crate::ledger::describe::What {
                project: Some(rule.slug.clone()),
                target: Some(format!("alert rule {}", rule.id)),
                summary: format!(
                    "paused {}: channel {id}, the last it told, was removed",
                    crate::rules::words::quoted(&rule.name)
                ),
                ..Default::default()
            },
        );
        row.at = now;
        crate::ledger::add(&tx, &row)?;
    }
    tx.commit()?;
    for rule in untold {
        let name = crate::rules::words::quoted(&rule.name);
        if rule.paused {
            writeln!(
                out,
                "rule {} {name} is paused: channel {id} was the last it told; davy rule live {} --to CHANNEL makes it live again",
                rule.id, rule.id
            )?;
        } else {
            writeln!(out, "rule {} {name} no longer tells channel {id}", rule.id)?;
        }
    }
    match kind {
        Some(Kind::PagerDuty) => writeln!(
            out,
            "incidents channel {id} opened in PagerDuty stay open there, as Davy no longer \
             sends their resolves: resolve them in PagerDuty"
        )?,
        Some(tracker @ (Kind::GitHub | Kind::Linear)) => writeln!(
            out,
            "issues channel {id} opened in {} stay open there: Davy never closes them",
            if tracker == Kind::GitHub {
                "GitHub"
            } else {
                "Linear"
            }
        )?,
        _ => {}
    }
    Ok(())
}

/// Adds a channel, with the check that its project is live in the same
/// transaction, so a removal that commits in between cannot leave a
/// channel the removal sweep has to find.
fn add(out: &mut impl Write, args: &ChannelAdd) -> anyhow::Result<()> {
    let to = destination(args)?;
    let mut c = crate::store::open(&args.data)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let project = match &args.project {
        Some(slug) => Some(crate::store::live_project(&tx, slug)?.map_err(anyhow::Error::msg)?),
        None => None,
    };
    let added = store::add(&tx, project, &to, args.feedback, time::now_ms())?;
    tx.commit()?;
    match added.secret {
        Some(secret) => writeln!(out, "{}\t{}", added.id, secret.as_str())?,
        None => writeln!(out, "{}", added.id)?,
    }
    Ok(())
}

/// Where the channel `args` adds sends, read before the transaction opens
/// so a key read from standard input holds no lock.
fn destination(args: &ChannelAdd) -> anyhow::Result<Destination> {
    let kind = args
        .kind
        .to_possible_value()
        .map(|v| v.get_name().to_owned());
    let kind = kind.as_deref().unwrap_or("this");
    let keyed = matches!(
        args.kind,
        ChannelKind::PagerDuty | ChannelKind::GitHub | ChannelKind::Linear
    );
    anyhow::ensure!(
        args.unstable_rules || !keyed && !matches!(args.kind, ChannelKind::Teams),
        "a {kind} channel comes with alert rules, which are not finished, so it is off in this release"
    );
    anyhow::ensure!(
        keyed || args.key_file.is_none(),
        "--key-file is for a pagerduty, github or linear channel, and a {kind} channel takes none"
    );
    anyhow::ensure!(
        matches!(args.kind, ChannelKind::PagerDuty) || args.region.is_none(),
        "--region is for a pagerduty channel, and a {kind} channel takes none"
    );
    anyhow::ensure!(
        matches!(args.kind, ChannelKind::GitHub) || args.labels.is_empty(),
        "--label is for a github channel, and a {kind} channel takes none"
    );
    let to = || {
        args.to
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("a {kind} channel needs the URL or address it sends to"))
    };
    let url = |to: &str| CheckUrl::parse(to).map_err(anyhow::Error::msg);
    Ok(match args.kind {
        ChannelKind::Webhook => Destination::Webhook(url(to()?)?),
        ChannelKind::Slack => Destination::Slack(url(to()?)?),
        ChannelKind::Email => {
            Destination::Email(EmailAddress::parse(to()?).map_err(anyhow::Error::msg)?)
        }
        ChannelKind::Teams => {
            let url = url(to()?)?;
            anyhow::ensure!(
                url.as_str().starts_with("https:"),
                "the URL of a Teams workflow must be https"
            );
            Destination::Teams(url)
        }
        ChannelKind::PagerDuty => pagerduty_key(args)?,
        ChannelKind::GitHub | ChannelKind::Linear => tracker(args, kind)?,
    })
}

/// The destination of a GitHub or Linear channel. Every refusal comes
/// before the token is read.
fn tracker(args: &ChannelAdd, kind: &str) -> anyhow::Result<Destination> {
    let github = matches!(args.kind, ChannelKind::GitHub);
    let what = if github {
        "OWNER/REPO"
    } else {
        "the UUID of the team"
    };
    let to = args
        .to
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("a {kind} channel needs {what}"))?;
    anyhow::ensure!(
        !args.feedback,
        "a {kind} channel takes no --feedback: it opens an issue for the issues alert rules fire on"
    );
    let token = |kind_of: Kind, what: &str| -> anyhow::Result<super::Secret> {
        let path = args.key_file.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "a {kind} channel needs --key-file, the file that holds its {what}, or - for standard input"
            )
        })?;
        let (token, warning) = super::key::read_for(path, kind_of)?;
        if let Some(warning) = warning {
            // Standard output holds the channel's id alone, for scripts.
            writeln!(std::io::stderr(), "{warning}")?;
        }
        Ok(token)
    };
    if github {
        let repo = super::tracker::Repo::parse(to).map_err(anyhow::Error::msg)?;
        let labels = super::tracker::labels(&args.labels).map_err(anyhow::Error::msg)?;
        Ok(Destination::GitHub {
            repo,
            labels,
            token: token(Kind::GitHub, "token")?,
        })
    } else {
        let team = super::tracker::Team::parse(to).map_err(anyhow::Error::msg)?;
        Ok(Destination::Linear {
            team,
            key: token(Kind::Linear, "API key")?,
        })
    }
}

/// The destination of a PagerDuty channel. Every refusal comes before the
/// key is read.
fn pagerduty_key(args: &ChannelAdd) -> anyhow::Result<Destination> {
    anyhow::ensure!(
        args.to.is_none(),
        "a pagerduty channel takes no URL: Davy sends to the events host of --region, us or eu"
    );
    anyhow::ensure!(
        !args.feedback,
        "a pagerduty channel takes no --feedback: it gets the firings of rules, monitors going down and up, and tests"
    );
    let path = args.key_file.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "a pagerduty channel needs --key-file, the file that holds its integration key, or - for standard input"
        )
    })?;
    let (key, warning) = super::key::read(path)?;
    if let Some(warning) = warning {
        // Standard output holds the channel's id alone, for scripts.
        writeln!(std::io::stderr(), "{warning}")?;
    }
    Ok(Destination::PagerDuty {
        region: match args.region {
            Some(RegionArg::Eu) => super::pagerduty::Region::Eu,
            Some(RegionArg::Us) | None => super::pagerduty::Region::Us,
        },
        key,
    })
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
