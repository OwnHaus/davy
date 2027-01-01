//! OTLP's metrics, in protobuf or JSON: a request read into drafts, the
//! points of "What is taken" under "Metrics" in docs/design.md, with what
//! was refused counted by reason. Cumulative drafts become increments in
//! [`super::cumulative`].

mod cost;
mod json;
mod raw;

pub use cost::cost;

use super::{
    Bounds, Buckets, Exemplar, Point, SeriesKey, Value,
    cumulative::{AHEAD, Cumulative, Draft},
    keys::KeyMap,
    limits::{self, Invalid},
    otlp_attributes,
    series::{AttrValue, HashKey, Kind},
};
use crate::{logs::otlp::Encoding, time::HOUR_NS};
use opentelemetry_proto::tonic::{
    collector::metrics::v1::ExportMetricsServiceRequest,
    common::v1::KeyValue,
    metrics::v1::{
        AggregationTemporality, HistogramDataPoint, NumberDataPoint, ScopeMetrics, exemplar,
        metric::Data, number_data_point,
    },
};
use prost::Message;

/// The flag of a staleness marker, `DataPointFlags::NoRecordedValueMask`.
pub const NO_RECORDED_VALUE: u32 = 1;
/// How far behind Davy's clock a point may be.
pub const BEHIND: i64 = 48 * HOUR_NS;

/// How much of a decode error a refusal answers. A JSON error quotes the
/// text it could not read, which may be most of the body.
pub const MAX_ERROR: usize = 1024;

/// A decoded request, and the points of metrics in it whose data did not
/// read, which only JSON has: refused as invalid, with the first reason.
#[derive(Debug, Default, PartialEq)]
pub struct Decoded {
    pub request: ExportMetricsServiceRequest,
    pub invalid: u64,
    pub reason: Option<String>,
}

impl From<ExportMetricsServiceRequest> for Decoded {
    fn from(request: ExportMetricsServiceRequest) -> Self {
        Self {
            request,
            ..Self::default()
        }
    }
}

/// The request `body` holds, or why it does not decode, cut to
/// [`MAX_ERROR`] bytes.
pub fn decode(body: &[u8], encoding: Encoding) -> Result<Decoded, String> {
    decoded(body, encoding).map_err(|mut e| {
        e.truncate(e.floor_char_boundary(MAX_ERROR));
        e
    })
}

fn decoded(body: &[u8], encoding: Encoding) -> Result<Decoded, String> {
    match encoding {
        Encoding::Protobuf => ExportMetricsServiceRequest::decode(body)
            .map(Decoded::from)
            .map_err(|e| e.to_string()),
        // serde_json skips the text of a field it does not read without
        // checking it, and JSON must be UTF-8 throughout.
        Encoding::Json => std::str::from_utf8(body)
            .map_err(|e| e.to_string())
            .and_then(|text| json::decode(text).map_err(|e| e.to_string())),
    }
}

/// The keys and the clock one request is read with.
pub struct Reader<'a> {
    pub project: i64,
    /// The key of the bounds hash.
    pub bounds: &'a HashKey,
    /// The key of the stream identity hash.
    pub streams: &'a HashKey,
    pub keys: &'a KeyMap,
    /// Davy's clock, unix nanoseconds.
    pub now: i64,
}

/// What a request was read into.
#[derive(Debug, Default)]
pub struct Read {
    pub drafts: Vec<Draft>,
    pub invalid: u64,
    pub unsupported: u64,
    pub out_of_window: u64,
    /// Staleness markers of counters and histograms: not stored, not
    /// refused.
    pub skipped: u64,
    /// The first reason a point was refused.
    pub reason: Option<String>,
}

impl Read {
    fn refuse(&mut self, why: Why, n: u64, reason: impl FnOnce() -> String) {
        if n == 0 {
            return;
        }
        match why {
            Why::Invalid => self.invalid += n,
            Why::Unsupported => self.unsupported += n,
            Why::OutOfWindow => self.out_of_window += n,
        }
        if self.reason.is_none() {
            self.reason = Some(reason());
        }
    }
}

#[derive(Clone, Copy)]
enum Why {
    Invalid,
    Unsupported,
    OutOfWindow,
}

/// What an OTLP metric is stored as, by "What is taken".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Gauge,
    /// A sum taken as each point's increment.
    Delta,
    /// A monotonic cumulative sum, turned into increments.
    Cumulative,
    /// A cumulative sum that is not monotonic: its level, a gauge.
    Level,
    DeltaHistogram,
    CumulativeHistogram,
}

impl Shape {
    fn kind(self) -> Kind {
        match self {
            Self::Gauge | Self::Level => Kind::Gauge,
            Self::Delta | Self::Cumulative => Kind::Counter,
            Self::DeltaHistogram | Self::CumulativeHistogram => Kind::Histogram,
        }
    }

    fn code(self) -> u8 {
        self as u8
    }

    fn cumulative(self) -> bool {
        matches!(self, Self::Cumulative | Self::CumulativeHistogram)
    }
}

/// One metric's context: its shape, its key so far and its stream so far.
struct Context<'a> {
    shape: Shape,
    /// A sum whose value only grows: a delta or a total below zero is
    /// refused.
    monotonic: bool,
    name: &'a str,
    unit: &'a str,
    resource: &'a [(String, AttrValue)],
    /// The project, then the hashes of the resource, the scope, and the
    /// name, unit and shape: 56 bytes.
    prefix: &'a [u8],
}

impl Reader<'_> {
    /// Reads `request` into drafts. The list is paid with `pay` once, for
    /// a draft of every point, and each draft's heap as it is made.
    pub fn read<E>(
        &self,
        request: impl Into<Decoded>,
        pay: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Read, E> {
        let Decoded {
            request,
            invalid,
            reason,
        } = request.into();
        let points = count(&request);
        pay(points.saturating_mul(size_of::<Draft>()))?;
        let mut read = Read {
            drafts: Vec::with_capacity(points),
            invalid,
            reason,
            ..Read::default()
        };
        for rm in request.resource_metrics {
            let attrs = rm.resource.map(|r| r.attributes).unwrap_or_default();
            let mut bytes = Vec::new();
            raw::put_canonical(&mut bytes, &attrs);
            let resource_hash = self.streams.hash(&bytes).to_le_bytes();
            let kept = raw::resource(&attrs);
            for sm in rm.scope_metrics {
                self.scope(sm, &resource_hash, &kept, &mut read, pay)?;
            }
        }
        Ok(read)
    }

    fn scope<E>(
        &self,
        sm: ScopeMetrics,
        resource_hash: &[u8; 16],
        kept: &[(String, AttrValue)],
        read: &mut Read,
        pay: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut bytes = Vec::new();
        raw::put_scope(&mut bytes, sm.scope.as_ref());
        let scope_hash = self.streams.hash(&bytes).to_le_bytes();
        for metric in sm.metrics {
            let Some((shape, monotonic, data)) = shape(metric.data, read) else {
                continue;
            };
            // A name or unit past its limits refuses the metric's points
            // here, once, and the key and the stream of each point hash
            // a digest of them, so a long name costs no point its length.
            if let Err(Invalid(reason)) =
                limits::name(&metric.name).and_then(|_| limits::unit(&metric.unit))
            {
                read.refuse(Why::Invalid, data.len() as u64, || reason);
                continue;
            }
            let mut named = Vec::new();
            raw::put_bytes(&mut named, metric.name.as_bytes());
            raw::put_bytes(&mut named, metric.unit.as_bytes());
            named.push(shape.code());
            let mut prefix = self.project.to_le_bytes().to_vec();
            prefix.extend_from_slice(resource_hash);
            prefix.extend_from_slice(&scope_hash);
            prefix.extend_from_slice(&self.streams.hash(&named).to_le_bytes());
            let cx = Context {
                shape,
                monotonic,
                name: &metric.name,
                unit: &metric.unit,
                resource: kept,
                prefix: &prefix,
            };
            match data {
                Points::Numbers(points) => {
                    for p in points {
                        self.number(&cx, &p, read, pay)?;
                    }
                }
                Points::Histograms(points) => {
                    for p in points {
                        self.histogram(&cx, p, read, pay)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// A gauge's or a sum's point.
    fn number<E>(
        &self,
        cx: &Context<'_>,
        p: &NumberDataPoint,
        read: &mut Read,
        pay: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<(), E> {
        let gauge = cx.shape.kind() == Kind::Gauge;
        let value = match self.common(p.time_unix_nano, p.flags, gauge) {
            Err(Some((why, reason))) => {
                read.refuse(why, 1, || reason);
                return Ok(());
            }
            Err(None) => {
                read.skipped += 1;
                return Ok(());
            }
            Ok(true) => Ok(Value::Stale),
            Ok(false) => number_value(p.value).and_then(|v| match cx.shape {
                Shape::Gauge | Shape::Level => Ok(Value::Gauge(v)),
                _ if cx.monotonic && v < 0.0 => Err(Invalid(format!(
                    "a monotonic sum's value {v} is below zero"
                ))),
                _ => Ok(Value::Count(v)),
            }),
        };
        let exemplar = p
            .exemplars
            .iter()
            .filter_map(|e| exemplar_of(e).map(|x| (e.time_unix_nano, x)))
            .max_by_key(|(at, _)| *at)
            .map(|(_, x)| x);
        let made = value.and_then(|value| {
            self.draft(
                cx,
                &p.attributes,
                p.start_time_unix_nano,
                p.time_unix_nano,
                value,
            )
        });
        finish(made, exemplar, read, pay)
    }

    /// A histogram's point.
    fn histogram<E>(
        &self,
        cx: &Context<'_>,
        p: HistogramDataPoint,
        read: &mut Read,
        pay: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<(), E> {
        match self.common(p.time_unix_nano, p.flags, false) {
            Err(Some((why, reason))) => {
                read.refuse(why, 1, || reason);
                return Ok(());
            }
            Err(None) => {
                read.skipped += 1;
                return Ok(());
            }
            Ok(_) => {}
        }
        // Cumulative min and max hold since the start, not for the minute.
        let (min, max) = if cx.shape.cumulative() {
            (None, None)
        } else {
            (p.min, p.max)
        };
        let value = Bounds::new(&p.explicit_bounds, self.bounds)
            .and_then(|bounds| Value::buckets(bounds, p.bucket_counts, p.count, p.sum, min, max));
        let exemplar = p
            .exemplars
            .iter()
            .filter_map(exemplar_of)
            .max_by(|a, b| a.value().total_cmp(&b.value()));
        let made = value.and_then(|value| {
            self.draft(
                cx,
                &p.attributes,
                p.start_time_unix_nano,
                p.time_unix_nano,
                value,
            )
        });
        finish(made, exemplar, read, pay)
    }

    /// The checks every point passes first: a time in the window, and the
    /// staleness flag, which is `Ok(true)` for a gauge, skipped (`None`)
    /// for any other kind.
    fn common(&self, at: u64, flags: u32, gauge: bool) -> Result<bool, Option<(Why, String)>> {
        let Ok(at) = i64::try_from(at) else {
            return Err(Some((Why::Invalid, format!("time {at} is out of range"))));
        };
        if at == 0 {
            return Err(Some((Why::Invalid, "a point has no time".into())));
        }
        if at < self.now.saturating_sub(BEHIND) || at > self.now.saturating_add(AHEAD) {
            return Err(Some((
                Why::OutOfWindow,
                "a point is more than 48 hours old or an hour ahead".into(),
            )));
        }
        match (flags & NO_RECORDED_VALUE != 0, gauge) {
            (true, true) => Ok(true),
            (true, false) => Err(None),
            (false, _) => Ok(false),
        }
    }

    /// A point's draft: its series from the key map, its stream, and for
    /// a cumulative shape its identity and start.
    fn draft(
        &self,
        cx: &Context<'_>,
        attrs: &[KeyValue],
        start: u64,
        at: u64,
        value: Value,
    ) -> Result<Draft, Invalid> {
        let start = i64::try_from(start)
            .ok()
            .ok_or_else(|| Invalid(format!("start time {start} is out of range")))?;
        let at = i64::try_from(at)
            .ok()
            .ok_or_else(|| Invalid(format!("time {at} is out of range")))?;
        let mut key = cx.prefix.to_vec();
        raw::put_attrs(&mut key, attrs);
        // The key map is found by the attributes as received, and holds
        // the digest of their canonical order, so a point whose list was
        // seen pays no sort, and two orders of one list are one stream.
        let (series, digest) = self.keys.series(self.project, &key, || {
            let mut canonical = Vec::new();
            raw::put_canonical(&mut canonical, attrs);
            let digest = self.streams.hash(&canonical);
            let attrs = otlp_attributes(cx.resource.to_vec(), raw::point(attrs))?;
            Ok((
                SeriesKey::new(cx.name, cx.shape.kind(), cx.unit, attrs)?,
                digest,
            ))
        })?;
        let mut stream = cx.prefix.to_vec();
        stream.extend_from_slice(&digest.to_le_bytes());
        stream.extend_from_slice(&start.to_le_bytes());
        let id = self.streams.hash(&stream);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the low 64 bits of the stream id"
        )]
        let stream = Some(id as u64);
        Ok(Draft {
            point: Point {
                project_id: self.project,
                series,
                at,
                value,
                exemplar: None,
                stream,
                span: None,
            },
            cumulative: cx.shape.cumulative().then_some(Cumulative { id, start }),
        })
    }
}

fn finish<E>(
    made: Result<Draft, Invalid>,
    exemplar: Option<Exemplar>,
    read: &mut Read,
    pay: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<(), E> {
    match made {
        Ok(mut draft) => {
            pay(weight(&draft))?;
            draft.point.exemplar = exemplar;
            read.drafts.push(draft);
        }
        Err(Invalid(reason)) => read.refuse(Why::Invalid, 1, || reason),
    }
    Ok(())
}

enum Points {
    Numbers(Vec<NumberDataPoint>),
    Histograms(Vec<HistogramDataPoint>),
}

impl Points {
    fn len(&self) -> usize {
        match self {
            Self::Numbers(p) => p.len(),
            Self::Histograms(p) => p.len(),
        }
    }
}

/// The points of every metric in `request`.
fn count(request: &ExportMetricsServiceRequest) -> usize {
    let data = request
        .resource_metrics
        .iter()
        .flat_map(|rm| &rm.scope_metrics)
        .flat_map(|sm| &sm.metrics)
        .filter_map(|m| m.data.as_ref());
    data.map(|d| match d {
        Data::Gauge(g) => g.data_points.len(),
        Data::Sum(s) => s.data_points.len(),
        Data::Histogram(h) => h.data_points.len(),
        Data::ExponentialHistogram(e) => e.data_points.len(),
        Data::Summary(s) => s.data_points.len(),
    })
    .sum()
}

/// A metric's shape, whether it is a monotonic sum, and its points, or
/// `None` with its points counted when it is refused whole.
fn shape(data: Option<Data>, read: &mut Read) -> Option<(Shape, bool, Points)> {
    let delta = AggregationTemporality::Delta as i32;
    let cumulative = AggregationTemporality::Cumulative as i32;
    let unspecified = |read: &mut Read, n: usize| {
        read.refuse(Why::Invalid, n as u64, || {
            "a sum or a histogram without its aggregation temporality".into()
        });
        None
    };
    let unsupported = |read: &mut Read, n: usize, what: &str| {
        read.refuse(Why::Unsupported, n as u64, || {
            format!("{what} is not supported; send explicit-bucket histograms")
        });
        None
    };
    Some(match data? {
        Data::Gauge(g) => (Shape::Gauge, false, Points::Numbers(g.data_points)),
        Data::Sum(s) if s.aggregation_temporality == delta => {
            (Shape::Delta, s.is_monotonic, Points::Numbers(s.data_points))
        }
        Data::Sum(s) if s.aggregation_temporality == cumulative => {
            let shape = if s.is_monotonic {
                Shape::Cumulative
            } else {
                Shape::Level
            };
            (shape, s.is_monotonic, Points::Numbers(s.data_points))
        }
        Data::Sum(s) => return unspecified(read, s.data_points.len()),
        Data::Histogram(h) if h.aggregation_temporality == delta => (
            Shape::DeltaHistogram,
            false,
            Points::Histograms(h.data_points),
        ),
        Data::Histogram(h) if h.aggregation_temporality == cumulative => (
            Shape::CumulativeHistogram,
            false,
            Points::Histograms(h.data_points),
        ),
        Data::Histogram(h) => return unspecified(read, h.data_points.len()),
        Data::ExponentialHistogram(e) => {
            return unsupported(read, e.data_points.len(), "an exponential histogram");
        }
        Data::Summary(s) => return unsupported(read, s.data_points.len(), "a summary"),
    })
}

fn number_value(value: Option<number_data_point::Value>) -> Result<f64, Invalid> {
    use number_data_point::Value as V;
    #[expect(
        clippy::cast_precision_loss,
        reason = "an int is stored as f64, as the design says"
    )]
    let v = match value {
        Some(V::AsDouble(d)) => d,
        Some(V::AsInt(i)) => i as f64,
        None => return Err(Invalid("a point has no value".into())),
    };
    limits::finite(v)
}

/// The exemplar of an OTLP exemplar with a trace: a trace id of 16 bytes
/// and a span id of 8 or none.
fn exemplar_of(e: &opentelemetry_proto::tonic::metrics::v1::Exemplar) -> Option<Exemplar> {
    use exemplar::Value as V;
    let trace: [u8; 16] = e.trace_id.as_slice().try_into().ok()?;
    let span = <[u8; 8]>::try_from(e.span_id.as_slice()).ok();
    #[expect(
        clippy::cast_precision_loss,
        reason = "an int is stored as f64, as the design says"
    )]
    let value = match e.value? {
        V::AsDouble(d) => d,
        V::AsInt(i) => i as f64,
    };
    Exemplar::new(trace, span, value)
}

/// What a draft holds besides its slot in the list, which
/// [`Reader::read`] paid for every point at once: its series key's text
/// and its buckets.
fn weight(draft: &Draft) -> usize {
    let series = &draft.point.series;
    let attrs = series.attrs().as_slice();
    let texts: usize = attrs
        .iter()
        .map(|(k, v)| {
            k.len()
                + size_of::<(String, AttrValue)>()
                + match v {
                    AttrValue::Str(s) => s.len(),
                    _ => 0,
                }
        })
        .sum();
    // A bounds list is shared by the points that hold it, but each may
    // have made its own.
    let buckets = match &draft.point.value {
        Value::Buckets(b) => {
            size_of::<Buckets>() + size_of::<u64>() * (b.bounds().bounds().len() + b.counts().len())
        }
        _ => 0,
    };
    series.name().len() + series.unit().len() + texts + buckets
}

#[cfg(test)]
#[path = "otlp_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "otlp_stream_tests.rs"]
mod stream_tests;
