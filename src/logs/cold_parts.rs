//! What of a day a read takes, hot and cold, for logs and spans alike.
//!
//! A day is read as its hot index, if it has one, and its segments, except
//! that a hot day sealed for a segment that exists is left out: that
//! segment holds the same rows. The segments are listed first and again
//! once the day is read. A day that turned cold in between, or lost a
//! segment to retention, makes the pass start over, as a day deleted while
//! it is read does: so no row is read twice or missed.

use super::layout;
use anyhow::{Result, bail};
use jiff::civil::Date;
use std::path::{Path, PathBuf};

/// Text a pass fails with when a day changed tier while it was read, so
/// that `retrying` runs it again.
pub(crate) const CHANGED: &str = "a day changed tier while it was read";

/// What of one day a pass reads.
pub(crate) struct Parts {
    pub(crate) day: Date,
    /// Whether to read the hot index.
    pub(crate) hot: bool,
    /// The segments to read, as listed before the hot day was looked at.
    pub(crate) segments: Vec<u32>,
}

impl Parts {
    pub(crate) fn of(root: &Path, day: Date) -> Result<Self> {
        let segments = layout::segments(root, day)?;
        let seal = layout::seal(&root.join(day.to_string()))?;
        Ok(Self {
            day,
            hot: seal.is_none_or(|s| !segments.contains(&s)),
            segments,
        })
    }

    /// The directories of the segments to read, newest first.
    pub(crate) fn segment_dirs(&self, root: &Path) -> Vec<PathBuf> {
        let dirs = self.segments.iter().rev();
        dirs.map(|s| layout::segment_dir(root, self.day, *s))
            .collect()
    }

    /// Fails with [`CHANGED`] when the day's segments are not those read.
    pub(crate) fn unchanged(&self, root: &Path) -> Result<()> {
        if layout::segments(root, self.day)? != self.segments {
            bail!(CHANGED);
        }
        Ok(())
    }
}

/// Runs `f` a second time when its first pass met a day that retention
/// deleted between the `meta.json` check and the open, or that turned
/// cold while it was read. tantivy reports a deleted file only as text, so
/// a pass that no longer sees the day is the way to recover.
pub(crate) fn retrying<T>(f: impl Fn() -> Result<T>) -> Result<T> {
    f().or_else(|e| {
        let missing = format!("{e:#}");
        if missing.contains("does not exist")
            || missing.contains("No such file")
            || missing.contains(CHANGED)
        {
            f()
        } else {
            Err(e)
        }
    })
}
