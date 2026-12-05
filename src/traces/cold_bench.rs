//! Hooks for `examples/span_cold.rs` and the fuzz target `span_cold`. Not
//! an API.

pub use super::read::Blocks;
use super::{
    convert::{SETTINGS, day},
    file::SpanFile,
    read,
};
use anyhow::Result;
use jiff::civil::Date;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// What the conversion of a day wrote.
#[derive(Debug, Default)]
pub struct Written {
    pub files: Vec<PathBuf>,
    pub rows: u64,
    pub bytes: u64,
}

/// Converts the day index at `hot` into files in `out`, as Davy does.
pub fn convert(hot: &Path, day_: Date, out: &Path) -> Result<Written> {
    let name = |project: u64| out.join(format!("{project}.dsc"));
    let mut w = Written::default();
    for c in day(hot, day_, 1, SETTINGS, &name, &|| false)? {
        w.rows += c.rows;
        w.bytes += c.bytes;
        w.files.push(c.path);
    }
    Ok(w)
}

/// The spans of one name a scan counted.
#[derive(Debug, Default)]
pub struct Group {
    pub count: u64,
    pub errors: u64,
    /// Their durations in nanoseconds, in the order read.
    pub durations: Vec<u64>,
}

/// What a scan of a cold day read, and its spans by name.
#[derive(Debug, Default)]
pub struct Scanned {
    pub blocks: usize,
    pub rows: u64,
    pub groups: BTreeMap<String, Group>,
}

/// Reads the blocks of `which` in the cold files of `day` under the trace
/// directory `root` and groups their spans by name, segments only when
/// `which` is [`Blocks::Segments`] and failed spans only for
/// [`Blocks::Errors`].
pub fn scan(root: &Path, day: Date, which: Blocks) -> Result<Scanned> {
    let mut s = Scanned::default();
    s.blocks = read::scan(root, day, which, |_, c| {
        for i in 0..c.len() {
            s.rows += 1;
            let wanted = match which {
                Blocks::All => true,
                Blocks::Segments => c.segment(i),
                Blocks::Errors => c.error(i),
            };
            if wanted {
                let g = s.groups.entry(c.names[i].clone()).or_default();
                g.count += 1;
                g.errors += u64::from(c.error(i));
                g.durations.push(c.durations[i]);
            }
        }
    })?;
    Ok(s)
}

/// Reads `bytes` as a cold span file: the footer, then each block's
/// columns alone and whole, then the spans of `trace` through the blooms.
/// Returns the rows read.
pub fn read(bytes: &[u8], trace: &[u8; 16]) -> Result<u64> {
    let mut f = SpanFile::read(bytes)?;
    let mut rows = 0;
    for i in 0..f.footer.blocks.len() {
        rows += f.columns(i)?.len() as u64;
        let (columns, attributes) = f.block(i)?;
        anyhow::ensure!(
            columns.len() == attributes.len(),
            "rows and attributes differ"
        );
    }
    f.trace(trace)?;
    Ok(rows)
}
