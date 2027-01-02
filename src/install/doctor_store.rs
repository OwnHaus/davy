//! The doctor check `cold store`, there only when the data directory has a
//! store: that its key can write, read, list and delete under the prefix,
//! that the store honours conditional PUTs, who holds its marker, and what
//! waits on the disk for the uploader. `trace cold store` checks the same
//! of the trace root's store.

use super::{Check, Status, not_ok, ok};
use crate::logs::store::cold::{
    Kind,
    probe::{self, Holder, STALE, Waiting},
};
use std::{path::Path, time::Duration};

const NAME: &str = "cold store";
/// The check of the trace root's store.
const SPANS: &str = "trace cold store";
/// The checks of the metric roots' stores, of hour and of minute files.
const METRIC_HOURS: &str = "metric cold store";
const METRIC_MINUTES: &str = "metric minute cold store";
/// A file that waited longer than this for its upload warns.
const LATE: Duration = Duration::from_hours(24);
/// The fix when the store ignores conditional PUTs or sends no `ETag`.
const CONDITIONS: &str = "use a store that sends ETags and honours If-Match and If-None-Match on a PUT, as AWS S3 and Cloudflare R2 do; older MinIO releases may not. Until then the server uploads and deletes nothing there, and its cold files stay on the disk";
/// The fix when the store refused a request's signature or its time.
const SKEWED: &str = "check this machine's clock, which `timedatectl` shows synced or not: a store refuses a request signed more than 15 min off its own clock; a refused signature can also mean a wrong secret or region";

/// The checks for the data directory `data`, which `d` names for a
/// shell: of the log root's store, the trace root's and the metric
/// roots'. A root that keeps its cold files on the disk only has none.
pub(super) fn store(data: &Path, d: &str) -> Vec<Check> {
    let metrics = crate::metrics::writer::dir(data);
    [
        (crate::logs::dir(data), Kind::Logs, NAME),
        (crate::traces::store::dir(data), Kind::Spans, SPANS),
        (metrics.clone(), Kind::MetricHours, METRIC_HOURS),
        (
            crate::metrics::cold::minutes_root(&metrics),
            Kind::MetricMinutes,
            METRIC_MINUTES,
        ),
    ]
    .into_iter()
    .filter_map(|(root, kind, check)| store_of(&root, kind, check, d))
    .collect()
}

/// The check `check` of the store of `root`, whose files are of `kind`.
fn store_of(root: &Path, kind: Kind, check: &'static str, d: &str) -> Option<Check> {
    let remote = match probe::store(root, kind) {
        Ok(None) => return None,
        Ok(Some(remote)) => remote,
        Err(e) => {
            return Some(not_ok(
                check,
                Status::Fail,
                format!("{e:#}"),
                format!(
                    "put ACCESS_KEY_ID:SECRET in {d}/{}, readable by the user Davy runs as only",
                    crate::cold_store::KEY_FILE
                ),
            ));
        }
    };
    let name = remote.client.config().store();
    let holder = match probe::probe(root, &remote) {
        Ok(holder) => holder,
        Err(e) => {
            let detail = format!("{name}: {e:#}");
            let fix = if e.downcast_ref::<probe::Ignored>().is_some() {
                CONDITIONS
            } else if detail.contains("RequestTimeTooSkewed")
                || detail.contains("SignatureDoesNotMatch")
            {
                SKEWED
            } else {
                "give the key permission to read, write, list and delete in the bucket, and check the endpoint and region the server starts with"
            };
            return Some(not_ok(check, Status::Fail, detail, fix));
        }
    };
    let waiting = probe::waiting(root, kind, std::time::SystemTime::now());
    Some(judge(
        check,
        &name,
        &holder,
        waiting.as_ref().map_err(|e| format!("{e:#}")),
    ))
}

/// Whether a marker renewed `age` ago may be taken over by another server.
fn stale(age: jiff::SignedDuration) -> bool {
    Duration::try_from(age).is_ok_and(|a| a >= STALE)
}

/// When the marker was last renewed, said for a person.
fn when(age: Option<jiff::SignedDuration>) -> String {
    age.map_or_else(
        || "at a time the store does not say".to_owned(),
        |a| format!("{} s ago", a.as_secs()),
    )
}

/// The check `check` from what the store `name` and the disk said.
fn judge(
    check: &'static str,
    name: &str,
    holder: &Holder,
    waiting: Result<&Waiting, String>,
) -> Check {
    let held = match holder {
        Holder::Other(id) => {
            return not_ok(
                check,
                Status::Fail,
                format!(
                    "{name} holds the cold files of another Davy, store {id}: this server writes and deletes nothing there"
                ),
                "give each Davy a bucket or a prefix of its own",
            );
        }
        Holder::There(age) if age.is_none_or(|a| !stale(a)) => {
            let when = when(*age);
            return not_ok(
                check,
                Status::Warn,
                format!(
                    "{name}: another server of this store renewed its marker {when}, so this one uploads and deletes nothing"
                ),
                "stop the other server on this store; this one takes over 15 min after it last renewed",
            );
        }
        Holder::Nobody => "no marker yet".to_owned(),
        Holder::Released => "the server that held the marker let it go as it stopped".to_owned(),
        // The holder id names this data directory, and a copy of it made
        // file by file too; doctor cannot tell whether that server runs.
        Holder::Here(Some(age)) if stale(*age) => format!(
            "a server of this data directory or of a copy of it last renewed the marker {} s ago, so the next server to upload takes it over",
            age.as_secs()
        ),
        Holder::Here(age) => format!(
            "a server of this data directory or of a copy of it renewed the marker {}",
            when(*age)
        ),
        Holder::There(_) => "this server takes the marker over at its next upload".to_owned(),
    };
    let w = match waiting {
        Err(e) => {
            return not_ok(
                check,
                Status::Warn,
                format!("{name}: {held}, the files waiting not counted: {e}"),
                "make the data directory readable by the user doctor runs as",
            );
        }
        Ok(w) => w,
    };
    let detail = format!(
        "{name}: the key writes, reads, lists and deletes, {held}, {} {} for upload, {} for delete",
        w.files,
        if w.files == 1 {
            "file waits"
        } else {
            "files wait"
        },
        w.deletes,
    );
    match w.oldest {
        Some(oldest) if oldest > LATE => not_ok(
            check,
            Status::Warn,
            format!("{detail}, the oldest for {} h", oldest.as_secs() / 3600),
            "the server's warnings under \"cold store\" in Davy's own project say why its uploads fail",
        ),
        _ => ok(check, detail),
    }
}

#[cfg(test)]
#[path = "doctor_store_tests.rs"]
mod tests;
