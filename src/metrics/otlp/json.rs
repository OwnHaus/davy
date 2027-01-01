//! OTLP/JSON's metrics request, read as the protobuf JSON mapping reads
//! it. The generated types read a metric's data through a flattened
//! option, which turns data that does not read into no data at all, take
//! an enum only as its number and a point's double only as a number.
//! Here a temporality may also be its name, a double a string, finite or
//! `NaN`, `Infinity` or `-Infinity`, and a metric whose data does not read
//! or that repeats a member keeps its points' count, so they are refused
//! as invalid and not dropped without a word. An exemplar that does not
//! read is dropped alone, as protobuf drops one without a trace.

use super::Decoded;
use crate::metrics::limits;
use opentelemetry_proto::tonic::{
    common::v1::{InstrumentationScope, KeyValue},
    metrics::v1::{
        AggregationTemporality, Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint,
        Gauge, Histogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics,
        ScopeMetrics, Sum, Summary, metric::Data,
    },
    resource::v1::Resource,
};
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, MapAccess, Visitor},
};
use serde_json::{Map, Value as Json};

/// How much of why a metric's data did not read its refusal keeps.
const MAX_REASON: usize = 256;

/// The request `text` holds, with the points of metrics whose data does
/// not read counted as invalid.
pub(super) fn decode(text: &str) -> Result<Decoded, serde_json::Error> {
    let request: Request = serde_json::from_str(text)?;
    let mut decoded = Decoded::default();
    for rm in request.resource_metrics {
        let mut scope_metrics = Vec::with_capacity(rm.scope_metrics.len());
        for sm in rm.scope_metrics {
            let metrics = sm
                .metrics
                .into_iter()
                .filter_map(|m| m.into_metric(&mut decoded))
                .collect();
            scope_metrics.push(ScopeMetrics {
                scope: sm.scope,
                metrics,
                schema_url: sm.schema_url,
            });
        }
        decoded.request.resource_metrics.push(ResourceMetrics {
            resource: rm.resource,
            scope_metrics,
            schema_url: rm.schema_url,
        });
    }
    Ok(decoded)
}

impl Decoded {
    fn refuse(&mut self, points: u64, reason: impl FnOnce() -> String) {
        self.invalid += points;
        if self.reason.is_none() {
            let mut reason = reason();
            reason.truncate(reason.floor_char_boundary(MAX_REASON));
            self.reason = Some(reason);
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Request {
    resource_metrics: Vec<JsonResourceMetrics>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct JsonResourceMetrics {
    resource: Option<Resource>,
    scope_metrics: Vec<JsonScopeMetrics>,
    schema_url: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct JsonScopeMetrics {
    scope: Option<InstrumentationScope>,
    metrics: Vec<Members>,
    schema_url: String,
}

/// The members of a metric, read as a map so a repeated one is seen and
/// refuses the metric, not the request, with the points of every kind of
/// data it holds counted.
struct Members {
    map: Map<String, Json>,
    repeated: Option<String>,
    points: u64,
}

/// The members that hold a metric's data.
const DATA: [&str; 5] = [
    "gauge",
    "sum",
    "histogram",
    "exponentialHistogram",
    "summary",
];

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Read;
        impl<'de> Visitor<'de> for Read {
            type Value = Members;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a metric")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Members, A::Error> {
                let mut members = Members {
                    map: Map::new(),
                    repeated: None,
                    points: 0,
                };
                while let Some(key) = access.next_key::<String>()? {
                    let value: Json = access.next_value()?;
                    if DATA.contains(&key.as_str()) {
                        members.points += points(&value);
                    }
                    if members.map.contains_key(&key) {
                        members.repeated.get_or_insert_with(|| key.clone());
                    }
                    members.map.insert(key, value);
                }
                Ok(members)
            }
        }
        d.deserialize_map(Read)
    }
}

impl Members {
    /// The metric, or `None` with its points refused when a member
    /// repeats, one does not read, its data does not read or it holds
    /// more than one kind.
    fn into_metric(self, decoded: &mut Decoded) -> Option<Metric> {
        let name = || match self.map.get("name") {
            Some(Json::String(name)) => format!("{name:?}"),
            _ => "without a name".into(),
        };
        if let Some(key) = &self.repeated {
            decoded.refuse(self.points, || {
                format!("metric {} repeats its member {key:?}", name())
            });
            return None;
        }
        let points = self.points;
        match serde_json::from_value::<JsonMetric>(Json::Object(self.map)) {
            Ok(metric) => metric.into_metric(decoded),
            Err(e) => {
                decoded.refuse(points, || format!("a metric does not read: {e}"));
                None
            }
        }
    }
}

/// A metric with each kind of data read on its own, so data that does
/// not read is seen.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct JsonMetric {
    name: String,
    description: String,
    unit: String,
    metadata: Vec<KeyValue>,
    gauge: Option<Slot<Gauge>>,
    sum: Option<Slot<JsonSum>>,
    histogram: Option<Slot<JsonHistogram>>,
    exponential_histogram: Option<Slot<JsonExponential>>,
    summary: Option<Slot<Summary>>,
}

impl JsonMetric {
    /// The metric, or `None` with its points refused when its data does
    /// not read or it holds more than one kind.
    fn into_metric(self, decoded: &mut Decoded) -> Option<Metric> {
        let slots = [
            self.gauge.map(|s| s.map(Data::Gauge)),
            self.sum.map(|s| s.map(|s| Data::Sum(s.into()))),
            self.histogram.map(|s| s.map(|h| Data::Histogram(h.into()))),
            (self.exponential_histogram).map(|s| s.map(|e| Data::ExponentialHistogram(e.into()))),
            self.summary.map(|s| s.map(Data::Summary)),
        ];
        let mut slots = slots.into_iter().flatten();
        let first = slots.next();
        let rest: Vec<Slot<Data>> = slots.collect();
        let data = match first {
            None => None,
            Some(Slot::Read(data, dropped)) if rest.is_empty() => {
                if let Some(reason) = dropped.reason {
                    decoded.refuse(dropped.points, || reason);
                }
                Some(data)
            }
            Some(Slot::Refused { points, reason }) if rest.is_empty() => {
                decoded.refuse(points, || {
                    format!(
                        "metric {:?} holds data that does not read: {reason}",
                        self.name
                    )
                });
                return None;
            }
            Some(first) => {
                let points = std::iter::once(first).chain(rest).map(|s| s.points()).sum();
                decoded.refuse(points, || {
                    format!("metric {:?} holds more than one kind of data", self.name)
                });
                return None;
            }
        };
        Some(Metric {
            name: self.name,
            description: self.description,
            unit: self.unit,
            metadata: self.metadata,
            data,
        })
    }
}

/// One kind of a metric's data: read, with the points taken out of it
/// as invalid, or its points' count and why it did not read.
enum Slot<T> {
    Read(T, Dropped),
    Refused { points: u64, reason: String },
}

/// Points taken out of data that reads, and the first reason.
#[derive(Default)]
struct Dropped {
    points: u64,
    reason: Option<String>,
}

impl<T> Slot<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> Slot<U> {
        match self {
            Self::Read(t, dropped) => Slot::Read(f(t), dropped),
            Self::Refused { points, reason } => Slot::Refused { points, reason },
        }
    }
}

impl Slot<Data> {
    fn points(&self) -> u64 {
        let (n, dropped) = match self {
            Self::Read(Data::Gauge(g), d) => (g.data_points.len(), d),
            Self::Read(Data::Sum(s), d) => (s.data_points.len(), d),
            Self::Read(Data::Histogram(h), d) => (h.data_points.len(), d),
            Self::Read(Data::ExponentialHistogram(e), d) => (e.data_points.len(), d),
            Self::Read(Data::Summary(s), d) => (s.data_points.len(), d),
            Self::Refused { points, .. } => return *points,
        };
        n as u64 + dropped.points
    }
}

/// The points of data as JSON: its `dataPoints`, none when that is null
/// or missing, or one when it is something else.
fn points(data: &Json) -> u64 {
    match data.get("dataPoints") {
        None | Some(Json::Null) => 0,
        Some(Json::Array(p)) => p.len() as u64,
        Some(_) => 1,
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Slot<T> {
    /// Reads the data as a JSON value first, which the request's price
    /// already covers, so it can count the points of data that does not
    /// read, read the doubles the generated types do not, and drop alone
    /// a point with a double that is not finite or an exemplar that does
    /// not read.
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut value = Json::deserialize(d)?;
        let points = points(&value);
        let dropped = clean(&mut value);
        Ok(match serde_json::from_value(value) {
            Ok(t) => Self::Read(t, dropped),
            Err(e) => Self::Refused {
                points,
                reason: e.to_string(),
            },
        })
    }
}

/// The doubles of a number point and of a histogram point.
const DOUBLES: [&str; 4] = ["asDouble", "sum", "min", "max"];

/// Readies data for the generated types: null `dataPoints` as none, each
/// double given as a string as its number, and out the points with a
/// double that is not finite and the exemplars that do not read.
fn clean(data: &mut Json) -> Dropped {
    let mut dropped = Dropped::default();
    let Some(Json::Array(points)) = data.get_mut("dataPoints").map(|p| {
        if p.is_null() {
            *p = Json::Array(Vec::new());
        }
        p
    }) else {
        return dropped;
    };
    points.retain_mut(|point| {
        let Json::Object(point) = point else {
            return true;
        };
        let bounds = match point.get_mut("explicitBounds") {
            Some(Json::Array(bounds)) => bounds.iter_mut().try_for_each(double),
            _ => Ok(()),
        };
        let read = DOUBLES
            .iter()
            .try_for_each(|field| point.get_mut(*field).map_or(Ok(()), double))
            .and(bounds);
        if let Err(reason) = read {
            dropped.points += 1;
            dropped.reason.get_or_insert(reason);
            return false;
        }
        if let Some(Json::Array(exemplars)) = point.get_mut("exemplars") {
            exemplars.retain_mut(|e| {
                let value = e.get_mut("asDouble").map_or(Ok(()), double);
                value.is_ok() && Exemplar::deserialize(&*e).is_ok()
            });
        }
        true
    });
    dropped
}

/// A double the protobuf JSON mapping gives as a string, as its number;
/// an error in the words of a double that is not finite in protobuf. A
/// string that is no number is left to fail as the generated types fail.
fn double(value: &mut Json) -> Result<(), String> {
    let Json::String(text) = value else {
        return Ok(());
    };
    let number = match text.as_str() {
        "NaN" => f64::NAN,
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        text => match text.parse::<f64>() {
            Ok(n) if n.is_finite() => n,
            _ => return Ok(()),
        },
    };
    let number = limits::finite(number).map_err(|e| e.0)?;
    if let Some(n) = serde_json::Number::from_f64(number) {
        *value = Json::Number(n);
    }
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct JsonSum {
    data_points: Vec<NumberDataPoint>,
    #[serde(deserialize_with = "temporality")]
    aggregation_temporality: i32,
    is_monotonic: bool,
}

impl From<JsonSum> for Sum {
    fn from(s: JsonSum) -> Self {
        Self {
            data_points: s.data_points,
            aggregation_temporality: s.aggregation_temporality,
            is_monotonic: s.is_monotonic,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct JsonHistogram {
    data_points: Vec<HistogramDataPoint>,
    #[serde(deserialize_with = "temporality")]
    aggregation_temporality: i32,
}

impl From<JsonHistogram> for Histogram {
    fn from(h: JsonHistogram) -> Self {
        Self {
            data_points: h.data_points,
            aggregation_temporality: h.aggregation_temporality,
        }
    }
}

/// An exponential histogram, read only so its points are refused as
/// unsupported whatever form its temporality takes.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct JsonExponential {
    data_points: Vec<ExponentialHistogramDataPoint>,
    #[serde(deserialize_with = "temporality")]
    aggregation_temporality: i32,
}

impl From<JsonExponential> for ExponentialHistogram {
    fn from(e: JsonExponential) -> Self {
        Self {
            data_points: e.data_points,
            aggregation_temporality: e.aggregation_temporality,
        }
    }
}

/// A temporality as the protobuf JSON mapping gives an enum: its number,
/// its name, or null for the default.
fn temporality<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    use serde::de::Error;
    match Json::deserialize(d)? {
        Json::Null => Ok(0),
        Json::Number(n) => n
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| D::Error::custom(format!("temporality {n} is not an enum number"))),
        Json::String(name) => AggregationTemporality::from_str_name(&name)
            .map(|t| t as i32)
            .ok_or_else(|| D::Error::custom(format!("unknown temporality {name:?}"))),
        _ => Err(D::Error::custom("a temporality is a number or a name")),
    }
}

#[cfg(test)]
#[path = "json_tests.rs"]
mod tests;
