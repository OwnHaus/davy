//! `davy rule`: the only way to add a rule, name its channels, make it
//! live, pause, resume or remove it. Each change leaves a row in the
//! ledger, a refusal included. Behind `--unstable-rules` until the rules
//! are finished. See "CLI" under "Alert rules and integrations" in
//! docs/design.md.

use super::{
    Condition, Name, Params, Rule as Given, Severity, State, Targets, read,
    store::{self, Stored},
    view::{RuleDetail, RuleView},
    words::{self, quoted},
};
use crate::{
    ledger::{self, Entry, Who, describe::What},
    text::{self, printable},
};
use anyhow::Result;
use rusqlite::Connection;
use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
};

/// Who a rule added with `davy rule add` was made by, as `rules` shows it.
pub const BY: &str = "cli";

const RULE_OFF: &str = "davy rule is not finished, so it is off in this release\n";
const ISSUES_OFF: &str = "davy channel issues is not finished, so it is off in this release\n";

/// `command` as clap shows it: unless `on`, the help of `davy rule`, of
/// each of its commands and of `davy channel issues` says only that they
/// are off, as their flags may still change.
pub fn help_unless(command: clap::Command, on: bool) -> clap::Command {
    fn off(c: clap::Command, says: &'static str) -> clap::Command {
        c.help_template(says).mut_subcommands(move |s| off(s, says))
    }
    if on {
        return command;
    }
    command
        .mut_subcommand("rule", |c| off(c, RULE_OFF))
        .mut_subcommand("channel", |c| {
            c.mut_subcommand("issues", |c| off(c, ISSUES_OFF))
        })
}

/// `davy rule`.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    pub command: Rule,
    /// Turns on `davy rule`, which is not finished.
    #[arg(long, hide = true, global = true)]
    pub unstable_rules: bool,
}

#[derive(clap::Subcommand)]
pub enum Rule {
    /// Adds a live rule that tells the channels of --to, or with --draft a
    /// draft, which records what it would send and sends nothing. Prints
    /// the rule's ID and the rule in words.
    Add(Box<Add>),
    /// Prints each rule with its state, its channels and what it fired in
    /// the last 24 hours.
    List {
        /// Only the rules of this project slug.
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        data: PathBuf,
    },
    /// Prints a rule with its newest 20 firings and what became of each
    /// notice.
    Show {
        /// The ID that `davy rule list` prints.
        id: i64,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        data: PathBuf,
    },
    /// Makes a draft or a paused rule live, telling the channels of --to,
    /// or the ones it tells. Shows the rule and its channels, then asks.
    Live {
        /// The ID that `davy rule list` prints.
        id: i64,
        /// A channel ID from `davy channel list`, up to 5 times. Replaces
        /// the channels the rule tells.
        #[arg(long)]
        to: Vec<i64>,
        /// Do not ask, for a script. Without a terminal to ask on, `live`
        /// refuses unless this is given.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        data: PathBuf,
    },
    /// Pauses a live rule: it is not evaluated, and its open firings close.
    Pause {
        /// The ID that `davy rule list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
    },
    /// Makes a paused rule live again, telling the channels it tells.
    Resume {
        /// The ID that `davy rule list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
    },
    /// Prints what the evaluator would read of a rule now, from its ID or
    /// the flags of add. Sends and stores nothing.
    Test(Box<super::trial_cli::Test>),
    /// Removes a rule with its firings.
    Remove {
        /// The ID that `davy rule list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
    },
}

#[derive(clap::Args)]
pub struct Add {
    /// The project's slug.
    #[arg(long)]
    pub project: String,
    /// Words a person reads in every notice of the rule, up to 80
    /// characters.
    #[arg(long)]
    pub name: String,
    /// What the rule fires on: issue.new, issue.regressed, issue.frequency
    /// or log.count.
    #[arg(long)]
    pub when: String,
    /// The lowest level that counts, such as error.
    #[arg(long)]
    pub level: Option<String>,
    /// Only events of this environment, byte for byte. issue.new and
    /// issue.regressed only.
    #[arg(long)]
    pub environment: Option<String>,
    /// The count that fires. issue.frequency and log.count.
    #[arg(long)]
    pub threshold: Option<i64>,
    /// Whole minutes or hours, such as 10m or 2h. issue.frequency and
    /// log.count.
    #[arg(long)]
    pub window: Option<String>,
    /// The logs counted, as `davy logs` searches them. log.count only.
    #[arg(long)]
    pub query: Option<String>,
    /// A pattern ID from `davy patterns`. log.count only.
    #[arg(long)]
    pub pattern: Option<String>,
    /// A channel ID from `davy channel list`, up to 5 times. A live rule
    /// tells at least one.
    #[arg(long)]
    pub to: Vec<i64>,
    /// critical, error, warning or info.
    #[arg(long, default_value = "error")]
    pub severity: String,
    /// The notices the rule sends in an hour at most, 1 to 100. Defaults
    /// to 20.
    #[arg(long)]
    pub max_per_hour: Option<i64>,
    /// Records what the rule would send and sends nothing, until
    /// `davy rule live` makes it live.
    #[arg(long)]
    pub draft: bool,
    #[arg(long)]
    pub data: PathBuf,
}

impl Add {
    /// The rule the flags give, checked.
    fn rule(&self) -> std::result::Result<Given, String> {
        let params = Params {
            threshold: self.threshold,
            window: self.window.clone(),
            level: self.level.clone(),
            environment: self.environment.clone(),
            query: self.query.clone(),
            pattern: self.pattern.clone(),
        };
        let state = if self.draft {
            State::Draft
        } else {
            State::Live
        };
        if state == State::Live && self.to.is_empty() {
            return Err(
                "a live rule tells at least one channel: name one with --to CHANNEL, or add --draft"
                    .into(),
            );
        }
        Given::new(
            Name::parse(&self.name)?,
            Condition::parse(&self.when, params)?,
            Targets::parse(self.to.clone())?,
            Severity::parse(&self.severity)?,
            self.max_per_hour,
            state,
        )
    }
}

/// Runs `args` at now, asking on the terminal when there is one.
pub fn main(out: &mut impl Write, args: Args) -> Result<()> {
    let stdin = std::io::stdin();
    let mut terminal = std::io::IsTerminal::is_terminal(&stdin).then(|| stdin.lock());
    let answer = terminal.as_mut().map(|t| t as &mut dyn BufRead);
    run(
        out,
        &mut std::io::stderr(),
        answer,
        args,
        crate::time::now_ms(),
    )
}

/// Runs `args` at `now`, printing to `out`, and what `live` shows before it
/// asks to `err`. `answer` is the terminal `live` reads a yes from, or None
/// when there is none.
pub fn run(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    args: Args,
    now: i64,
) -> Result<()> {
    anyhow::ensure!(
        args.unstable_rules,
        "davy rule is not finished, so it is off in this release"
    );
    match args.command {
        Rule::Add(a) => add(out, &a, now)?,
        Rule::List {
            project,
            json,
            data,
        } => {
            // One read transaction, so a channel removed meanwhile cannot
            // leave a rule naming a channel that is gone.
            let mut c = crate::query::open_snapshot(&data)?;
            let c = c.transaction()?;
            let id = match project {
                Some(slug) => {
                    Some(crate::store::live_project(&c, &slug)?.map_err(anyhow::Error::msg)?)
                }
                None => None,
            };
            print_list(out, &read::list(&c, id, now)?, json)?;
        }
        Rule::Show { id, json, data } => {
            let mut c = crate::query::open_snapshot(&data)?;
            let c = c.transaction()?;
            let shown =
                read::detail(&c, id, now)?.ok_or_else(|| anyhow::anyhow!("no rule {id}"))?;
            print_detail(out, &shown, json)?;
        }
        Rule::Live { id, to, yes, data } => {
            let to = (!to.is_empty())
                .then(|| Targets::parse(to))
                .transpose()
                .map_err(anyhow::Error::msg)?;
            live(out, err, answer, &data, id, to.as_ref(), yes, now)?;
        }
        Rule::Pause { id, data } => change(out, &data, Change::Pause, id, now)?,
        Rule::Resume { id, data } => change(out, &data, Change::Resume, id, now)?,
        Rule::Remove { id, data } => remove(out, &data, id, now)?,
        Rule::Test(t) => super::trial_cli::run(out, &t, now)?,
    }
    Ok(())
}

/// A ledger row of the CLI at `now`, about rule `id` once it has one.
fn entry(action: &str, project: Option<&str>, id: Option<i64>, summary: String, now: i64) -> Entry {
    let what = What {
        project: project.map(str::to_owned),
        target: id.map(|id| format!("alert rule {id}")),
        summary,
        ..What::default()
    };
    let mut e = Entry::of(Who::Cli, action, what);
    e.at = now;
    e
}

/// `channel 3`, or `channel 3, 7` for several.
fn channels(targets: &Targets) -> String {
    let ids: Vec<String> = targets.ids().iter().map(i64::to_string).collect();
    match ids.len() {
        0 => "no channel".to_owned(),
        _ => format!("channel {}", ids.join(", ")),
    }
}

/// Adds the rule of `a` and prints its id and the rule in words.
fn add(out: &mut impl Write, a: &Add, now: i64) -> Result<()> {
    let rule = a.rule().map_err(anyhow::Error::msg)?;
    let in_words = words::of(&rule.condition);
    let summary = if rule.state == State::Draft {
        format!("drafted {}: {in_words}", quoted(rule.name.as_str()))
    } else {
        format!(
            "added {}: {in_words}, telling {}",
            quoted(rule.name.as_str()),
            channels(&rule.targets)
        )
    };
    let c = crate::store::open(&a.data)?;
    let id = ledger::recorded_as(&c, |tx| {
        let added = store::add(tx, &a.project, &rule, BY, now)?;
        let id = added.as_ref().ok().copied();
        let row = entry("rule_add", Some(&a.project), id, summary, now);
        Ok((added, Some(row)))
    })?
    .map_err(anyhow::Error::msg)?;
    writeln!(out, "{id}\t{in_words}")?;
    Ok(())
}

/// Makes rule `id` live with `to` or the channels it tells, after asking
/// unless `yes`, and prints it.
#[expect(
    clippy::too_many_arguments,
    reason = "each is one flag of davy rule live, with the terminal and the clock"
)]
fn live(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    data: &Path,
    id: i64,
    to: Option<&Targets>,
    yes: bool,
    now: i64,
) -> Result<()> {
    let c = crate::store::open_current(data)?;
    if !yes {
        match store::live_targets(&c, id, to, now)? {
            Ok((found, targets)) => confirm(err, answer, &c, &found, &targets)?,
            Err(why) => {
                let refused = ledger::recorded_as(&c, |tx| {
                    let refused: std::result::Result<Stored, String> = Err(why);
                    let row = live_row(tx, id, to, &refused, now)?;
                    Ok((refused, Some(row)))
                })?;
                return refused.map(drop).map_err(anyhow::Error::msg);
            }
        }
    }
    let made = ledger::recorded_as(&c, |tx| {
        let made = store::make_live(tx, id, to, now)?;
        let row = live_row(tx, id, to, &made, now)?;
        Ok((made, Some(row)))
    })?
    .map_err(anyhow::Error::msg)?;
    writeln!(out, "rule {id} {} is live", quoted(made.rule.name.as_str()))?;
    Ok(())
}

/// The ledger row of `davy rule live` on rule `id` with `to`, as `made`
/// ended: a refusal names the rule as it is, when there is one.
fn live_row(
    c: &Connection,
    id: i64,
    to: Option<&Targets>,
    made: &std::result::Result<Stored, String>,
    now: i64,
) -> Result<Entry> {
    Ok(match made {
        Ok(was) => {
            let summary = format!(
                "made {} live: {}, telling {}",
                quoted(was.rule.name.as_str()),
                words::of(&was.rule.condition),
                channels(to.unwrap_or(&was.rule.targets))
            );
            entry("rule_live", Some(&was.slug), Some(id), summary, now)
        }
        Err(_) => match store::get(c, id, now)? {
            Some(found) => entry(
                "rule_live",
                Some(&found.slug),
                Some(id),
                format!("made {} live", quoted(found.rule.name.as_str())),
                now,
            ),
            None => entry(
                "rule_live",
                None,
                Some(id),
                format!("made rule {id} live"),
                now,
            ),
        },
    })
}

/// Shows rule `found` in words with the channels it would tell, then asks
/// on `answer`. An error unless the answer is yes, and when there is no
/// terminal to ask on.
fn confirm(
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    c: &Connection,
    found: &Stored,
    targets: &Targets,
) -> Result<()> {
    let rule = &found.rule;
    writeln!(
        err,
        "rule {} of {}: {}",
        found.id,
        printable(&found.slug, char::REPLACEMENT_CHARACTER),
        quoted(rule.name.as_str())
    )?;
    writeln!(
        err,
        "fires {}, severity {}, at most {} notices an hour",
        words::of(&rule.condition),
        rule.severity.as_str(),
        rule.max_per_hour
    )?;
    writeln!(err, "it tells:")?;
    for &channel in targets.ids() {
        match crate::alert::store::kind_and_to(c, channel)? {
            Some((kind, to)) => writeln!(
                err,
                "  channel {channel}: {} {}",
                kind.as_str(),
                printable(&to, char::REPLACEMENT_CHARACTER)
            )?,
            None => writeln!(err, "  channel {channel}: gone")?,
        }
    }
    let Some(answer) = answer else {
        anyhow::bail!(
            "davy rule live asks before a rule sends, and there is no terminal to ask on: add --yes to make rule {} live",
            found.id
        );
    };
    write!(err, "make it live, so it sends from now on? [y/N] ")?;
    err.flush()?;
    let mut line = String::new();
    answer.read_line(&mut line)?;
    if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        let stays = if rule.state == State::Paused {
            "stays paused"
        } else {
            "stays a draft"
        };
        anyhow::bail!("rule {} {stays}", found.id);
    }
    Ok(())
}

/// A change of `davy rule` that takes a rule's id alone and keeps it.
#[derive(Clone, Copy)]
enum Change {
    Pause,
    Resume,
}

impl Change {
    fn action(self) -> &'static str {
        match self {
            Self::Pause => "rule_pause",
            Self::Resume => "rule_resume",
        }
    }

    fn apply(
        self,
        c: &Connection,
        id: i64,
        now: i64,
    ) -> Result<std::result::Result<Stored, String>> {
        match self {
            Self::Pause => store::pause(c, id, now),
            Self::Resume => store::resume(c, id, now),
        }
    }

    /// The ledger's words for `was`, the rule as it was, or for rule `id`
    /// when there is none.
    fn summary(self, id: i64, was: Option<&Stored>) -> String {
        let verb = match self {
            Self::Pause => "paused",
            Self::Resume => "resumed",
        };
        match was {
            Some(was) => format!("{verb} {}", quoted(was.rule.name.as_str())),
            None => format!("{verb} rule {id}"),
        }
    }

    /// What `davy rule` prints once it is done.
    fn done(self) -> &'static str {
        match self {
            Self::Pause => "is paused",
            Self::Resume => "is live",
        }
    }
}

/// Makes `change` to rule `id` and prints what became of it.
fn change(out: &mut impl Write, data: &Path, change: Change, id: i64, now: i64) -> Result<()> {
    let c = crate::store::open_current(data)?;
    let was = ledger::recorded_as(&c, |tx| {
        let was = change.apply(tx, id, now)?;
        // A refused change names the rule as it is, when there is one.
        let looked;
        let found = if let Ok(was) = &was {
            Some(was)
        } else {
            looked = store::get(tx, id, now)?;
            looked.as_ref()
        };
        let summary = change.summary(id, found);
        let row = entry(
            change.action(),
            found.map(|s| s.slug.as_str()),
            Some(id),
            summary,
            now,
        );
        Ok((was, Some(row)))
    })?
    .map_err(anyhow::Error::msg)?;
    writeln!(
        out,
        "rule {id} {} {}",
        quoted(was.rule.name.as_str()),
        change.done()
    )?;
    Ok(())
}

/// Removes rule `id` and prints so: pauses it in one transaction, then
/// deletes its firings a batch a transaction, so a rule with many firings
/// never holds the writer long, and in the last the rule with its targets
/// and its ledger row. A refusal leaves its row at once.
fn remove(out: &mut impl Write, data: &Path, id: i64, now: i64) -> Result<()> {
    let c = crate::store::open_current(data)?;
    let row = |was: Option<&Stored>| {
        let (slug, summary) = match was {
            Some(was) => (
                Some(was.slug.as_str()),
                format!(
                    "removed {}: {}",
                    quoted(was.rule.name.as_str()),
                    words::of(&was.rule.condition)
                ),
            ),
            None => (None, format!("removed rule {id}")),
        };
        entry("rule_remove", slug, Some(id), summary, now).destructive()
    };
    let was = ledger::recorded_as(&c, |tx| {
        let was = store::removing(tx, id, now)?;
        let refused = was.is_err().then(|| row(None));
        Ok((was, refused))
    })?
    .map_err(anyhow::Error::msg)?;
    loop {
        let gone = ledger::recorded_as(&c, |tx| {
            let gone = store::delete_some(tx, id)?;
            Ok((Ok::<_, String>(gone), gone.then(|| row(Some(&was)))))
        })?;
        if gone == Ok(true) {
            break;
        }
    }
    writeln!(
        out,
        "rule {id} {} is removed",
        quoted(was.rule.name.as_str())
    )?;
    Ok(())
}

/// The channels of `rule` as `3 (slack), 7 (webhook)`.
fn told(rule: &RuleView) -> String {
    if rule.targets.is_empty() {
        return "tells no channel".to_owned();
    }
    let each: Vec<String> = rule
        .targets
        .iter()
        .map(|t| format!("{} ({})", t.channel, t.kind))
        .collect();
    format!("tells channel {}", each.join(", "))
}

/// One line of `davy rule list`, the text from outside made printable.
fn line(rule: &RuleView) -> String {
    let fired = match (rule.fired_24h, rule.suppressed_24h) {
        (0, _) => String::new(),
        (n, 0) => format!("; fired {n} in 24 h"),
        (n, s) => format!("; fired {n} in 24 h, {s} past the cap"),
    };
    let open = match rule.open {
        0 => String::new(),
        n => format!("; {n} open"),
    };
    format!(
        "{:<5} {:<20} {:<6} {}: {}; {}{fired}{open}",
        rule.id,
        printable(&rule.project, char::REPLACEMENT_CHARACTER),
        rule.state.as_str(),
        quoted(&rule.name),
        rule.in_words,
        told(rule),
    )
}

fn print_list(out: &mut impl Write, rules: &[RuleView], json: bool) -> Result<()> {
    if json {
        writeln!(out, "{}", text::json(&rules, false)?)?;
    } else if rules.is_empty() {
        writeln!(out, "no alert rules")?;
    } else {
        for rule in rules {
            writeln!(out, "{}", line(rule))?;
        }
    }
    Ok(())
}

/// `davy rule show`: the rule, then a line for each firing and below it a
/// line for each notice, text from outside quoted and made printable.
fn print_detail(out: &mut impl Write, shown: &RuleDetail, json: bool) -> Result<()> {
    if json {
        writeln!(out, "{}", text::json(shown, false)?)?;
        return Ok(());
    }
    let rule = &shown.rule;
    writeln!(out, "{}", line(rule))?;
    writeln!(
        out,
        "severity {}, at most {} notices an hour, made by {}",
        rule.severity.as_str(),
        rule.max_per_hour,
        quoted(&rule.by)
    )?;
    for (what, at) in [
        ("expires", &rule.expires_at),
        ("evaluated", &rule.evaluated_at),
        ("cut short", &rule.cut),
        ("capped", &rule.capped),
    ] {
        if let Some(at) = at {
            writeln!(out, "{what} {at}")?;
        }
    }
    if shown.firings.is_empty() {
        writeln!(out, "no firings")?;
    }
    for f in &shown.firings {
        let closed = f
            .closed_at
            .as_ref()
            .map_or_else(|| ", open".to_owned(), |at| format!(", closed {at}"));
        let issue = f.issue.as_ref().map_or_else(String::new, |i| {
            format!(", issue {} {}", i.id, quoted(&i.title))
        });
        writeln!(
            out,
            "firing {} {} {} read {}{closed}{issue}",
            f.id,
            f.opened_at,
            f.outcome.words(),
            f.value
        )?;
        for d in &f.deliveries {
            let error = d.last_error.as_deref().map_or_else(String::new, |e| {
                format!(": {}", printable(e, char::REPLACEMENT_CHARACTER))
            });
            writeln!(
                out,
                "  channel {} ({}) {} after {} tries{error}",
                d.channel,
                d.kind,
                d.state.words(),
                d.attempts
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
