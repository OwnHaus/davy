//! Sentry `trace_metric` items, taken only behind `--unstable-metrics`
//! ("Metrics" in docs/design.md). Without the flag they are dropped, and
//! [`super::RATE`] tells the SDK to stop sending them for a day. What is
//! refused is counted by reason under the `trace_metric` category. OTLP's
//! `/v1/metrics` is served only with the flag, in [`otlp`].

use super::{
    App, Failure, MAX_ITEM, Parsed,
    body::{Budget, Held},
};
#[cfg(test)]
use crate::queue::Inbox;
use crate::{
    drops::{Live, MetricJudge},
    envelope::{Disposition, Envelope, Item, disposition},
    heap,
    metrics::{
        Point,
        cap::{Book, Capped, Day},
        cumulative::{AHEAD, Batch},
        minutes::Refusals,
        otlp::BEHIND,
        sentry::{self, Parsed as Points},
        writer::{MetricQueue, MetricQueueError},
    },
    quota::Limits,
    scrub::Policy,
    usage::{Counter, Signal},
};
use axum::http::StatusCode;
use flow::Judged;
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
const LOW_DISK: &str = "davy_low_disk";
/// Points of a new metric, a name with its kind and unit, past the
/// metrics a project may start in a day. See "The cap" in docs/design.md.
const SERIES_CAP: &str = "davy_series_cap";
/// A point's slot in a growing batch, priced as [`heap::VALUE`] is,
/// without its name and attributes. Paid for each object of an item.
const POINT: usize = 3 * size_of::<Point>();

mod flow;
mod otlp;
pub(super) use otlp::otlp_ingest;
pub(crate) mod start;
pub use start::Stop;

pub use crate::metrics::writer::Clock;

/// The test side of the metric queue, when no writer reads it, and the
/// points it gave so far.
#[cfg(test)]
type Kept = (Option<Inbox<Batch>>, Vec<Point>);

/// Where the points of `trace_metric` items and of `/v1/metrics` go: the
/// metric writer's queue, with the memory OTLP requests may take, the
/// refused requests the writer marks, and the state OTLP's cumulative
/// streams are turned into increments with.
#[derive(Clone)]
pub struct Metrics {
    queue: MetricQueue,
    refusals: Refusals,
    budget: Budget,
    taken: Arc<AtomicU64>,
    otlp: Arc<otlp::State>,
    /// The series book the cap is kept in.
    book: Arc<Book>,
    /// The metric drop rules, read from the set the log writer reloads.
    drops: Arc<MetricJudge>,
    /// The test side of the queue, and the points it gave so far.
    #[cfg(test)]
    kept: Arc<std::sync::Mutex<Kept>>,
}

impl Metrics {
    /// Metrics with the keys of the bounds hash, the stream hash and the
    /// key map, read on `clock`, whose queue no writer reads: the tests
    /// read it with [`Metrics::kept`].
    #[cfg(test)]
    pub fn with(keys: [[u8; 32]; 3], clock: Clock) -> Self {
        use crate::{
            http::body,
            metrics::{cumulative::Streams, writer},
        };
        let (queue, inbox) = MetricQueue::bounded(
            writer::QUEUE_POINTS,
            writer::QUEUE_BYTES,
            writer::Floor::default(),
        );
        Self {
            queue,
            refusals: Refusals::default(),
            budget: Budget::new(body::METRIC_MEMORY),
            taken: Arc::default(),
            otlp: Arc::new(otlp::State::new(keys, Streams::default(), clock)),
            book: Arc::new(Book::new(crate::metrics::HashKey::new(
                keys[2].map(|b| b ^ 0x5c),
            ))),
            drops: Arc::new(MetricJudge::new(Live::default())),
            kept: Arc::new(std::sync::Mutex::new((Some(inbox), Vec::new()))),
        }
    }

    /// These metrics with the drop rules of `live`, the set the log
    /// writer's judge reads, so a reload reaches both.
    #[must_use]
    pub fn with_drops(self, live: Live) -> Self {
        Self {
            drops: Arc::new(MetricJudge::new(live)),
            ..self
        }
    }

    /// Queues `batch` for the writer.
    fn take(&self, batch: Batch) -> Result<(), MetricQueueError> {
        let n = batch.points.len() as u64;
        self.queue.push(batch)?;
        self.taken.fetch_add(n, Ordering::Relaxed);
        Ok(())
    }

    /// Applies the series cap of `project` on the day of `now` to
    /// `batch` and queues what it keeps; a batch the cap leaves empty is
    /// not queued. The book keeps its changes and counts, the warning of
    /// a first fold goes to Davy's own log, and the points of a new
    /// metric past the metric cap are counted refused, only once the
    /// queue took the batch. A refusal of the queue comes back with the
    /// points the batch had before the cap: none of them was taken.
    fn cap_and_take(
        &self,
        usage: &Counter,
        project: i64,
        mut batch: Batch,
        now: i64,
    ) -> Result<Capped, (MetricQueueError, u64)> {
        let n = batch.points.len() as u64;
        let day = crate::time::day_of(now);
        let staged = (self.book).stage(day, project, &mut batch.points, &mut batch.noisy);
        if !batch.points.is_empty() {
            self.take(batch).map_err(|e| (e, n))?;
        }
        let capped = staged.commit();
        for warning in self.book.warnings() {
            crate::self_report::warn("metrics", warning);
        }
        refuse(usage, project, now, SERIES_CAP, capped.refused);
        Ok(capped)
    }

    /// The series book: the usage flush writes its days, the caps task
    /// sets its caps.
    pub fn book(&self) -> Arc<Book> {
        Arc::clone(&self.book)
    }

    /// The points taken so far, in order.
    #[cfg(test)]
    pub fn kept(&self) -> Vec<Point> {
        let mut kept = self
            .kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (inbox, points) = &mut *kept;
        while let Some(batch) = inbox.as_ref().and_then(Inbox::try_recv) {
            points.extend(batch.points);
        }
        points.clone()
    }

    /// The metric floor, for the tests to lower.
    #[cfg(test)]
    pub fn floor(&self) -> &crate::metrics::writer::Floor {
        self.queue.floor()
    }

    /// The metric body budget, for the tests to spend.
    #[cfg(test)]
    pub fn budget(&self) -> &Budget {
        &self.budget
    }

    /// The requests refused so far, for the tests to read.
    #[cfg(test)]
    pub fn refusals(&self) -> &Refusals {
        &self.refusals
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
    refusals: Refusals,
    clock: Clock,
}

impl Reader {
    pub(super) fn new(app: &App, project: i64, legacy: bool) -> Option<Self> {
        let metrics = app.metrics.as_ref().filter(|_| !legacy)?;
        Some(Self {
            usage: app.usage.clone(),
            project,
            refusals: metrics.refusals.clone(),
            clock: Arc::clone(metrics.otlp.clock()),
        })
    }

    /// The points of the envelope `body` once the rest of it was read as
    /// `rest`, their attributes scrubbed with `policy`. An envelope
    /// refused whole counts its metrics refused, and one whose project
    /// `limits` refuses metrics, past its quota or spike rate, skips them
    /// unparsed.
    pub(super) fn read(
        &self,
        body: &[u8],
        held: &mut Held,
        rest: Result<Parsed, Failure>,
        (limits, policy): (&Limits, &Policy),
    ) -> Result<Parsed, Failure> {
        let now = (self.clock)();
        let mut parsed = rest.inspect_err(|f| self.refuse_envelope(now, body, f))?;
        if limits.refuses(Signal::Metrics) {
            parsed.skipped[2] = self.skip(body, limits.reason(Signal::Metrics), now);
            return Ok(parsed);
        }
        let by = (self.project, &self.refusals, policy);
        let read = parse(body, by, held, &self.usage, now);
        (parsed.metrics, parsed.metrics_marked, parsed.metrics_bytes) = read;
        Ok(parsed)
    }

    /// Counts the metrics of `body` refused unparsed with `reason`, past
    /// the project's quota or spike rate, and marks the request refused
    /// in its minute when it had any. How many.
    fn skip(&self, body: &[u8], reason: &'static str, now: i64) -> u64 {
        let Ok(envelope) = Envelope::parse(body) else {
            return 0;
        };
        let n = envelope
            .items
            .iter()
            .filter(|i| is_metrics(i))
            .map(unparsed)
            .sum();
        if n > 0 {
            refuse(&self.usage, self.project, now, reason, n);
            self.refusals.count(self.project, now);
        }
        n
    }

    /// Counts the metrics of an envelope refused whole with `failure`,
    /// which were not parsed.
    fn refuse_envelope(&self, now: i64, body: &[u8], failure: &Failure) {
        let Ok(envelope) = Envelope::parse(body) else {
            return;
        };
        let n = envelope
            .items
            .iter()
            .filter(|i| is_metrics(i))
            .map(unparsed)
            .sum();
        self.refused(now, failure.0, n, false);
    }

    /// Counts `n` metrics of a request answered `status` refused at `now`:
    /// `davy_invalid` for a `400`, `davy_too_large` for a `413`, and
    /// `davy_busy` for a `429` or a `5xx`, which also marks the request
    /// refused in its minute unless `marked` says it already is, so a
    /// request is marked once.
    fn refused(&self, now: i64, status: StatusCode, n: u64, marked: bool) {
        let reason = match status {
            StatusCode::BAD_REQUEST => INVALID,
            StatusCode::PAYLOAD_TOO_LARGE => TOO_LARGE,
            status if busy(status) => BUSY,
            _ => return,
        };
        refuse(&self.usage, self.project, now, reason, n);
        if reason == BUSY && n > 0 && !marked {
            self.refusals.count(self.project, now);
        }
    }
}

/// Whether a request answered `status` was refused for want of room or
/// of a running writer, the server's, not for a fault of its own.
fn busy(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Hands the points a request carried to `app`, once the rest of it is
/// queued, so a request that answers an error has taken none. `bytes` is
/// the raw bytes the points were sent in. Points out of the window are
/// refused as `davy_out_of_window`; live metric drop rules drop the rest
/// before the cap, and shadow ones count them; points the metric queue
/// refuses are counted refused with its reason, and the request is
/// marked refused in the minute it came, unless it is larger than the
/// queue, a fault of its own, or `marked` says reading it marked it
/// already, so a request is marked once. Its answer stays the
/// envelope's, with the rate limit entry of a queue's refusal in the
/// [`Backoff`] it gives.
pub(super) fn accept(
    app: &App,
    project: i64,
    (points, bytes): (Vec<Point>, u64),
    marked: bool,
) -> Option<Backoff> {
    let metrics = app.metrics.as_ref()?;
    if points.is_empty() {
        return None;
    }
    let now = (metrics.otlp.clock())();
    let sent = points.len() as u64;
    let (points, late): (Vec<_>, Vec<_>) = points
        .into_iter()
        .partition(|p| p.at >= now.saturating_sub(BEHIND) && p.at <= now.saturating_add(AHEAD));
    refuse(&app.usage, project, now, OUT_OF_WINDOW, late.len() as u64);
    if points.is_empty() {
        return None;
    }
    let rules = metrics.drops.rules(project);
    let day = crate::time::day_of(now);
    let mut judged = Judged::new(rules.as_ref(), (project, day), flow::share(bytes, 1, sent));
    let in_window = points.len() as u64;
    let mut batch = Batch {
        points,
        noisy: Vec::new(),
    };
    judged.judge(&mut batch);
    match metrics.cap_and_take(&app.usage, project, batch, now) {
        Ok(capped) => {
            let points = in_window.saturating_sub(capped.refused);
            let flow = Day {
                points,
                bytes: flow::share(bytes, points, sent),
                filtered: judged.dropped,
                ..Day::default()
            };
            flow::settle(metrics, &app.usage, project, judged, flow);
            None
        }
        Err((e, n)) => {
            refuse(
                &app.usage,
                project,
                now,
                queue_reason(&e),
                n + judged.dropped,
            );
            if matches!(e, MetricQueueError::TooLarge) {
                return None;
            }
            if !marked {
                metrics.refusals.count(project, now);
            }
            Some(Backoff::of(&e))
        }
    }
}

/// How long, in seconds, a sender is told to hold back metrics that
/// found the disk below the metric floor.
const DOWN_WAIT: u64 = 60;

/// The rate limit entry of `trace_metric` items the server refused, for
/// want of room or of disk, in the answer of an envelope that was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Backoff {
    secs: u64,
    reason: &'static str,
}

impl Backoff {
    /// The entry of a busy request, whose items found the body budget or
    /// the metric queue full.
    pub(super) const BUSY: Self = Self {
        secs: 1,
        reason: BUSY,
    };

    fn of(e: &MetricQueueError) -> Self {
        match e {
            MetricQueueError::LowDisk => Self {
                secs: DOWN_WAIT,
                reason: LOW_DISK,
            },
            _ => Self::BUSY,
        }
    }

    /// Adds the entry after those `h` has.
    pub(super) fn set(self, h: &mut axum::http::HeaderMap) {
        let entry = format!("{}:{CATEGORY}:project:{}", self.secs, self.reason);
        super::limit::append(h, &entry);
    }
}

/// Counts the points of a request whose other parts failed to queue with
/// `failure` refused, as an envelope refused whole counts its metrics:
/// none of them was taken. `marked` says whether reading the request
/// marked it refused already.
pub(super) fn unqueued(
    app: &App,
    project: i64,
    (points, marked): (&[Point], bool),
    failure: &Failure,
) {
    if let Some(reader) = Reader::new(app, project, false) {
        let now = (reader.clock)();
        reader.refused(now, failure.0, points.len() as u64, marked);
    }
}

/// The reason points the metric queue refused with `e` are counted under.
fn queue_reason(e: &MetricQueueError) -> &'static str {
    match e {
        MetricQueueError::LowDisk => LOW_DISK,
        MetricQueueError::TooLarge => TOO_LARGE,
        MetricQueueError::Full | MetricQueueError::Stopped => BUSY,
    }
}

/// The points of the `trace_metric` items of the envelope `body`. Each
/// item's parsed tree and points are paid from `held`. An item past
/// [`MAX_ITEM`] or one request's memory is refused as `davy_too_large`,
/// one that finds the budget spent by others as `davy_busy`, one that
/// does not parse or breaks the item rules as `davy_invalid`, and so is
/// each bad metric of a good item. An envelope with a busy item is marked
/// refused in its minute in `refusals`, once, and says so.
fn parse(
    body: &[u8],
    (project, refusals, policy): (i64, &Refusals, &Policy),
    held: &mut Held,
    usage: &Counter,
    now: i64,
) -> (Vec<Point>, bool, u64) {
    let Ok(envelope) = Envelope::parse(body) else {
        return (Vec::new(), false, 0);
    };
    let (mut points, mut busy, mut bytes) = (Vec::new(), false, 0);
    for item in envelope.items.iter().filter(|i| is_metrics(i)) {
        match item_points(item, (project, policy), held) {
            Ok(parsed) => {
                refuse(usage, project, now, INVALID, parsed.invalid);
                let n = parsed.points.len() as u64;
                bytes += flow::share(item.payload.len() as u64, n, n + parsed.invalid);
                points.extend(parsed.points);
            }
            Err(reason) => {
                busy |= reason == BUSY;
                refuse(usage, project, now, reason, unparsed(item));
            }
        }
    }
    if busy {
        refusals.count(project, now);
    }
    (points, busy, bytes)
}

/// The points of one item, or the reason it is refused whole. The content
/// type is checked before anything is paid.
fn item_points(
    item: &Item<'_>,
    (project, policy): (i64, &Policy),
    held: &mut Held,
) -> Result<Points, &'static str> {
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
    sentry::parse_scrubbed(item, project, Some(policy)).or(Err(INVALID))
}

fn is_metrics(item: &Item<'_>) -> bool {
    disposition(&item.kind) == Disposition::StoreMetrics
}

/// The metrics of an item refused unparsed: the length of its `items`, or
/// 1 for an item that has none. Read only once it is refused.
fn unparsed(item: &Item<'_>) -> u64 {
    crate::logs::sentry::count(item.payload).max(1)
}

/// Counts `n` metrics of `project` refused with `reason` at `now`, on the
/// metrics' clock.
fn refuse(usage: &Counter, project: i64, now: i64, reason: &'static str, n: u64) {
    if n == 0 {
        return;
    }
    usage.gate().refuse(project, reason, CATEGORY, n, now);
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;
