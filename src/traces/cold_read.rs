//! Reads of the cold span files of a day: a trace through the blooms, and
//! a scan of the blocks a header lets through. Which segments a read takes
//! beside the hot index is `Parts`, as for logs, so no span is read twice
//! or missed while a day turns cold or retention cuts it.

use super::{
    block::Columns,
    file::SpanFile,
    format::{BlockKind, ERROR, Header, SEGMENT},
};
use crate::{
    logs::store::cold::{Kind, layout, parts::Parts},
    traces::store::StoredSpan,
};
use anyhow::Result;
use jiff::civil::Date;
use std::path::Path;

/// The spans of `trace` in `project` the cold files of `parts` hold, and
/// how many blocks were read for them.
pub(in crate::traces::store) fn trace(
    root: &Path,
    parts: &Parts,
    project: u64,
    trace: &[u8; 16],
) -> Result<(Vec<StoredSpan>, usize)> {
    let (mut spans, mut read) = (Vec::new(), 0);
    for dir in parts.segment_dirs(root) {
        let path = layout::file(Kind::Spans, &dir, project);
        if !path.exists() {
            continue;
        }
        let mut file = SpanFile::open(&path)?;
        file.belongs(parts.day, project)?;
        let (found, blocks) = file.trace(trace)?;
        spans.extend(found);
        read += blocks;
    }
    Ok((spans, read))
}

/// Which blocks a scan reads, by their headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocks {
    /// Every block.
    All,
    /// Blocks that hold a segment: segment blocks, and error blocks with
    /// the segment bit.
    Segments,
    /// Blocks that hold an error span.
    Errors,
}

impl Blocks {
    fn wants(self, h: &Header) -> bool {
        match self {
            Self::All => true,
            Self::Segments => h.bits & SEGMENT != 0,
            Self::Errors => h.kind == BlockKind::Errors && h.bits & ERROR != 0,
        }
    }
}

/// Hands the columns of each block of `which` in the cold files of `day`
/// under the trace directory `root` to `visit`, with the project of its
/// file, decompressing no attributes. Returns how many blocks it read.
/// Fails with `CHANGED` when the day's segments changed while it read.
pub(crate) fn scan(
    root: &Path,
    day: Date,
    which: Blocks,
    mut visit: impl FnMut(u64, &Columns),
) -> Result<usize> {
    let parts = Parts::of(root, day)?;
    let mut read = 0;
    for dir in parts.segment_dirs(root) {
        for (project, path) in layout::local_files(Kind::Spans, &dir)? {
            let mut file = SpanFile::open(&path)?;
            file.belongs(day, project)?;
            for i in 0..file.footer.blocks.len() {
                if which.wants(&file.footer.blocks[i].header) {
                    read += 1;
                    visit(project, &file.columns(i)?);
                }
            }
        }
    }
    parts.unchanged(root)?;
    Ok(read)
}

#[cfg(test)]
#[path = "cold_read_tests.rs"]
mod tests;
