//! The doctor check `maintenance` ("Doctor" of "More kinds of uptime
//! checks" in `docs/design.md`): a warning for each window active now,
//! with the incidents it holds, as alerts wait for it, and for each row
//! that cannot be read, as it holds no alert. Ok with the number of
//! windows and the next span otherwise. A window of listed monitors with
//! none left holds nothing, so the list shows it with no run.

use super::{Check, Status, not_ok, ok};
use crate::event::Timestamp;
use crate::monitor::maintenance::named;
use crate::monitor::maintenance::{MAX_WINDOWS, span_text};
use crate::monitor::maintenance_list::{self, Listed};
use crate::monitor::maintenance_store;
use crate::time::rfc3339_ms;
use std::path::Path;

const NAME: &str = "maintenance";

/// The check of the data directory `data`, which `d` names for a shell,
/// at `now`.
pub(super) fn maintenance(data: &Path, d: &str, now: Timestamp) -> Check {
    if !data.join(crate::store::DB_FILE).exists() {
        return check(&[], 0, d);
    }
    match crate::query::open_snapshot(data).and_then(|mut c| {
        let tx = c.transaction()?;
        Ok((
            maintenance_list::list(&tx, now)?,
            maintenance_store::counted(&tx, now)?,
        ))
    }) {
        Ok((listed, counted)) => check(&listed, counted, d),
        Err(e) => not_ok(
            NAME,
            Status::Warn,
            format!("the maintenance windows were not read: {e:#}"),
            format!("make {d} readable by the user doctor runs as"),
        ),
    }
}

/// The check of the windows `listed`, `counted` of which count against
/// the limit.
fn check(listed: &[Listed], counted: i64, d: &str) -> Check {
    let mut warnings = Vec::new();
    let mut fixes = Vec::new();
    for l in listed {
        let Some(s) = &l.shown else {
            warnings.push(format!(
                "window {} cannot be read, so it holds no alert",
                l.id
            ));
            fixes.push(command("remove", l.id, d));
            continue;
        };
        let Some((_, until)) = s.active else {
            continue;
        };
        let holds = match &s.holds[..] {
            [] => "holds no incident".to_owned(),
            [one] => format!("holds incident {one}"),
            many => format!("holds incidents {}", named(many)),
        };
        warnings.push(format!(
            "window {} ({}) is active until {} and {holds}",
            l.id,
            s.scope(),
            rfc3339_ms(until)
        ));
        fixes.push(command("end", l.id, d));
    }
    if !warnings.is_empty() {
        return not_ok(NAME, Status::Warn, warnings.join("; "), fixes.join("; "));
    }
    if counted == 0 {
        return ok(NAME, "no window");
    }
    let next = listed
        .iter()
        .filter_map(|l| l.shown.as_ref().map(|s| (l.id, s)))
        .filter_map(|(id, s)| s.next.map(|span| (span, id, s)))
        .min_by_key(|(span, id, _)| (*span, *id));
    let windows = format!("{counted} of {MAX_WINDOWS} windows");
    match next {
        Some((span, id, s)) => ok(
            NAME,
            format!(
                "{windows}; the next is window {id} ({}), {}",
                s.scope(),
                span_text(span)
            ),
        ),
        None => ok(NAME, format!("{windows}; none has a run ahead")),
    }
}

/// The fix that ends or removes window `id`.
fn command(verb: &str, id: i64, d: &str) -> String {
    let when = match verb {
        "end" => "to send what it holds now",
        _ => "to delete it",
    };
    format!("{when}, davy maintenance {verb} {id} --data {d} --unstable-uptime")
}

#[cfg(test)]
#[path = "doctor_maintenance_tests.rs"]
mod tests;
