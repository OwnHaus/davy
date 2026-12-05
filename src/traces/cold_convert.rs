//! Turns one hot span day index into cold span files, one per project.

use super::{
    super::{schema, stored},
    file::{Writer, yyyymmdd},
    format::Meta,
};
use anyhow::{Context, Result, ensure};
use jiff::civil::Date;
use std::path::{Path, PathBuf};
use tantivy::{DocAddress, Index, IndexReader, ReloadPolicy, Searcher};

/// Decompressed docstore blocks the conversion keeps per segment. Spans
/// are read by end, which is near the order they were written in.
const DOC_BLOCKS: usize = 64;
/// How many spans a conversion writes between looks at its stop flag.
const STOP_EVERY: usize = 4096;

/// What the conversion of a day wrote for one project.
#[derive(Debug)]
pub(crate) struct Converted {
    pub(crate) path: PathBuf,
    pub(crate) rows: u64,
    pub(crate) bytes: u64,
}

/// How to compress.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Settings {
    pub(crate) level: i32,
    pub(crate) block_bytes: usize,
}

/// What Davy writes: zstd 9 and blocks of about 1 MiB of rows, as the
/// design measured.
pub(crate) const SETTINGS: Settings = Settings {
    level: 9,
    block_bytes: 1 << 20,
};

/// Where a span lies in the day index, ordered for the files.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    project: u64,
    end: i64,
    segment: u32,
    doc: u32,
}

/// Writes the spans of the day index at `hot` into one file per project,
/// at the path `name` gives for a project. Returns what it wrote, in
/// project order. `stop` is asked between projects and every few
/// thousand spans, and ends the work.
pub(crate) fn day(
    hot: &Path,
    day: Date,
    seq: u32,
    settings: Settings,
    name: &dyn Fn(u64) -> PathBuf,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<Converted>> {
    let index = Index::open_in_dir(hot).with_context(|| format!("open {}", hot.display()))?;
    let reader: IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .doc_store_cache_num_blocks(DOC_BLOCKS)
        .try_into()?;
    let searcher = reader.searcher();
    let keys = keys(&searcher)?;
    let fields = schema().1;
    let mut out = Vec::new();
    for group in keys.chunk_by(|a, b| a.project == b.project) {
        ensure!(!stop(), "the conversion of {day} was stopped");
        let project = group[0].project;
        let path = name(project);
        let mut w = Writer::create(&path, settings.level, settings.block_bytes)?;
        for (n, k) in group.iter().enumerate() {
            // A project may hold most of the day: stop between its spans too.
            if n % STOP_EVERY == 0 {
                ensure!(!stop(), "the conversion of {day} was stopped");
            }
            let at = DocAddress::new(k.segment, k.doc);
            w.push(&stored(&searcher, &fields, at)?)?;
        }
        let meta = Meta {
            day: yyyymmdd(day),
            project,
            seq,
        };
        let bytes = w.finish(meta)?;
        let rows = group.len() as u64;
        out.push(Converted { path, rows, bytes });
    }
    Ok(out)
}

/// Every live span of the day by project and end.
fn keys(searcher: &Searcher) -> Result<Vec<Key>> {
    let mut keys = Vec::with_capacity(usize::try_from(searcher.num_docs())?);
    for (segment, reader) in searcher.segment_readers().iter().enumerate() {
        let project = reader.fast_fields().u64("project")?;
        let end = reader.fast_fields().i64("end")?;
        let alive = reader.alive_bitset();
        for doc in 0..reader.max_doc() {
            if alive.is_some_and(|a| !a.is_alive(doc)) {
                continue;
            }
            keys.push(Key {
                project: project.first(doc).unwrap_or(0),
                end: end.first(doc).unwrap_or(0),
                segment: u32::try_from(segment)?,
                doc,
            });
        }
    }
    keys.sort_unstable();
    Ok(keys)
}

#[cfg(test)]
#[path = "cold_convert_tests.rs"]
mod tests;
