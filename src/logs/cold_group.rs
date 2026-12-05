//! A grouped count over the cold segments of one day: the value of each
//! matching row from its column, or of a whole block from its header when
//! every row of it shares one value.

use super::{
    block::{ATTRIBUTES, Block, SERVICE},
    format::Header,
    parts::Parts,
    search::{Rows, Scan},
};
use crate::logs::{
    LogLevel,
    store::aggregate::{Acc, Deadline, GroupBy, KeyRef, attribute},
};
use anyhow::Result;
use std::path::Path;
use tantivy::tokenizer::MAX_TOKEN_LEN;

/// Adds the logs of `parts`' segments that match `scan`'s query to `acc`,
/// grouped by `by`. Reading attributes stops inside a block once
/// `deadline` passed, and the scan stops there.
pub(in crate::logs::store) fn group(
    scan: &mut Scan<'_>,
    root: &Path,
    parts: &Parts,
    (by, deadline): (&GroupBy, Deadline),
    acc: &mut Acc,
) -> Result<()> {
    scan.each(root, parts, &mut Grouper { by, deadline, acc })
}

struct Grouper<'a> {
    by: &'a GroupBy,
    deadline: Deadline,
    acc: &'a mut Acc,
}

impl Grouper<'_> {
    /// The one value every row of a block of `project` under `h` has, when
    /// the header tells.
    fn constant(&self, project: u64, h: &Header) -> Option<u64> {
        match self.by {
            GroupBy::Project => Some(project),
            GroupBy::Level if h.levels.is_power_of_two() => {
                Some(u64::from(h.levels.trailing_zeros()) + 1)
            }
            _ => None,
        }
    }
}

impl Rows for Grouper<'_> {
    fn whole(&self, project: u64, h: &Header) -> bool {
        let b = self.acc.bucket(h.min_ts);
        b.is_some() && self.acc.bucket(h.max_ts) == b && self.constant(project, h).is_some()
    }

    fn take_whole(&mut self, project: u64, h: &Header) {
        if let (Some(b), Some(v)) = (self.acc.bucket(h.min_ts), self.constant(project, h)) {
            self.acc.add(b, Some(KeyRef::Num(v)), u64::from(h.rows));
        }
    }

    fn take(&mut self, project: u64, block: &Block, rows: &[usize]) -> Result<bool> {
        for &i in rows {
            if matches!(self.by, GroupBy::Attribute(_)) && self.deadline.passed() {
                return Ok(false);
            }
            let Some(b) = self.acc.bucket(block.ts[i]) else {
                continue;
            };
            match self.by {
                GroupBy::Level => {
                    let level = LogLevel::from_code(block.level[i].into()) as u64;
                    self.acc.add(b, Some(KeyRef::Num(level)), 1);
                }
                GroupBy::Project => self.acc.add(b, Some(KeyRef::Num(project)), 1),
                GroupBy::Pattern => self.acc.add(b, block.pattern[i].map(KeyRef::Num), 1),
                GroupBy::Service => {
                    // The hot index drops a term longer than tantivy keeps,
                    // so such a service counts as missing there; here too.
                    let service = block.optional(SERVICE, i)?;
                    let service = service.filter(|s| s.len() <= MAX_TOKEN_LEN);
                    self.acc.add(b, service.map(KeyRef::Text), 1);
                }
                GroupBy::Attribute(path) => {
                    let text = block.text(ATTRIBUTES, i)?;
                    let json = if text.is_empty() {
                        None
                    } else {
                        Some(serde_json::from_str(text)?)
                    };
                    let value = json.as_ref().and_then(|j| attribute(j, path));
                    self.acc.add(b, value.as_deref().map(KeyRef::Text), 1);
                }
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
#[path = "cold_group_tests.rs"]
mod tests;
