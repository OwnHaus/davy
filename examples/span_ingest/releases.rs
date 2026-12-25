//! The releases of the `ingest` modes, and the bytes they leave.

use super::{Rng, s};
use anyhow::Result;
use davy::traces::Batch;
use std::path::Path;

/// The modes of `ingest`.
pub const MODES: [&str; 6] = [
    "tagged",
    "untagged",
    "four",
    "distinct",
    "four+untagged",
    "distinct+untagged",
];

/// Puts a release on every span for `four` and `distinct`, one of four
/// of 40 characters or one of its own; other modes keep the corpus.
pub fn releases(batches: &mut [Batch], mode: &str, rng: &mut Rng) {
    let Some(mode) = ["four", "distinct"]
        .into_iter()
        .find(|m| mode.starts_with(m))
    else {
        return;
    };
    let four: Vec<String> = (0..4).map(|_| rng.hex(40)).collect();
    for batch in batches {
        for span in &mut batch.spans {
            let release = if mode == "four" {
                four[usize::try_from(rng.below(4)).unwrap_or(0)].clone()
            } else {
                rng.hex(40)
            };
            span.attributes.retain(|(k, _)| k != "sentry.release");
            span.attributes
                .push(("sentry.release".to_owned(), s(release)));
        }
        batch.recount();
    }
}

/// The bytes of the files under `dir`, its subdirectories included.
pub fn size(dir: &Path) -> Result<u64> {
    let mut bytes = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        bytes += if meta.is_dir() {
            size(&entry.path())?
        } else {
            meta.len()
        };
    }
    Ok(bytes)
}
