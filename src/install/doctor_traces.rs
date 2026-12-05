//! The doctor check `traces`, shown with `--unstable-traces`: the days of
//! spans, what they take, and whether a trace writer runs on them.

use super::{Check, Status, not_ok, ok};
use crate::{backup::pause, logs::store::parse_day, text::size, usage::disk};
use jiff::civil::Date;
use std::path::Path;

const NAME: &str = "traces";

/// The check for the data directory `data`, which `d` names for a shell,
/// with `today` the UTC day still open. Cold span files have no checksum
/// to verify yet: none are written before the cold tier of "Traces" in
/// docs/design.md.
pub(super) fn traces(data: &Path, d: &str, today: Date) -> Check {
    let root = crate::traces::store::dir(data);
    if !root.is_dir() {
        return ok(NAME, "no span is stored yet");
    }
    let days = match std::fs::read_dir(&root) {
        Ok(entries) => entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| e.file_name().to_str().and_then(parse_day).is_some())
            .count(),
        Err(e) => return unreadable(&format!("{}: {e}", root.display()), d),
    };
    let taken = match disk::measure(data, today) {
        Ok(disk) if disk.trace_cold > 0 => format!(
            "{} hot and {} cold",
            size(disk.traces_hot()),
            size(disk.trace_cold)
        ),
        Ok(disk) => size(disk.traces_hot()),
        Err(_) => "an unknown size".to_owned(),
    };
    let writer = match pause::running(&root) {
        Ok(true) => "a trace writer runs on them",
        Ok(false) => "no trace writer runs on them",
        Err(e) => return unreadable(&format!("{e:#}"), d),
    };
    let (s, take) = if days == 1 {
        ("", "takes")
    } else {
        ("s", "take")
    };
    ok(
        NAME,
        format!("{days} day{s} of spans {take} {taken}; {writer}"),
    )
}

fn unreadable(e: &str, d: &str) -> Check {
    not_ok(
        NAME,
        Status::Warn,
        format!("trace directory not read: {e}"),
        format!("make {d} readable by the user doctor runs as"),
    )
}

#[cfg(test)]
#[path = "doctor_traces_tests.rs"]
mod tests;
