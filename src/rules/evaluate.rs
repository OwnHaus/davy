//! The evaluator: every [`RULES_EVERY`] one pass reads the `issue.frequency`
//! and `log.count` rules at one `now`, within its budgets, and sends what
//! it found to the writer as one job. It never writes itself. See "The
//! evaluator" and "Budgets" in docs/design.md.

use super::{
    Condition, Params,
    apply::{Found, Reading},
    frequency::{self, Frequency},
    log_count::{self, LogCount},
};
use crate::{
    compare,
    event::Timestamp,
    store::{self, Job, Refused},
};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

/// How often a pass starts.
pub const RULES_EVERY: Duration = Duration::from_secs(60);
/// What a pass may spend on log reads, all its rules together.
pub const LOGS_BUDGET: Duration = Duration::from_secs(5);
/// A rule cut this many passes in a row is reported, once.
pub const CUTS_REPORTED: u32 = 5;

/// Whether the deadline of a pass's SQLite reads has passed.
pub type Passed = Arc<dyn Fn() -> bool + Send + Sync>;

/// What one pass may spend: SQLite reads until `sqlite` says the deadline
/// passed, and `logs` for every log read together.
#[derive(Clone)]
pub struct Budgets {
    pub sqlite: Passed,
    pub logs: Duration,
}

impl Budgets {
    /// The budgets of a pass that starts now: [`compare::sqlite::BUDGET`]
    /// and [`LOGS_BUDGET`].
    #[must_use]
    pub fn start() -> Self {
        Self {
            sqlite: Arc::new(compare::sqlite::deadline(compare::sqlite::BUDGET)),
            logs: LOGS_BUDGET,
        }
    }
}

/// A rule a pass reads.
#[derive(Clone, Debug)]
pub struct Due {
    pub id: i64,
    pub project: i64,
    pub condition: Condition,
    /// A draft, read after the live rules of its turn.
    pub draft: bool,
}

/// The budget a rule's read spends: SQLite for `issue.frequency`, the
/// logs for `log.count`. Each turns on its own, so rules that fit one
/// cannot push the rules of the other out of their turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Sqlite,
    Logs,
}

impl Class {
    fn of(condition: &Condition) -> Self {
        match condition {
            Condition::LogCount { .. } => Self::Logs,
            _ => Self::Sqlite,
        }
    }
}

/// The evaluator's state between passes: its connection, where the logs
/// are, for each [`Class`] the live rule and the draft its turns start
/// after, and each rule's cuts in a row.
pub struct Evaluator {
    c: Connection,
    logs: PathBuf,
    after: [Option<i64>; 4],
    cuts: HashMap<i64, u32>,
}

impl Evaluator {
    /// An evaluator reading `c`, a read-only connection of its own, and
    /// the log indexes under `logs`.
    #[must_use]
    pub fn new(c: Connection, logs: PathBuf) -> Self {
        Self {
            c,
            logs,
            after: [None; 4],
            cuts: HashMap::new(),
        }
    }

    /// One pass at `now`: each rule due, read within `budgets`, first the
    /// rules read in SQLite, then the rules read in the logs. In each of
    /// the two the live rules go first and the drafts get what they left,
    /// so drafts never delay or cut a live rule. Live rules and drafts
    /// each start after the rule their turn last stopped at.
    pub fn pass(&mut self, now: Timestamp, budgets: &Budgets) -> Result<Found> {
        let due = due(&self.c, now)?;
        let mut found = Found {
            at: now,
            rules: Vec::with_capacity(due.len()),
        };
        for class in [Class::Sqlite, Class::Logs] {
            let started = Instant::now();
            for draft in [false, true] {
                let rules: Vec<&Due> = due
                    .iter()
                    .filter(|r| Class::of(&r.condition) == class && r.draft == draft)
                    .collect();
                let turn = match (class, draft) {
                    (Class::Sqlite, false) => 0,
                    (Class::Sqlite, true) => 1,
                    (Class::Logs, false) => 2,
                    (Class::Logs, true) => 3,
                };
                self.turn(turn, &rules, (now, budgets, started), &mut found);
            }
        }
        self.cuts.retain(|id, _| due.iter().any(|r| r.id == *id));
        Ok(found)
    }

    /// Reads `rules`, all of one class and either live or drafts, by id,
    /// starting after the rule turn `turn` of the pass before stopped at.
    /// The next turn starts after the last rule read before the first
    /// cut, or after the first rule tried when that one is cut, so a rule
    /// whose read alone does not fit the budget cannot hold every turn at
    /// itself. A log read gets what is left of the budget since
    /// `started`, the start of the class's live turn. A rule whose read
    /// failed is left out of what the pass found, with a warning.
    fn turn(
        &mut self,
        turn: usize,
        rules: &[&Due],
        (now, budgets, started): (Timestamp, &Budgets, Instant),
        found: &mut Found,
    ) {
        let after = self.after[turn];
        let start = rules.iter().position(|r| Some(r.id) > after).unwrap_or(0);
        let mut cut = false;
        for (n, rule) in rules[start..].iter().chain(&rules[..start]).enumerate() {
            let logs = budgets.logs.saturating_sub(started.elapsed());
            let reading = match self.read(rule, now, &budgets.sqlite, logs) {
                Ok(reading) => reading,
                Err(e) => {
                    crate::self_report::warn(
                        "rules",
                        format!(
                            "rule {} was not read in this pass, as its read failed: {e:#}",
                            rule.id
                        ),
                    );
                    if !cut {
                        self.after[turn] = Some(rule.id);
                    }
                    continue;
                }
            };
            if reading == Reading::Cut {
                if !cut && n == 0 {
                    self.after[turn] = Some(rule.id);
                }
                cut = true;
                self.cut(rule.id);
            } else {
                if !cut {
                    self.after[turn] = Some(rule.id);
                }
                self.cuts.remove(&rule.id);
            }
            found.rules.push((rule.id, reading));
        }
    }

    /// Reads `rule` at `now`: SQLite until `sqlite` says the deadline
    /// passed, the logs for `logs` at most. An error of the log index
    /// counts as a cut read, as it proves nothing either way.
    fn read(
        &mut self,
        rule: &Due,
        now: Timestamp,
        sqlite: &Passed,
        logs: Duration,
    ) -> Result<Reading> {
        Ok(match &rule.condition {
            Condition::IssueFrequency {
                threshold,
                window,
                level,
            } => {
                let f = Frequency {
                    threshold: *threshold,
                    window_ms: window.ms(),
                    level: *level,
                };
                let passed = Arc::clone(sqlite);
                compare::sqlite::within(
                    &mut self.c,
                    move || passed(),
                    |c| frequency::read(c, (rule.id, rule.project), f, now, false),
                )?
                .map_or(Reading::Cut, Reading::Frequency)
            }
            Condition::LogCount { .. } => {
                let Some(count) = log_count(&rule.condition) else {
                    return Ok(Reading::Cut);
                };
                match log_count::read(&self.logs, rule.project, &count, now, logs) {
                    Ok(log_count::Read::Counted(n)) => Reading::Logs(n),
                    Ok(log_count::Read::Cut { .. }) | Err(_) => Reading::Cut,
                }
            }
            Condition::IssueNew(_) | Condition::IssueRegressed(_) => Reading::Cut,
        })
    }

    /// Counts a cut of rule `id`, and reports the rule the pass it reaches
    /// [`CUTS_REPORTED`] cuts in a row. Returns whether it reported.
    fn cut(&mut self, id: i64) -> bool {
        let n = self.cuts.entry(id).or_default();
        *n = n.saturating_add(1);
        let report = *n == CUTS_REPORTED;
        if report {
            crate::self_report::warn(
                "rules",
                format!(
                    "rule {id} was not read in {CUTS_REPORTED} passes in a row, as its reads ran out of time; \
                     it opens and closes no firing until a pass reads it"
                ),
            );
        }
        report
    }
}

/// The search a `log.count` condition counts, None for another kind.
#[must_use]
pub fn log_count(condition: &Condition) -> Option<LogCount> {
    match condition {
        Condition::LogCount {
            window,
            query,
            level,
            pattern,
            ..
        } => Some(LogCount {
            window_ms: window.ms(),
            query: query.clone(),
            level: *level,
            pattern: *pattern,
        }),
        _ => None,
    }
}

/// The rules a pass reads at `now`, by id: of the two kinds read by count,
/// not paused, not a draft past its expiry and not of a project being
/// removed. A rule whose stored text Davy cannot read is left out with a
/// warning, as the writer leaves it out.
pub fn due(c: &Connection, now: Timestamp) -> Result<Vec<Due>> {
    let rows: Vec<(i64, i64, String, String, bool)> = c
        .prepare_cached(DUE)?
        .query_map(params![now], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut due = Vec::with_capacity(rows.len());
    for (id, project, kind, condition, draft) in rows {
        let parsed = serde_json::from_str::<Params>(&condition)
            .map_err(|e| e.to_string())
            .and_then(|p| Condition::parse(&kind, p));
        match parsed {
            Ok(condition) => due.push(Due {
                id,
                project,
                condition,
                draft,
            }),
            Err(why) => crate::self_report::warn(
                "rules",
                format!("rule {id} is not evaluated, as Davy cannot read what is stored: {why}"),
            ),
        }
    }
    Ok(due)
}

/// The rules [`due`] reads.
pub(crate) const DUE: &str = "SELECT id, project_id, kind, condition, state='draft' FROM rules
     WHERE kind IN ('issue.frequency', 'log.count') AND state IN ('draft', 'live')
       AND (expires_at IS NULL OR expires_at>?1)
       AND project_id NOT IN (SELECT id FROM removed_projects)
     ORDER BY id";

/// Where a pass gets its `now` and its budgets.
pub type Clock = (fn() -> Timestamp, fn() -> Budgets);

/// Opens an evaluator, as [`spawn`] does, again after a pass panicked.
pub type Open = Box<dyn Fn() -> Result<Evaluator> + Send>;

/// Passes that panicked in a row after which the loop ends.
pub const PANICS_IN_A_ROW: u32 = 3;

/// Runs a pass every `every`, the first at once, at the time `now` gives,
/// with the budgets `budgets` gives, and sends what each found to the
/// writer, waiting until it is applied. A pass that found no rule sends
/// nothing. A full queue skips the pass, as the next one reads again; a
/// writer that stopped ends the loop. A pass that panicked is reported
/// and the next one reads with an evaluator from `open`; after
/// [`PANICS_IN_A_ROW`] in a row the loop ends, reported.
pub async fn run(
    mut ev: Evaluator,
    open: Open,
    sender: store::Sender,
    every: Duration,
    (now, budgets): Clock,
) {
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut panics = 0;
    loop {
        ticks.tick().await;
        let pass = tokio::task::spawn_blocking(move || {
            let found = ev.pass(now(), &budgets());
            (ev, found)
        })
        .await;
        let found = match pass {
            Ok((back, found)) => {
                ev = back;
                panics = 0;
                found
            }
            Err(e) => {
                panics += 1;
                match reopen(&open, &e, panics) {
                    Some(new) => {
                        ev = new;
                        continue;
                    }
                    None => return,
                }
            }
        };
        let found = match found {
            Ok(found) if found.rules.is_empty() => continue,
            Ok(found) => found,
            Err(e) => {
                crate::self_report::warn("rules", format!("a pass of the rules failed: {e:#}"));
                continue;
            }
        };
        match store::queue(&sender, Job::Rules(found)) {
            Ok(queued) => match queued.applied().await {
                Err(Refused::Stopped) => return,
                Err(e) => crate::self_report::warn(
                    "rules",
                    format!("a pass of the rules was not applied: {e}"),
                ),
                Ok(()) => {}
            },
            Err(Refused::Stopped) => return,
            Err(_) => {}
        }
    }
}

/// Reports the pass that stopped with `e`, the `panics`th in a row, and
/// opens the evaluator of the next one; None ends the loop.
fn reopen(open: &Open, e: &tokio::task::JoinError, panics: u32) -> Option<Evaluator> {
    if panics >= PANICS_IN_A_ROW {
        crate::self_report::error(
            "rules",
            format!(
                "a pass of the rules stopped: {e}; that is {panics} in a row, so no rule is evaluated until Davy starts again"
            ),
        );
        return None;
    }
    crate::self_report::error(
        "rules",
        format!("a pass of the rules stopped: {e}; the next pass reads with a new connection"),
    );
    match open() {
        Ok(ev) => Some(ev),
        Err(e) => {
            crate::self_report::error(
                "rules",
                format!(
                    "no rule is evaluated until Davy starts again, as the rules' connection did not open: {e:#}"
                ),
            );
            None
        }
    }
}

/// Spawns the evaluator of the store in `data` when `on`, as
/// `--unstable-rules` asks; without it the task ends at once and no pass
/// runs.
pub fn spawn(
    data: &std::path::Path,
    sender: &store::Sender,
    on: bool,
) -> Result<tokio::task::JoinHandle<()>> {
    if !on {
        return Ok(tokio::spawn(async {}));
    }
    let open = opener(data.to_path_buf());
    let ev = open()?;
    Ok(tokio::spawn(run(
        ev,
        open,
        sender.clone(),
        RULES_EVERY,
        (crate::time::now_ms, Budgets::start),
    )))
}

/// Opens an evaluator of the store in `data`: a read-only connection of
/// its own and the log indexes.
pub fn opener(data: PathBuf) -> Open {
    Box::new(move || {
        Ok(Evaluator::new(
            crate::query::open(&data)?,
            crate::logs::dir(&data),
        ))
    })
}

#[cfg(test)]
#[path = "evaluate_tests.rs"]
mod tests;
