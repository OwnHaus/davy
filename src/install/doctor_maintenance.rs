//! The doctor check `maintenance` ("Doctor" of "More kinds of uptime
//! checks" in `docs/design.md`): a warning for each window active now,
//! with the incidents it holds, as alerts wait for it, and for each row
//! that cannot be read, as it holds no alert, and for each announced
//! window whose published notice shows another span or names other
//! components than it covers, as readers are told of the wrong ones. Ok
//! with the number of windows and the next span otherwise. A window of listed monitors with
//! none left holds nothing, so the list shows it with no run.

use super::{Check, Status, not_ok, ok};
use crate::event::Timestamp;
use crate::monitor::maintenance::named;
use crate::monitor::maintenance::{MAX_WINDOWS, span_text};
use crate::monitor::maintenance_list::{self, Listed, Shown};
use crate::monitor::maintenance_store;
use crate::time::rfc3339_ms;
use std::path::Path;

const NAME: &str = "maintenance";

/// The check of the data directory `data`, which `d` names for a shell,
/// at `now`.
pub(super) fn maintenance(data: &Path, d: &str, now: Timestamp) -> Check {
    if !data.join(crate::store::DB_FILE).exists() {
        return check(&[], 0, d, now);
    }
    match crate::query::open_snapshot(data).and_then(|mut c| {
        let tx = c.transaction()?;
        Ok((
            maintenance_list::list(&tx, now)?,
            maintenance_store::counted(&tx, now)?,
        ))
    }) {
        Ok((listed, counted)) => check(&listed, counted, d, now),
        Err(e) => not_ok(
            NAME,
            Status::Warn,
            format!("the maintenance windows were not read: {e:#}"),
            format!("make {d} readable by the user doctor runs as"),
        ),
    }
}

/// The check of the windows `listed` at `now`, `counted` of which count
/// against the limit.
fn check(listed: &[Listed], counted: i64, d: &str, now: Timestamp) -> Check {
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
        for (warning, fix) in [apart(l.id, s, d, now), components(l.id, s, d, now)]
            .into_iter()
            .flatten()
        {
            warnings.push(warning);
            fixes.push(fix);
        }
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

/// The warning and its fix for window `id`, shown as `s` at `now`, when
/// it is announced and its published notice shows another span: one
/// moved through `davy status`, or whose update a person declined. An
/// ended window warns only while its notice still shows it ahead or
/// running. A window ahead of a notice that reads completed can only end
/// or go, as `edit` updates no such notice. A window that covers no
/// monitor holds nothing, so it is not checked.
fn apart(id: i64, s: &Shown, d: &str, now: Timestamp) -> Option<(String, String)> {
    let n = s.notice.as_ref().filter(|n| n.published && s.covers())?;
    let (shows, (from, until)) = (s.apart()?, s.span()?);
    let runs = format!(
        "window {id} ({}) runs {}",
        s.scope(),
        span_text((from, until))
    );
    if s.next.is_some() && shows.1 <= now {
        let (verb, as_it) = match s.active {
            Some(_) => ("end", "to end the window as its notice says"),
            None => ("remove", "to remove the window as its notice says"),
        };
        return Some((
            format!(
                "{runs}, but its notice {} reads completed since {}",
                n.id,
                rfc3339_ms(shows.1)
            ),
            format!("{as_it}, davy maintenance {verb} {id} --data {d} --unstable-uptime"),
        ));
    }
    let notice = format!("its notice {} shows {}", n.id, span_text(shows));
    if s.next.is_none() {
        return (shows.1 > now).then(|| {
            (
                format!(
                    "window {id} ({}) ended at {}, but {notice}",
                    s.scope(),
                    rfc3339_ms(until)
                ),
                format!(
                    "to tell readers it is over, davy status update {} --state completed \
                     --message \"This maintenance is complete.\" --data {d}",
                    n.id
                ),
            )
        });
    }
    let warning = format!("{runs}, but {notice}");
    let mut fix = format!(
        "to publish the window's span on its notice, \
         davy maintenance edit {id} --until {} --data {d} --unstable-uptime",
        rfc3339_ms(until)
    );
    if s.active.is_some() {
        fix = format!(
            "{fix}, or to end the window as its notice says, davy maintenance end {id} \
             --data {d} --unstable-uptime"
        );
    }
    Some((warning, fix))
}

/// The warning and its fix for window `id`, shown as `s` at `now`, when
/// it is announced, has a run ahead, and its published notice, not over
/// yet, names other components of its page than the window covers: a
/// monitor moved, or a component added or removed since the window was
/// announced.
fn components(id: i64, s: &Shown, d: &str, now: Timestamp) -> Option<(String, String)> {
    let n = s
        .notice
        .as_ref()
        .filter(|n| n.published && s.covers() && s.next.is_some() && n.span.1 > now)?;
    if n.components == n.covered {
        return None;
    }
    let warning = format!(
        "window {id} ({}) covers {} of its notice's page, but its notice {} names {}",
        s.scope(),
        listed(&n.covered),
        n.id,
        listed(&n.components)
    );
    let fix = if n.covered.is_empty() {
        format!(
            "to end its notice, davy status update {} --state completed \
             --message \"This maintenance is complete.\" --data {d}",
            n.id
        )
    } else {
        let state = if n.span.0 <= now {
            "in_progress"
        } else {
            "scheduled"
        };
        let named: Vec<String> = n
            .covered
            .iter()
            .map(|c| format!("--component {c}"))
            .collect();
        format!(
            "to name them on its notice, davy status update {} --state {state} {} \
             --message \"The affected components changed.\" --data {d}",
            n.id,
            named.join(" ")
        )
    };
    Some((warning, fix))
}

/// `no component`, `component 1` or `components 1, 2`.
fn listed(ids: &[i64]) -> String {
    match ids {
        [] => "no component".to_owned(),
        [one] => format!("component {one}"),
        many => format!("components {}", named(many)),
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
