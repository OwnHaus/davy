//! Sentry `trace_metric` items, taken only behind `--unstable-metrics`
//! ("Metrics" in docs/design.md). Without the flag they are dropped, and
//! [`super::RATE`] tells the SDK to stop sending them for a day. What is
//! refused is counted by reason under the `trace_metric` category. OTLP's
//! `/v1/metrics` is served only with the flag, in [`otlp`].

use super::{App, Failure, MAX_ITEM, Parsed, body::Held};
use crate::{
    envelope::{Disposition, Envelope, Item, disposition},
    heap,
    metrics::{
        Point,
        sentry::{self, Parsed as Points},
    },
    time,
    usage::Counter,
};
use axum::http::StatusCode;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// The rate limits of a server with metrics on: `trace_metric` is taken.
pub(super) const RATE: &str = "86400:replay;profile;profile_chunk:organization";

const CATEGORY: &str = "trace_metric";
const INVALID: &str = "davy_invalid";
const UNSUPPORTED: &str = "davy_unsupported";
const OUT_OF_WINDOW: &str = crate::items::session::OUT_OF_WINDOW;
const TOO_LARGE: &str = "davy_too_large";
const BUSY: &str = "davy_busy";
/// A point's slot in a growing batch, priced as [`heap::VALUE`] is,
/// without its name and attributes. Paid for each object of an item.
const POINT: usize = 3 * size_of::<Point>();

mod otlp;
pub(super) use otlp::otlp_ingest;

/// Davy's clock as metrics read it, unix nanoseconds.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Where the points of `trace_metric` items and of `/v1/metrics` go. The
/// metric writer, step 4 of the plan in "Metrics", is not built yet, so
/// this counts the points and drops them. It holds the state OTLP's
/// cumulative streams are turned into increments with.
#[derive(Clone)]
pub struct Metrics {
    taken: Arc<AtomicU64>,
    otlp: Arc<otlp::State>,
    /// The points taken, for the tests to read.
    #[cfg(test)]
    kept: Arc<std::sync::Mutex<Vec<Point>>>,
}

impl Metrics {
    /// Metrics whose hashes are keyed at random, read on Davy's clock.
    pub fn new() -> Result<Self, getrandom::Error> {
        let mut keys = [[0; 32]; 3];
        for key in &mut keys {
            getrandom::fill(key)?;
        }
        Ok(Self::with(keys, Arc::new(time::now_ns)))
    }

    /// Metrics with the keys of the bounds hash, the stream hash and the
    /// key map, read on `clock`.
    pub fn with(keys: [[u8; 32]; 3], clock: Clock) -> Self {
        Self {
            taken: Arc::default(),
            otlp: Arc::new(otlp::State::new(keys, clock)),
            #[cfg(test)]
            kept: Arc::default(),
        }
    }

    fn take(&self, points: &[Point]) {
        self.taken.fetch_add(points.len() as u64, Ordering::Relaxed);
        #[cfg(test)]
        self.kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(points);
    }

    /// The points taken so far, in order.
    #[cfg(test)]
    pub fn kept(&self) -> Vec<Point> {
        self.kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The points taken so far.
    pub fn taken(&self) -> u64 {
        self.taken.load(Ordering::Relaxed)
    }
}

/// What `--unstable-metrics` reads of one Sentry request. None with the
/// flag off and on `/store/`, which carries no `trace_metric` item.
pub(super) struct Reader {
    usage: Counter,
    project: i64,
}

impl Reader {
    pub(super) fn new(app: &App, project: i64, legacy: bool) -> Option<Self> {
        (app.metrics.is_some() && !legacy).then(|| Self {
            usage: app.usage.clone(),
            project,
        })
    }

    /// The points of the envelope `body` once the rest of it was read as
    /// `rest`. An envelope refused whole counts its metrics refused.
    pub(super) fn read(
        &self,
        body: &[u8],
        held: &mut Held,
        rest: Result<Parsed, Failure>,
    ) -> Result<Parsed, Failure> {
        let mut parsed =
            rest.inspect_err(|f| refuse_envelope(&self.usage, self.project, body, f))?;
        parsed.metrics = parse(body, self.project, held, &self.usage);
        Ok(parsed)
    }
}

/// Hands the points a request carried to `app`, once the rest of it is
/// queued, so a request that answers an error has taken none.
pub(super) fn accept(app: &App, points: &[Point]) {
    if let Some(metrics) = &app.metrics {
        metrics.take(points);
    }
}

/// The points of the `trace_metric` items of the envelope `body`. Each
/// item's parsed tree and points are paid from `held`. An item past
/// [`MAX_ITEM`] or one request's memory is refused as `davy_too_large`,
/// one that finds the budget spent by others as `davy_busy`, one that
/// does not parse or breaks the item rules as `davy_invalid`, and so is
/// each bad metric of a good item.
fn parse(body: &[u8], project: i64, held: &mut Held, usage: &Counter) -> Vec<Point> {
    let Ok(envelope) = Envelope::parse(body) else {
        return Vec::new();
    };
    let mut points = Vec::new();
    for item in envelope.items.iter().filter(|i| is_metrics(i)) {
        match item_points(item, project, held) {
            Ok(parsed) => {
                refuse(usage, project, INVALID, parsed.invalid);
                points.extend(parsed.points);
            }
            Err(reason) => refuse(usage, project, reason, unparsed(item)),
        }
    }
    points
}

/// The points of one item, or the reason it is refused whole. The content
/// type is checked before anything is paid.
fn item_points(item: &Item<'_>, project: i64, held: &mut Held) -> Result<Points, &'static str> {
    if item.payload.len() > MAX_ITEM {
        return Err(TOO_LARGE);
    }
    if sentry::content_type(item).is_err() {
        return Err(INVALID);
    }
    // The tree of the item and a point for each object, and as much again
    // for what the points copy out of it.
    let Ok(cost) = heap::json(item.payload, POINT) else {
        return Err(INVALID);
    };
    held.take(2 * cost).map_err(|f| match f.0 {
        StatusCode::TOO_MANY_REQUESTS => BUSY,
        _ => TOO_LARGE,
    })?;
    sentry::parse(item, project).or(Err(INVALID))
}

/// Counts the metrics of an envelope refused whole with `failure`, which
/// were not parsed.
fn refuse_envelope(usage: &Counter, project: i64, body: &[u8], failure: &Failure) {
    let reason = match failure.0 {
        StatusCode::BAD_REQUEST => INVALID,
        StatusCode::PAYLOAD_TOO_LARGE => TOO_LARGE,
        _ => return,
    };
    let Ok(envelope) = Envelope::parse(body) else {
        return;
    };
    let n = envelope
        .items
        .iter()
        .filter(|i| is_metrics(i))
        .map(unparsed)
        .sum();
    refuse(usage, project, reason, n);
}

fn is_metrics(item: &Item<'_>) -> bool {
    disposition(&item.kind) == Disposition::StoreMetrics
}

/// The metrics of an item refused unparsed: the length of its `items`, or
/// 1 for an item that has none. Read only once it is refused.
fn unparsed(item: &Item<'_>) -> u64 {
    crate::logs::sentry::count(item.payload).max(1)
}

fn refuse(usage: &Counter, project: i64, reason: &'static str, n: u64) {
    usage
        .gate()
        .refuse(project, reason, CATEGORY, n, time::now_ns());
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;
