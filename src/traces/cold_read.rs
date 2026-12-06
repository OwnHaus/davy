//! Reads of the cold span files of a day: a trace through the blooms, and
//! a scan of the blocks a header lets through. Which segments a read takes
//! beside the hot index is `Parts`, as for logs, so no span is read twice
//! or missed while a day turns cold or retention cuts it. A file in the
//! object store is read behind its stub, by range, as a cold log file is.

use super::{
    block::Columns,
    file::SpanFile,
    format::{BlockKind, ERROR, Header, SEGMENT},
};
use crate::{
    logs::store::cold::{
        BUDGET, Kind, layout,
        parts::Parts,
        source::{self, Seg, missing},
    },
    traces::store::StoredSpan,
};
use anyhow::Result;
use jiff::civil::Date;
use std::{path::Path, time::Instant};

/// Opens `project`'s file in segment `seq` of `day`, local or behind its
/// stub, checked to be that file; the store's requests end by `deadline`.
/// `None` when the project has no file there.
fn open(
    root: &Path,
    (day, seq, project): (Date, u32, u64),
    deadline: Instant,
) -> Result<Option<SpanFile<Seg>>> {
    let seg = layout::segment_dir(root, day, seq);
    let mut path = layout::file(Kind::Spans, &seg, project);
    let store = || source::store(root, Kind::Spans);
    let at = (day, seq, project);
    match source::open_with(&mut path, Kind::Spans, at, store, deadline, SpanFile::read) {
        Ok(file) => {
            file.belongs(day, project)?;
            Ok(Some(file))
        }
        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(e.context(format!("reading {}", path.display()))),
    }
}

/// The spans of `trace` in `project` the cold files of `parts` hold, and
/// how many blocks were read for them. The lookup reads through
/// `query_cold`; this whole read stays for the `cold_bench` example, which
/// counts the blocks a trace costs.
pub(in crate::traces::store) fn trace(
    root: &Path,
    parts: &Parts,
    project: u64,
    trace: &[u8; 16],
) -> Result<(Vec<StoredSpan>, usize)> {
    let (mut spans, mut read) = (Vec::new(), 0);
    let deadline = Instant::now() + BUDGET;
    for seq in parts.segments.iter().rev() {
        let Some(mut file) = open(root, (parts.day, *seq, project), deadline)? else {
            continue;
        };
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
/// It reads the cold part only and visits blocks before that check, so a
/// search must read the hot part from the same parts, drop the visits of
/// a scan that fails with `CHANGED` and retry it, as `read_trace` does.
pub(crate) fn scan(
    root: &Path,
    day: Date,
    which: Blocks,
    mut visit: impl FnMut(u64, &Columns),
) -> Result<usize> {
    let parts = Parts::of(root, day)?;
    let (mut read, deadline) = (0, Instant::now() + BUDGET);
    for seq in parts.segments.iter().rev() {
        let seg = layout::segment_dir(root, day, *seq);
        for (project, _) in layout::files(Kind::Spans, &seg)? {
            let Some(mut file) = open(root, (day, *seq, project), deadline)? else {
                continue;
            };
            // Last block first: a range read from the store fetches the
            // bytes before a block with it, so the blocks before come free.
            for i in (0..file.footer.blocks.len()).rev() {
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
