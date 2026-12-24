//! Spans from Sentry SDKs and OpenTelemetry exporters, in one shape. Each
//! source has an adapter from bytes to [`Span`]s, and every adapter builds
//! them through [`Draft`] and [`Attrs`], which hold the limits of "Traces"
//! in `docs/design.md`.

mod attrs;
pub mod cli;
pub mod flags;
pub mod keep;
pub mod otlp;
pub mod project;
pub(crate) mod raw;
mod resource;
pub mod sentry;
pub mod store;
pub mod tags;
pub mod view;

pub use attrs::{AttrValue, Attrs, List};
pub use keep::Keep;
pub use resource::ResourceAttrs;

use resource::Shared;
use std::sync::Arc;

use crate::{heap::text, time};

/// Spans one request may carry across all its items. More is refused
/// whole, as log records are past the same number.
pub const MAX_SPANS: usize = 10_000;
/// Child spans of one transaction, the Sentry SDK default. Children past
/// it are dropped and counted as `davy_too_large`.
pub const MAX_CHILDREN: usize = 1_000;
/// Spans of one v2 container, as the protocol says. A container with more
/// is dropped whole as `davy_invalid`.
pub const MAX_CONTAINER_SPANS: usize = 1_000;
/// Bytes of one v2 container. The SDK's span buffer flushes at 5 MB and
/// may reach 10 MB.
pub const MAX_CONTAINER: usize = 10 * 1024 * 1024;
/// Bytes of a span's name, op and service each.
pub const MAX_NAME: usize = 1024;
/// Attributes a span keeps, the OTel SDK default.
pub const MAX_ATTRIBUTES: usize = 128;
/// Events a span keeps, the OTel SDK default.
pub const MAX_EVENTS: usize = 128;
/// Links a span keeps, the OTel SDK default.
pub const MAX_LINKS: usize = 128;
/// Bytes of one attribute string.
pub const MAX_TEXT: usize = 8 * 1024;
/// Bytes of a span's attributes together, as [`Attrs`] weighs them. The
/// same as a log message.
pub const MAX_ATTRIBUTE_BYTES: usize = 64 * 1024;
/// A span that lasts longer is kept and marked [`LONG_SPAN`].
pub const MAX_DURATION: u64 = 7 * time::DAY_NS.unsigned_abs();
/// How far past the server's clock a span may end.
pub const MAX_AHEAD: i64 = time::DAY_NS;

/// The rate the SDK sampled the trace at, on every span that carries one.
pub const SAMPLE_RATE: &str = "sentry.sample_rate";
/// Set when a name, an op, a service or an attribute string was cut.
pub const TRUNCATED: &str = "davy.truncated";
/// How many attributes the limits dropped, when any.
pub const DROPPED_ATTRIBUTES: &str = "davy.dropped_attributes";
/// How many events the limits dropped, when any.
pub const DROPPED_EVENTS: &str = "davy.dropped_events";
/// How many links the limits dropped, when any.
pub const DROPPED_LINKS: &str = "davy.dropped_links";
/// Set on a span of over [`MAX_DURATION`].
pub const LONG_SPAN: &str = "davy.long_span";

/// Migration 33 ("Migration 33" in `docs/design.md`). Every new column of
/// `projects` is `NULL` until set, which reads as the server's default, so
/// no row is rewritten. A removal in progress keeps `traces_cut=0`: a
/// 0.5 server run with `--unstable-traces` may hold its spans, so it waits
/// for a trace retention pass like a removal after the upgrade. The
/// index finds a trace's day from an error event; partial, because most
/// events carry no trace id. `server_defaults` holds what `davy serve`
/// started with, so status and the doctor, in other processes, read the
/// default span quota the server refuses at.
pub const MIGRATION: &str = "ALTER TABLE projects ADD COLUMN trace_retention_days INTEGER CHECK(trace_retention_days BETWEEN 1 AND 36500);
ALTER TABLE projects ADD COLUMN traces_keep REAL CHECK(traces_keep BETWEEN 0 AND 1);
ALTER TABLE projects ADD COLUMN quota_spans INTEGER CHECK(quota_spans >= 0);
ALTER TABLE projects ADD COLUMN spike_spans INTEGER CHECK(spike_spans >= 0);
CREATE TABLE trace_days(day TEXT NOT NULL, project_id INTEGER NOT NULL REFERENCES projects(id), spans INTEGER NOT NULL, bytes INTEGER NOT NULL, cut INTEGER NOT NULL DEFAULT 0 CHECK(cut IN (0, 1)), PRIMARY KEY(day, project_id)) WITHOUT ROWID;
ALTER TABLE removed_projects ADD COLUMN traces_cut INTEGER NOT NULL DEFAULT 0 CHECK(traces_cut IN (0, 1));
CREATE INDEX events_trace ON events(trace_id) WHERE trace_id IS NOT NULL;
CREATE TABLE server_defaults(name TEXT PRIMARY KEY, value INTEGER CHECK(value >= 0)) WITHOUT ROWID;";
/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP TABLE server_defaults; DROP INDEX events_trace; ALTER TABLE removed_projects DROP COLUMN traces_cut; DROP TABLE trace_days; ALTER TABLE projects DROP COLUMN spike_spans; ALTER TABLE projects DROP COLUMN quota_spans; ALTER TABLE projects DROP COLUMN traces_keep; ALTER TABLE projects DROP COLUMN trace_retention_days;";

#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub project_id: i64,
    /// Never all zeros.
    pub trace_id: [u8; 16],
    /// Never all zeros.
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    /// Unix nanoseconds.
    pub end: i64,
    /// Nanoseconds, so the start is `end - duration`.
    pub duration: u64,
    pub name: String,
    /// The Sentry op, such as `db.query`. None from OTLP.
    pub op: Option<String>,
    /// None from Sentry SDKs.
    pub service: Option<String>,
    pub kind: SpanKind,
    pub status: SpanStatus,
    /// The root of a service's part of the trace: what Sentry calls a
    /// segment and OTel a local root.
    pub segment: bool,
    pub source: SpanSource,
    pub attributes: Vec<(String, AttrValue)>,
    /// The attributes of its OTLP resource a segment keeps beside its own,
    /// held once for all the segments of the resource. None for any other
    /// span.
    pub resource: Option<Box<ResourceAttrs>>,
}

impl Span {
    /// Whether the span is the root of a Sentry transaction, which a
    /// refusal counts once more, under the `transaction` category.
    pub fn is_transaction(&self) -> bool {
        self.source == SpanSource::Transaction && self.segment
    }

    /// Every attribute of the span: its own, then those of its resource it
    /// keeps, as `resource.<k>`. What reads, scrubs or stores attributes
    /// reads them here, so it never misses the shared ones.
    pub fn all_attributes(&self) -> impl Iterator<Item = (&str, &AttrValue)> {
        let own = self.attributes.iter().map(|(k, v)| (k.as_str(), v));
        own.chain(self.resource.iter().flat_map(|r| r.iter()))
    }
}

/// The kinds of OTLP, numbered as there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpanKind {
    #[default]
    Unspecified = 0,
    Internal = 1,
    Server = 2,
    Client = 3,
    Producer = 4,
    Consumer = 5,
}

impl SpanKind {
    /// An OTLP `kind`. Unknown numbers are Unspecified.
    pub fn from_otlp(n: i32) -> Self {
        match n {
            1 => Self::Internal,
            2 => Self::Server,
            3 => Self::Client,
            4 => Self::Producer,
            5 => Self::Consumer,
            _ => Self::Unspecified,
        }
    }

    /// The `otel.kind` a Sentry SDK puts in a span's data, such as
    /// `SERVER`, in any case. Unknown names are Unspecified.
    pub fn from_name(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "internal" => Self::Internal,
            "server" => Self::Server,
            "client" => Self::Client,
            "producer" => Self::Producer,
            "consumer" => Self::Consumer,
            _ => Self::Unspecified,
        }
    }
}

/// Stored as 0, 1 and 2, the OTLP status codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpanStatus {
    #[default]
    Unset = 0,
    Ok = 1,
    Error = 2,
}

impl SpanStatus {
    /// An OTLP `status.code`. Unknown codes are Unset.
    pub fn from_otlp(n: i32) -> Self {
        match n {
            1 => Self::Ok,
            2 => Self::Error,
            _ => Self::Unset,
        }
    }

    /// A Sentry trace status. `unknown` says nothing went wrong and
    /// `cancelled` is mostly a client that went away, so both are Unset, as
    /// OTel maps them. Every other name, such as `internal_error`, is Error.
    pub fn from_sentry(s: Option<&str>) -> Self {
        match s {
            Some("ok") => Self::Ok,
            None | Some("unknown" | "cancelled") => Self::Unset,
            Some(_) => Self::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanSource {
    Transaction,
    SpanV1,
    SpanV2,
    Otlp,
}

/// A trace id from its 32 hex digits, in either case. None when it is
/// another length, not hex, or all zeros.
pub fn trace_id(hex: &str) -> Option<[u8; 16]> {
    from_hex(hex)
}

/// A span id from its 16 hex digits, as [`trace_id`].
pub fn span_id(hex: &str) -> Option<[u8; 8]> {
    from_hex(hex)
}

fn from_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let digits = hex.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let mut id = [0; N];
    for (byte, [high, low]) in id.iter_mut().zip(digits.as_chunks::<2>().0) {
        let high = char::from(*high).to_digit(16)?;
        let low = char::from(*low).to_digit(16)?;
        *byte = u8::try_from(high << 4 | low).ok()?;
    }
    from_bytes(&id)
}

/// An id from its raw bytes, as OTLP protobuf sends it. None when it is
/// another length or all zeros.
pub fn from_bytes<const N: usize>(bytes: &[u8]) -> Option<[u8; N]> {
    let id: [u8; N] = bytes.try_into().ok()?;
    id.iter().any(|b| *b != 0).then_some(id)
}

/// An id as the lowercase hex every SDK, log line and error event uses.
pub fn hex(id: &[u8]) -> String {
    crate::text::hex(id)
}

/// A Sentry timestamp as it comes on the wire.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WireTime<'a> {
    /// Unix seconds with a fraction.
    Seconds(f64),
    /// RFC 3339.
    Text(&'a str),
}

/// Unix nanoseconds of a Sentry timestamp, rounded to the microsecond: an
/// f64 of seconds holds no reliable nanoseconds, and a text timestamp is
/// rounded the same way so a span's two ends agree. None before 1970 or
/// past what `i64` nanoseconds hold.
pub fn timestamp(t: WireTime<'_>) -> Option<i64> {
    let micros = match t {
        WireTime::Seconds(s) if s >= 0.0 => time::whole((s * 1e6).round())?,
        WireTime::Seconds(_) => return None,
        WireTime::Text(s) => {
            let ns = time::nanos(time::parse(s)?)?;
            if ns < 0 {
                return None;
            }
            ns.checked_add(500)? / 1000
        }
    };
    micros.checked_mul(1000)
}

/// A span on its way from an adapter, before the limits that need the
/// whole span are applied.
#[derive(Debug)]
pub struct Draft {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    /// Unix nanoseconds.
    pub start: i64,
    /// Unix nanoseconds.
    pub end: i64,
    pub name: String,
    pub op: Option<String>,
    pub service: Option<String>,
    pub kind: SpanKind,
    pub status: SpanStatus,
    pub segment: bool,
    pub source: SpanSource,
    pub attributes: Attrs,
    /// What a segment keeps of its OTLP resource, already counted in
    /// `attributes`.
    pub resource: Option<Box<ResourceAttrs>>,
}

impl Draft {
    /// The span, with its name, op and service cut to [`MAX_NAME`] and a
    /// span of over [`MAX_DURATION`] marked. None, to be counted as
    /// `davy_invalid`, when it ends before it starts.
    pub fn finish(mut self, project_id: i64) -> Option<Span> {
        let duration = u64::try_from(self.end.checked_sub(self.start)?).ok()?;
        let mut cut = cut_text(&mut self.name, MAX_NAME);
        for s in [&mut self.op, &mut self.service].into_iter().flatten() {
            cut |= cut_text(s, MAX_NAME);
        }
        if cut {
            self.attributes.mark_truncated();
        }
        Some(Span {
            project_id,
            trace_id: self.trace_id,
            span_id: self.span_id,
            parent_span_id: self.parent_span_id,
            end: self.end,
            duration,
            name: self.name,
            op: self.op,
            service: self.service,
            kind: self.kind,
            status: self.status,
            segment: self.segment,
            source: self.source,
            attributes: self.attributes.finish(duration > MAX_DURATION),
            resource: self.resource,
        })
    }
}

/// Cuts `s` to at most `max` bytes on a char boundary and gives back the
/// room it held. True when it cut.
pub(crate) fn cut_text(s: &mut String, max: usize) -> bool {
    if s.len() <= max {
        return false;
    }
    s.truncate(s.floor_char_boundary(max));
    s.shrink_to_fit();
    true
}

/// Whether a span that ends at `end` may be stored: not before `oldest`,
/// the start of its project's retention, and at most [`MAX_AHEAD`] past
/// `now`. Davy does not re-stamp a span as it re-stamps a log from the
/// future, because moving one span breaks the tree it belongs to. A span
/// outside is counted as `davy_out_of_window`.
pub fn in_window(end: i64, oldest: i64, now: i64) -> bool {
    end >= oldest && end <= now.saturating_add(MAX_AHEAD)
}

/// A span's slot in a growing batch, priced as [`crate::heap::RECORD`] is.
pub const SLOT: usize = 3 * size_of::<Span>();

/// The heap a span takes in a batch, by the room its strings and vectors
/// hold, which can be more than their text. The resource a segment shares
/// is the batch's to count, once.
pub fn heap(span: &Span) -> usize {
    let names = [&span.op, &span.service]
        .into_iter()
        .flatten()
        .map(|s| text(s.capacity()))
        .sum::<usize>();
    let resource = span
        .resource
        .as_ref()
        .map_or(0, |_| text(size_of::<ResourceAttrs>()));
    SLOT + text(span.name.capacity()) + names + attrs::heap(&span.attributes) + resource
}

/// Heap span parsing may take per byte of the span items of a request,
/// beyond the items themselves. Measured by `tests/span_heap`, what SDKs
/// send peaks at 1.8 times its bytes for 1,000 streamed Node spans, many
/// short attributes, and at 1.06 times for a 9.5 MB container of long
/// ones. A single small item peaks higher, up to 2.8 times its 409 bytes,
/// which [`FIXED`] holds.
pub const CHARGE: usize = 3;
/// Heap span parsing may take for a request of any size: a few spans of
/// the largest kind the limits let through, and [`SCRATCH`].
pub const FIXED: usize = 1024 * 1024;
/// What parsing one span takes beyond the spans kept: the span being built
/// and an array attribute being read, at most the heaviest a span keeps.
/// Measured by `tests/span_heap` on input built to cost more than its
/// bytes.
pub const SCRATCH: usize = 512 * 1024;

/// The heap span parsing may take for a request whose span items hold
/// `len` bytes. The span budget is charged this before they are parsed,
/// and a [`Batch`] given those items never takes more.
pub fn charge(len: usize) -> usize {
    len.saturating_mul(CHARGE).saturating_add(FIXED)
}

/// The transaction roots a [`Batch`] dropped, by reason. A refused
/// transaction counts 1 under the `transaction` category and its spans,
/// the root included, under `span`, as Sentry counts it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Roots {
    pub invalid: u64,
    pub too_large: u64,
    pub out_of_window: u64,
    pub sampled: u64,
}

/// The spans adapters made from one request, and what they dropped. It
/// keeps spans in the [`charge`] of the items it was given, less
/// [`SCRATCH`], or in what an OTLP request's [`otlp::Price`] gives it, and
/// drops a span that would take it past that as `davy_too_large`. So
/// input built to cost far more than its bytes, such as long arrays of
/// small numbers, costs spans and not memory.
#[derive(Debug)]
pub struct Batch {
    pub spans: Vec<Span>,
    /// Spans dropped as `davy_invalid`.
    pub invalid: u64,
    /// Spans dropped as `davy_too_large`.
    pub too_large: u64,
    /// Spans dropped as `davy_out_of_window` by [`Batch::window`].
    pub out_of_window: u64,
    /// Spans dropped as `davy_sampled` by [`Batch::sample`].
    pub sampled: u64,
    /// The transaction roots among the spans dropped, which count once
    /// more under the `transaction` category.
    pub roots: Roots,
    heap: usize,
    room: usize,
    /// The resource whose heap was last counted, with the first segment
    /// kept under it. The segments of one resource come one after another.
    counted: Option<Arc<Shared>>,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            spans: Vec::new(),
            invalid: 0,
            too_large: 0,
            out_of_window: 0,
            sampled: 0,
            roots: Roots::default(),
            heap: 0,
            room: FIXED - SCRATCH,
            counted: None,
        }
    }
}

impl Batch {
    pub fn new() -> Self {
        Self::default()
    }

    /// The heap the spans hold, by [`heap`], with each resource its
    /// segments share counted once. The trace queue weighs a whole batch
    /// by it, so a span never has to carry its resource's weight.
    pub fn heap(&self) -> usize {
        self.heap
    }

    /// Weighs the spans again as [`Batch::push`] weighed them. What changes
    /// spans in place after parsing, as scrubbing them does, calls it
    /// before the batch is queued, so [`Batch::heap`] stays what they hold.
    pub fn recount(&mut self) {
        let mut last: Option<&Arc<Shared>> = None;
        let mut total = 0;
        for span in &self.spans {
            total += heap(span);
            let shared = span.resource.as_ref().map(|r| r.shared());
            if let Some(shared) = shared
                && !last.is_some_and(|l| Arc::ptr_eq(l, shared))
            {
                total += shared.heap();
                last = Some(shared);
            }
        }
        self.heap = total;
    }

    /// Spans the request carried: those kept and those dropped. A request
    /// of more than [`MAX_SPANS`] is refused whole.
    pub fn read(&self) -> u64 {
        n64(self.spans.len()) + self.invalid + self.too_large + self.out_of_window + self.sampled
    }

    /// The transaction roots among the spans kept.
    pub fn transactions(&self) -> u64 {
        n64(self.spans.iter().filter(|s| s.is_transaction()).count())
    }

    /// Drops the spans that end outside the window of [`in_window`], as
    /// `davy_out_of_window`, so the writer never opens a day far off.
    pub fn window(&mut self, oldest: i64, now: i64) {
        let before = self.spans.len();
        let mut roots = 0;
        self.spans.retain(|s| {
            let keep = in_window(s.end, oldest, now);
            roots += u64::from(!keep && s.is_transaction());
            keep
        });
        let dropped = before - self.spans.len();
        if dropped > 0 {
            self.out_of_window += n64(dropped);
            self.roots.out_of_window += roots;
            self.spans.shrink_to_fit();
            self.recount();
        }
    }

    /// The heap the items given so far may take.
    pub fn room(&self) -> usize {
        self.room
    }

    /// Grants the room of an item of `len` bytes.
    fn grant(&mut self, len: usize) {
        self.give(len.saturating_mul(CHARGE));
    }

    /// Grants `bytes` of room: what a request was charged for its spans,
    /// or what a decoded span gave up as it was moved out of the request.
    fn give(&mut self, bytes: usize) {
        self.room = self.room.saturating_add(bytes);
    }

    /// True when not even a bare span fits the room any more.
    fn full(&self) -> bool {
        self.heap.saturating_add(SLOT) > self.room
    }

    /// Finishes `draft` and keeps it if it is valid and fits the room.
    fn push(&mut self, draft: Draft, project_id: i64) {
        let root = u64::from(draft.source == SpanSource::Transaction && draft.segment);
        let Some(span) = draft.finish(project_id) else {
            self.invalid += 1;
            self.roots.invalid += root;
            return;
        };
        let counted = self.counted.as_ref();
        let shared = span
            .resource
            .as_ref()
            .map(|r| r.shared())
            .filter(|s| !counted.is_some_and(|c| Arc::ptr_eq(c, s)));
        let cost = heap(&span) + shared.map_or(0, |s| s.heap());
        if self.heap + cost > self.room {
            self.too_large += 1;
            self.roots.too_large += root;
            return;
        }
        if let Some(shared) = shared {
            self.counted = Some(Arc::clone(shared));
        }
        self.heap += cost;
        // A vector's first growth takes room for four spans, more than
        // the [`SLOT`] one span is weighed at; from two on, it never does.
        if self.spans.is_empty() {
            self.spans.reserve_exact(1);
        }
        self.spans.push(span);
    }
}

/// Why a request of more than [`MAX_SPANS`] spans is refused whole.
pub fn too_many_spans() -> String {
    format!("more than {MAX_SPANS} spans")
}

/// A count as the `u64` outcomes are kept in.
pub(crate) fn n64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod otlp_tests;
#[cfg(test)]
mod resource_tests;
#[cfg(test)]
mod sentry_capture_tests;
#[cfg(test)]
mod sentry_tests;
#[cfg(test)]
mod tests;
