//! The Sentry `trace_metric` item read into points. Pure: no clock, no
//! store. See "Wire protocol" and "What is taken" under "Metrics" in
//! docs/design.md.

use super::series::HEAD;
use super::{AttrValue, Exemplar, Invalid, Kind, Point, SeriesKey, Value, limits, sentry_scrubbed};
use crate::{envelope::Item, scrub::Policy, time};
use serde_json::{Map, Value as Json};

/// The content type a `trace_metric` item must carry.
pub const CONTENT_TYPE: &str = "application/vnd.sentry.items.trace-metric+json";

/// What one item held: the points of its good metrics, and how many bad
/// ones were dropped alone.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub points: Vec<Point>,
    pub invalid: u64,
}

/// The points of a `trace_metric` item. The whole item is refused when its
/// content type is not [`CONTENT_TYPE`], its `item_count` is missing or is
/// not the length of `items`, or its payload is not an object with an
/// `items` array. A bad metric inside a good item drops alone.
pub fn parse(item: &Item<'_>, project_id: i64) -> Result<Parsed, Invalid> {
    parse_scrubbed(item, project_id, None)
}

/// [`parse`] with the attribute values scrubbed by `policy`, the
/// project's, before they become a series key.
pub fn parse_scrubbed(
    item: &Item<'_>,
    project_id: i64,
    policy: Option<&Policy>,
) -> Result<Parsed, Invalid> {
    content_type(item)?;
    let items = match serde_json::from_slice(item.payload) {
        Ok(Json::Object(mut m)) => match m.remove("items") {
            Some(Json::Array(items)) => items,
            _ => return Err(Invalid("trace_metric item without an items array".into())),
        },
        Ok(_) => return Err(Invalid("trace_metric item is not an object".into())),
        Err(e) => return Err(Invalid(e.to_string())),
    };
    let len = items.len() as u64;
    if item.item_count != Some(len) {
        let count = item.item_count.map_or("no".into(), |n| n.to_string());
        return Err(Invalid(format!(
            "item_count is {count}, the item holds {len}"
        )));
    }
    let mut parsed = Parsed::default();
    for metric in items {
        match point(metric, project_id, policy) {
            Ok(p) => parsed.points.push(p),
            Err(_) => parsed.invalid += 1,
        }
    }
    Ok(parsed)
}

/// Refuses an item whose content type is not [`CONTENT_TYPE`], which
/// needs nothing of its payload read.
pub fn content_type(item: &Item<'_>) -> Result<(), Invalid> {
    let content_type = item.content_type.as_deref().unwrap_or_default();
    let essence = content_type.split(';').next().unwrap_or_default().trim();
    if essence.eq_ignore_ascii_case(CONTENT_TYPE) {
        Ok(())
    } else {
        Err(Invalid(format!(
            "content type {content_type:?}, want {CONTENT_TYPE}"
        )))
    }
}

/// One metric as a point. Refused without a time, a trace id, a known
/// type, a finite value, or with a name, unit or attributes past the
/// limits. A span id that is not one is no span id. A trace id of 32
/// zeros, which an SDK may send outside a trace, is taken with no
/// exemplar.
fn point(metric: Json, project_id: i64, policy: Option<&Policy>) -> Result<Point, Invalid> {
    let Json::Object(mut m) = metric else {
        return Err(Invalid("metric is not an object".into()));
    };
    let attributes = match m.remove("attributes") {
        Some(Json::Object(a)) => attributes(a),
        _ => Vec::new(),
    };
    let at = m
        .get("timestamp")
        .and_then(crate::logs::timestamp)
        .ok_or_else(|| Invalid("metric without a timestamp".into()))?;
    let trace_id = match m.get("trace_id").and_then(Json::as_str) {
        Some(zeros) if zeros.len() == 32 && zeros.bytes().all(|b| b == b'0') => None,
        hex => Some(
            hex.and_then(crate::traces::trace_id)
                .ok_or_else(|| Invalid("metric without a trace_id".into()))?,
        ),
    };
    let span_id = m
        .get("span_id")
        .and_then(Json::as_str)
        .and_then(crate::traces::span_id);
    let value = m.get("value").and_then(Json::as_f64);
    let value = limits::finite(value.ok_or_else(|| Invalid("metric without a value".into()))?)?;
    let (kind, value_of) = match m.get("type").and_then(Json::as_str) {
        Some("counter") => (Kind::Counter, Value::Count as fn(f64) -> Value),
        Some("gauge") => (Kind::Gauge, Value::Gauge as fn(f64) -> Value),
        Some("distribution") => (Kind::Histogram, Value::Measure as fn(f64) -> Value),
        other => return Err(Invalid(format!("metric type {other:?}"))),
    };
    let name = m.get("name").and_then(Json::as_str).unwrap_or_default();
    let unit = match m.get("unit") {
        None | Some(Json::Null) => "",
        Some(Json::String(unit)) => unit,
        Some(_) => return Err(Invalid("metric unit is not a string".into())),
    };
    let series = SeriesKey::new(name, kind, unit, sentry_scrubbed(attributes, policy)?)?;
    Ok(Point {
        project_id,
        series,
        at,
        value: value_of(value),
        exemplar: trace_id.and_then(|t| Exemplar::new(t, span_id, value)),
        stream: None,
        span: None,
    })
}

/// Each attribute `{"value": ..., "type": ...}` with its type, or a bare
/// value with the type its JSON has. A null is no attribute, and so is a
/// `{"type": ...}` without a value.
fn attributes(a: Map<String, Json>) -> Vec<(String, AttrValue)> {
    a.into_iter()
        .filter_map(|(k, v)| {
            let (value, kind) = match v {
                Json::Object(mut typed)
                    if typed.contains_key("value")
                        || (typed.len() == 1 && typed.contains_key("type")) =>
                {
                    let kind = typed.remove("type");
                    (typed.remove("value").unwrap_or_default(), kind)
                }
                other => (other, None),
            };
            Some((k, attribute(&value, kind.as_ref().and_then(Json::as_str))?))
        })
        .collect()
}

/// A value read by its declared type where it fits, so an `integer` sent
/// as `3`, `3.0` or `"3"` is one series, and a `double` sent as `3.5` or
/// `"3.5"`. Otherwise by its JSON: an array or an object as its JSON text.
fn attribute(value: &Json, kind: Option<&str>) -> Option<AttrValue> {
    let int = |v: &Json| match v {
        Json::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|d| d.fract() == 0.0)
                .and_then(time::whole)
        }),
        Json::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    match (kind, value) {
        (Some("integer"), v) if int(v).is_some() => int(v).map(AttrValue::Int),
        (Some("double"), Json::Number(n)) => n.as_f64().map(AttrValue::Double),
        (Some("double"), Json::String(s)) if double(s).is_some() => {
            double(s).map(AttrValue::Double)
        }
        (_, Json::Null) => None,
        (_, Json::Bool(b)) => Some(AttrValue::Bool(*b)),
        (_, Json::Number(n)) => Some(match n.as_i64() {
            Some(i) => AttrValue::Int(i),
            None => AttrValue::Double(n.as_f64()?),
        }),
        // Copied, and an array or an object written as text, only as far
        // as scrubbing and masking read, so a value of 1 MiB is not
        // copied whole.
        (_, Json::String(s)) => Some(AttrValue::Str(super::series::head(s))),
        (_, Json::Array(_) | Json::Object(_)) => Some(AttrValue::Str(json_head(value))),
    }
}

/// The JSON text of `value` up to [`HEAD`] bytes, cut on a character
/// boundary: the writer refuses what is past them, so writing stops
/// there and a huge array is never written whole.
fn json_head(value: &Json) -> String {
    let mut out = Bounded(Vec::new());
    // A refused write ends the text at the head, which is all it needs.
    let _full = serde_json::to_writer(&mut out, value);
    let bytes = out.0;
    let valid = match std::str::from_utf8(&bytes) {
        Ok(_) => bytes.len(),
        Err(e) => e.valid_up_to(),
    };
    String::from_utf8_lossy(&bytes[..valid]).into_owned()
}

/// A writer of at most [`HEAD`] bytes, refusing a write once it is full.
struct Bounded(Vec<u8>);

impl std::io::Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let room = HEAD.saturating_sub(self.0.len());
        if room == 0 && !buf.is_empty() {
            return Err(std::io::Error::other("the head is full"));
        }
        let n = buf.len().min(room);
        self.0.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A finite number in a string.
fn double(s: &str) -> Option<f64> {
    s.trim().parse().ok().filter(|d: &f64| d.is_finite())
}

#[cfg(test)]
#[path = "sentry_tests.rs"]
mod tests;
