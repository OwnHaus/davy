//! Hooks for `examples/span_cold.rs` and the fuzz target `span_cold`. Not
//! an API.

use super::file::SpanFile;
use anyhow::Result;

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
