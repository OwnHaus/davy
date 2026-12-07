//! The doctor check `traces`: the days of spans, what they take, whether a trace writer runs on them, and every
//! cold block's checksum, as the check `cold` reads cold log files.

use super::{Check, Status, cold::plural, not_ok, ok, worse};
use crate::{
    backup::pause,
    logs::store::{cold::Verified, parse_day},
    text::size,
    traces::store::{cold, floor},
    usage::disk,
};
use jiff::civil::Date;
use std::{collections::BTreeSet, path::Path};

const NAME: &str = "traces";

/// The check for the data directory `data`, which `d` names for a shell,
/// with `today` the UTC day still open.
pub(super) fn traces(data: &Path, d: &str, today: Date) -> Check {
    let root = crate::traces::store::dir(data);
    if !root.is_dir() {
        return ok(NAME, "no span is stored yet");
    }
    let mut days: BTreeSet<Date> = match std::fs::read_dir(&root) {
        Ok(entries) => entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().to_str().and_then(parse_day))
            .collect(),
        Err(e) => return unreadable(&format!("{}: {e}", root.display()), d),
    };
    let verified = match cold::verify(&root) {
        Ok(v) => v,
        Err(e) => return unreadable(&format!("{e:#}"), d),
    };
    days.extend(verified.days.iter().map(|(day, _)| *day));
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
    let take = if days.len() == 1 { "takes" } else { "take" };
    let n = plural(days.len() as u64, "day", "days");
    let summary = format!("{n} of spans {take} {taken}; {writer}");
    checked(summary, &verified)
}

/// The check's result: `summary`, and what the check of the cold span
/// files found.
fn checked(summary: String, v: &Verified) -> Check {
    if v.files == 0 {
        return ok(NAME, summary);
    }
    let remote = if v.remote > 0 {
        format!(
            ", {} of {} in the object store, whose stubs are whole",
            plural(v.remote, "file", "files"),
            size(v.remote_bytes),
        )
    } else {
        String::new()
    };
    let cold = format!(
        "{} in {}{remote}",
        plural(v.blocks, "cold block", "cold blocks"),
        plural(v.files, "file", "files"),
    );
    if v.bad_count == 0 {
        return ok(
            NAME,
            format!("{summary}; {cold}, every block's checksum matches"),
        );
    }
    let more = if v.bad_count > v.bad.len() as u64 {
        "; and more"
    } else {
        ""
    };
    not_ok(
        NAME,
        Status::Warn,
        format!(
            "{summary}; {cold}, {} failed the check, and a trace read that reaches one says spans may be missing: {}{more}",
            plural(v.bad_count, "file or block", "files or blocks"),
            v.bad.join("; "),
        ),
        "restore each file named from a backup, or delete it to drop its spans",
    )
}

/// The disk check `disk`, which warns too when `space`, the free and the
/// total bytes of the data volume, is below the span floor: the server
/// refuses spans then, and errors and logs go on.
pub(super) fn span_floor(mut disk: Check, space: Option<(u64, u64)>) -> Check {
    let Some((free, total)) = space.filter(|&(free, total)| free < floor::floor(total)) else {
        return disk;
    };
    disk.status = worse(disk.status, Status::Warn);
    let note = format!(
        ", below the span floor of {} of this volume, so spans are refused until {} is free",
        size(floor::floor(total)),
        size(floor::back(total)),
    );
    disk.detail.push_str(&note);
    let fix = format!(
        "free {} on the data volume or add disk to take spans again; errors and logs go on",
        size(floor::back(total).saturating_sub(free)),
    );
    disk.fix = Some(match disk.fix.take() {
        Some(other) => format!("{other}; {fix}"),
        None => fix,
    });
    disk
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
