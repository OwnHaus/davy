//! Hour rows, built per segment from its committed minute rows, with the
//! marker that says an hour is built. See "Rows, not points" under
//! "Metrics" in docs/design.md.

use super::{
    row::Row,
    store::{self, Doc, Segment},
};
use anyhow::Result;
use std::collections::BTreeMap;

/// An hour, unix seconds.
pub const HOUR: i64 = 3_600;
/// How long after its end an hour closes and is built.
pub const BUILD_AFTER: i64 = 5 * 60;

/// Whether the hour starting at `hour` is closed at `now`, unix seconds.
pub fn closed(hour: i64, now: i64) -> bool {
    now >= hour + HOUR + BUILD_AFTER
}

/// Rows folded per series and bounds id.
pub type Folded = BTreeMap<(u64, u64), Row>;

/// Adds `row` of series and bounds `key` into `folded`.
pub fn fold(folded: &mut Folded, key: (u64, u64), row: &Row) {
    let row = row.as_stored();
    match folded.get_mut(&key) {
        Some(sum) => sum.merge(&row),
        None => {
            folded.insert(key, row);
        }
    }
}

/// Builds hour `hour` of `segment` from its minute rows, committing the
/// ones staged first: its hour rows and its marker, written for the next
/// commit. The rows are folded as they are read, so a build holds one
/// row per series and bounds of the hour, not every minute row of it.
pub fn build(segment: &mut Segment, hour: i64) -> Result<()> {
    if segment.staged(hour) {
        segment.commit()?;
    }
    let mut folded = Folded::new();
    store::each(segment, Doc::Minute, hour, hour + HOUR, |stored| {
        fold(&mut folded, (stored.series, stored.bounds), &stored.row);
    })?;
    write(segment, hour, &folded)?.report();
    segment.add_hour_built(hour)
}

/// Builds every hour of `segment` with committed minute rows and no
/// marker that is closed at `now`, or every one when `now` is `None`, as
/// a segment that ends needs.
pub fn build_closed(segment: &mut Segment, now: Option<i64>) -> Result<()> {
    let due: Vec<i64> = segment
        .unbuilt
        .iter()
        .copied()
        .filter(|h| now.is_none_or(|now| closed(*h, now)))
        .collect();
    for hour in due {
        build(segment, hour)?;
    }
    Ok(())
}

/// Readies hour `hour` of `segment` for minute rows written after it
/// closed: built when it has minute rows and no marker, or marked when it
/// has none, so the rows written with it and their fold are all the hour
/// lacks. A marked hour needs nothing: every row written into it since
/// was written with its fold, so none waits for a commit here, and late
/// points at the memory bound never commit once a point.
pub fn ready(segment: &mut Segment, hour: i64) -> Result<()> {
    if segment.marked.contains(&hour) {
        return Ok(());
    }
    if segment.unbuilt.contains(&hour) || segment.staged(hour) {
        return build(segment, hour);
    }
    segment.add_hour_built(hour)
}

/// Writes `folded` as the hour rows of `hour`. A row the segment cannot
/// take while it stays whole, as one whose buckets do not encode, is
/// dropped and counted, so it is never tried again; a failure of the
/// segment is returned.
pub fn write(segment: &mut Segment, hour: i64, folded: &Folded) -> Result<Dropped> {
    let mut dropped = Dropped::default();
    for (&(series, bounds), row) in folded {
        let added = segment.add_row(Doc::Hour, hour, series, bounds, row);
        dropped.note(segment, added)?;
    }
    Ok(dropped)
}

/// Rows dropped as no segment can take them, and the first reason.
#[derive(Default)]
pub struct Dropped {
    pub rows: u64,
    pub first: Option<anyhow::Error>,
}

impl Dropped {
    /// Counts `r`, a row's write into `segment`, as dropped when it
    /// failed and the segment stayed whole; the segment's own failure is
    /// returned.
    pub fn note(&mut self, segment: &Segment, r: Result<()>) -> Result<()> {
        match r {
            Err(e) if segment.failed => Err(e),
            Err(e) => {
                self.rows += 1;
                self.first.get_or_insert(e);
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    pub fn add(&mut self, other: Self) {
        self.rows += other.rows;
        if let Some(e) = other.first {
            self.first.get_or_insert(e);
        }
    }

    /// Says so to Davy's own project when a row was dropped.
    pub fn report(self) {
        if let Some(e) = self.first {
            crate::self_report::warn(
                "metric writer",
                format_args!(
                    "{} metric rows dropped, as none could be written: {e:#}",
                    self.rows
                ),
            );
        }
    }
}
