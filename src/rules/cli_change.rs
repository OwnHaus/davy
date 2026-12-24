//! `davy rule pause`, `resume` and `remove`: changes that take a rule's id
//! alone, each with its ledger row, and the PagerDuty resolves a pause or
//! removal owes, of which a full outbox may drop some.

use super::{
    entry,
    store::{self, Stored},
    words::{self, quoted},
};
use crate::{alert::resolves, ledger};
use anyhow::Result;
use rusqlite::Connection;
use std::{io::Write, path::Path};

/// A change of `davy rule` that takes a rule's id alone and keeps it.
#[derive(Clone, Copy)]
pub(super) enum Change {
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
    ) -> Result<std::result::Result<(Stored, usize), String>> {
        Ok(match self {
            Self::Pause => store::pause(c, id, now)?,
            Self::Resume => store::resume(c, id, now)?.map(|was| (was, 0)),
        })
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
pub(super) fn change(
    out: &mut impl Write,
    data: &Path,
    change: Change,
    id: i64,
    now: i64,
) -> Result<()> {
    let c = crate::store::open_current(data)?;
    let was = ledger::recorded_as(&c, |tx| {
        let was = change.apply(tx, id, now)?;
        // A refused change names the rule as it is, when there is one.
        let looked;
        let found = if let Ok((was, _)) = &was {
            Some(was)
        } else {
            looked = store::get(tx, id, now)?;
            looked.as_ref()
        };
        let summary =
            change.summary(id, found) + &lost(was.as_ref().map_or(0, |(_, dropped)| *dropped));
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
    let (was, dropped) = was;
    writeln!(
        out,
        "rule {id} {} {}",
        quoted(was.rule.name.as_str()),
        change.done()
    )?;
    said(out, dropped)
}

/// Removes rule `id` and prints so: pauses it in one transaction, then
/// deletes its firings a batch a transaction, so a rule with many firings
/// never holds the writer long, and in the last the rule with its targets
/// and its ledger row. A refusal leaves its row at once.
pub(super) fn remove(out: &mut impl Write, data: &Path, id: i64, now: i64) -> Result<()> {
    let c = crate::store::open_current(data)?;
    let row = |was: Option<&(Stored, usize)>| {
        let (slug, summary) = match was {
            Some((was, dropped)) => (
                Some(was.slug.as_str()),
                format!(
                    "removed {}: {}{}",
                    quoted(was.rule.name.as_str()),
                    words::of(&was.rule.condition),
                    lost(*dropped)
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
        quoted(was.0.rule.name.as_str())
    )?;
    said(out, was.1)
}

/// What the ledger adds to a change whose PagerDuty resolves a full outbox
/// dropped some of: nothing when it dropped none.
pub(in crate::rules) fn lost(dropped: usize) -> String {
    if dropped == 0 {
        String::new()
    } else {
        format!(", {dropped} PagerDuty resolve(s) dropped")
    }
}

/// Prints, to the operator, the resolves a full outbox dropped, if any.
fn said(out: &mut impl Write, dropped: usize) -> Result<()> {
    if let Some(line) = resolves::dropped(dropped) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}
