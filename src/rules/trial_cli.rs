//! `davy rule test`: prints what the evaluator would read of a stored rule,
//! or of one given by the flags of `davy rule add`, at now. It reads with
//! the evaluator's code and budgets, and sends and stores nothing.

use super::{
    Condition, Params, Severity,
    evaluate::Budgets,
    trial::{self, Matched, Trial, Tried},
    words::quoted,
};
use anyhow::Result;
use std::{io::Write, path::PathBuf};

/// The name a rule given by flags is tested under when `--name` is not.
const UNNAMED: &str = "rule test";

/// `davy rule test`.
#[derive(clap::Args)]
pub struct Test {
    /// The ID that `davy rule list` prints. Without it, the rule the flags
    /// give, as `davy rule add` takes them.
    #[arg(required_unless_present = "when", conflicts_with_all = ["project", "when", "name", "level", "environment", "threshold", "window", "query", "pattern", "severity"])]
    pub id: Option<i64>,
    /// The project's slug.
    #[arg(long, requires = "when")]
    pub project: Option<String>,
    /// The rule's name, as a notice would say it.
    #[arg(long)]
    pub name: Option<String>,
    /// issue.new, issue.regressed, issue.frequency or log.count.
    #[arg(long, requires = "project")]
    pub when: Option<String>,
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
    /// critical, error, warning or info, as a notice would say it.
    #[arg(long, default_value = "error")]
    pub severity: String,
    #[arg(long)]
    pub json: bool,
    #[arg(long)]
    pub data: PathBuf,
}

impl Test {
    fn params(&self) -> Params {
        Params {
            threshold: self.threshold,
            window: self.window.clone(),
            level: self.level.clone(),
            environment: self.environment.clone(),
            query: self.query.clone(),
            pattern: self.pattern.clone(),
        }
    }
}

/// Tests the rule of `t` at `now` and prints what it read.
pub fn run(out: &mut impl Write, t: &Test, now: i64) -> Result<()> {
    let mut c = crate::query::open(&t.data)?;
    // Links start at the public URL of `davy setup`, or at the path alone
    // on a server that was never set up.
    let base = crate::install::Settings::load(&t.data)
        .and_then(|s| s.public_url())
        .map(|u| u.as_str().trim_end_matches('/').to_owned())
        .unwrap_or_default();
    let (id, project, slug, name, severity, condition) = if let Some(id) = t.id {
        let s = super::store::get(&c, id, now)?.ok_or_else(|| anyhow::anyhow!("no rule {id}"))?;
        let r = s.rule;
        (
            Some(id),
            s.project,
            s.slug,
            r.name.as_str().to_owned(),
            r.severity,
            r.condition,
        )
    } else {
        let slug = t.project.clone().unwrap_or_default();
        let project = crate::store::live_project(&c, &slug)?.map_err(anyhow::Error::msg)?;
        let when = t.when.as_deref().unwrap_or_default();
        let condition = Condition::parse(when, t.params()).map_err(anyhow::Error::msg)?;
        let name = t.name.clone().unwrap_or_else(|| UNNAMED.to_owned());
        let severity = Severity::parse(&t.severity).map_err(anyhow::Error::msg)?;
        (None, project, slug, name, severity, condition)
    };
    let tried = Tried {
        id,
        project: (project, &slug),
        name: &name,
        severity,
        condition: &condition,
    };
    let logs = crate::logs::dir(&t.data);
    let trial = trial::run(&mut c, &logs, &tried, (&base, now), &Budgets::start())?;
    if t.json {
        serde_json::to_writer_pretty(&mut *out, &trial)?;
        writeln!(out)?;
    } else {
        print(out, &trial)?;
    }
    Ok(())
}

/// `trial` as lines a person reads.
fn print(out: &mut impl Write, trial: &Trial) -> Result<()> {
    writeln!(out, "at {}: {}", trial.now, trial.in_words)?;
    let fires = if trial.would_fire { "yes" } else { "no" };
    writeln!(out, "would fire: {fires}")?;
    if let Some(value) = trial.value {
        let threshold = trial
            .threshold
            .map(|t| format!(", threshold {t}"))
            .unwrap_or_default();
        writeln!(out, "read: {value}{threshold}")?;
    }
    if let Some(to) = &trial.unscanned_to {
        writeln!(
            out,
            "not wholly read: the logs up to {to}, so more may match"
        )?;
    }
    issues(out, "fires for", trial.issues.as_deref())?;
    issues(out, "near", trial.near.as_deref())?;
    if let Some(notice) = &trial.notice {
        writeln!(out, "notice:")?;
        for line in notice.lines() {
            writeln!(out, "  {line}")?;
        }
    }
    Ok(())
}

/// A line per issue of `list` under `what`.
fn issues(out: &mut impl Write, what: &str, list: Option<&[Matched]>) -> Result<()> {
    let Some(list) = list else {
        return Ok(());
    };
    if list.is_empty() {
        writeln!(out, "{what}: no issue")?;
    }
    for m in list {
        writeln!(
            out,
            "{what}: issue {} {} {}",
            m.id,
            quoted(&m.title),
            m.value
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "trial_cli_tests.rs"]
mod tests;
