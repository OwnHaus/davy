//! Whether a store honours conditional PUTs and sends `ETag`s, which the
//! marker that keeps two servers off one prefix rests on. See "Failures" under "Object
//! storage" in docs/design.md.

use super::{
    Client,
    client::{Only, REQUEST_CAP},
};
use anyhow::Result;
use std::{fmt, time::Instant};

/// An `ETag` no object has: S3's are quoted hex digits.
const OTHER_ETAG: &str = "\"davy-no-such-etag\"";

/// A store that writes a conditional PUT it should refuse, does not take
/// the condition at all, or sends no `ETag` to put in one. Two servers on its prefix could then both
/// write the same keys and lose each other's logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ignored(String);

impl fmt::Display for Ignored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: the marker that keeps two servers off one prefix needs conditional PUTs, so Davy uploads, deletes and takes over nothing there; use a store that sends ETags and honours If-Match and If-None-Match on a PUT",
            self.0
        )
    }
}

impl std::error::Error for Ignored {}

/// Writes a probe as `key`, then PUTs it again with `If-None-Match: *`
/// and with an `If-Match` of another `ETag`. The store must refuse both
/// and keep the probe as it was. The probe is deleted whatever happened.
/// Fails with [`Ignored`] when the store wrote either PUT, did not take
/// its header (400 or 501), or sent an `ETag` neither for the probe's
/// write nor for its read back, and with the store's error when it failed.
/// A delete the store refuses fails nothing: the verdict stands, and a
/// key that cannot delete is the doctor's to report, not a reason to stop
/// uploads.
pub fn check(client: &Client, key: &str) -> Result<()> {
    let first = b"davy: a probe of conditional PUTs".to_vec();
    let written = client.put(key, first.clone(), Only::Always, deadline());
    let tested = written
        .map_err(anyhow::Error::from)
        .and_then(|etag| conditions(client, key, &first, &etag.unwrap_or_default()));
    let _left = client.delete(key, deadline());
    tested
}

/// The two conditional PUTs over the probe `key`, which holds `first`
/// written with the `ETag` `etag`.
fn conditions(client: &Client, key: &str, first: &[u8], etag: &str) -> Result<()> {
    let store = client.config().store();
    let cases = [
        (Only::New, "If-None-Match: *"),
        (
            Only::Matching(OTHER_ETAG.into()),
            "If-Match of another ETag",
        ),
    ];
    for (only, header) in cases {
        let over = b"davy: written over the probe".to_vec();
        match client.put(key, over, only, deadline()) {
            Ok(None) => {}
            Ok(Some(_)) => {
                let what = format!("{store} wrote a PUT with {header} that it had to refuse");
                return Err(Ignored(what).into());
            }
            Err(e) if matches!(e.status(), Some(400 | 501)) => {
                let what = format!("{store} does not take a PUT with {header}: {e}");
                return Err(Ignored(what).into());
            }
            Err(e) => return Err(e.into()),
        }
    }
    let Some(back) = client.get(key, deadline())?.filter(|o| o.bytes == first) else {
        let what = format!("{store} refused a conditional PUT and wrote it all the same");
        return Err(Ignored(what).into());
    };
    if etag.is_empty() && back.etag.is_empty() {
        let what = format!("{store} sent no ETag for a PUT or for a GET of what it wrote");
        return Err(Ignored(what).into());
    }
    Ok(())
}

fn deadline() -> Instant {
    Instant::now() + REQUEST_CAP
}

#[cfg(test)]
#[path = "precondition_tests.rs"]
mod tests;
