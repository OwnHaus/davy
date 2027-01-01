//! The OTLP adapter: an `ExportTraceServiceRequest` in protobuf or JSON,
//! read as the field mapping of "Traces" in `docs/design.md` says.
//!
//! The request is decoded whole by `opentelemetry-proto`, after [`price`]
//! priced that without decoding. Each span is then moved out of it into a
//! [`Draft`], so its strings are not copied again, and kept while the
//! [`Batch`] has room. The span budget is charged [`Price::charge`] for all
//! of it.

use super::{
    AttrValue, Attrs, Batch, Draft, List, MAX_ATTRIBUTE_BYTES, MAX_NAME, MAX_TEXT, SAMPLE_RATE,
    Shared, SpanKind, SpanSource, SpanStatus, attrs::item_weight, from_bytes, hex, raw::Heavy,
};
use crate::logs::otlp::Encoding;
use opentelemetry_proto::tonic::{
    collector::trace::v1::ExportTraceServiceRequest,
    common::v1::{AnyValue, KeyValue, any_value::Value as V},
    trace::v1::{
        Span,
        span::{Event, Link},
    },
};
use prost::Message;
use std::{
    io::{self, Write},
    sync::Arc,
};

pub(super) mod cost;
pub use cost::{Price, Unpriced, charge, price};

/// Adds the spans of an OTLP request to `out`, given its [`price`], which
/// the span budget was charged. Errs, refusing the request whole, when the
/// body does not decode. `scrub` is given each attribute of a resource
/// its segments share, once per resource, as it is read, and each name
/// and value of a span's events and links before they become the JSON
/// text Davy keeps them as; [`keep`] scrubs nothing.
///
/// Each span gives the batch the room its decoded strings and lists held,
/// as it is moved out of the request, and each resource the room of its
/// attributes, so a span is weighed against the room only for what it
/// adds. A resource the same as the one before it is shared with that
/// one's segments, as a Collector sends one per batch it forwards. Once
/// not even a bare span fits, the rest are counted as `davy_too_large`
/// without being built.
pub fn parse(
    body: &[u8],
    encoding: Encoding,
    price: Price,
    project_id: i64,
    scrub: &mut dyn FnMut(&str, &mut AttrValue),
    out: &mut Batch,
) -> Result<(), String> {
    let request = decode(body, encoding)?;
    out.give(price.room);
    let mut last: Option<Arc<Shared>> = None;
    for resource_spans in request.resource_spans {
        let attributes = resource_spans
            .resource
            .map(|r| r.attributes)
            .unwrap_or_default();
        out.give(cost::pairs(&attributes));
        let mut resource = Resource::read(attributes, scrub);
        if let Some(last) = last.take()
            && last.same(&resource.rest)
        {
            resource.rest = last;
        }
        last = Some(Arc::clone(&resource.rest));
        for scope_spans in resource_spans.scope_spans {
            let scope = scope_spans
                .scope
                .map(|s| bounded(s.name, MAX_TEXT))
                .filter(|n| !n.is_empty());
            for span in scope_spans.spans {
                out.give(cost::held(&span));
                if out.full() {
                    out.too_large += 1;
                    continue;
                }
                match draft(span, &resource, scope.as_deref(), scrub) {
                    Some(draft) => out.push(draft, project_id),
                    None => out.invalid += 1,
                }
            }
        }
    }
    Ok(())
}

/// The scrub of a project without rules: every value stays as it is.
pub fn keep(_: &str, _: &mut AttrValue) {}

/// `s` cut to just over `max` bytes, so the limits still see it is over
/// and mark the span, but a value every span copies is copied short.
fn bounded(mut s: String, max: usize) -> String {
    if s.len() > max + 1 {
        s.truncate(s.ceil_char_boundary(max + 1));
        s.shrink_to_fit();
    }
    s
}

/// Every string of `v` [`bounded`] to [`MAX_TEXT`].
fn bound(v: AttrValue) -> AttrValue {
    match v {
        AttrValue::Str(s) => AttrValue::Str(bounded(s, MAX_TEXT)),
        AttrValue::Array(a) => AttrValue::Array(a.into_iter().map(bound).collect()),
        v @ (AttrValue::Int(_) | AttrValue::Float(_) | AttrValue::Bool(_)) => v,
    }
}

fn decode(body: &[u8], encoding: Encoding) -> Result<ExportTraceServiceRequest, String> {
    match encoding {
        Encoding::Protobuf => ExportTraceServiceRequest::decode(body).map_err(|e| e.to_string()),
        // serde_json skips the text of a field it does not read without
        // checking it, and JSON must be UTF-8 throughout.
        Encoding::Json => std::str::from_utf8(body)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str(text).map_err(|e| e.to_string())),
    }
}

/// What a resource gives its spans: the service, release and environment
/// every span gets, cut once, as it is read, to just over what a span
/// keeps, so each span copies no more than that; and the other
/// attributes, which its segments share.
#[derive(Debug, Default)]
struct Resource {
    service: Option<String>,
    release: Option<AttrValue>,
    environment: Option<AttrValue>,
    rest: Arc<Shared>,
}

impl Resource {
    fn read(attributes: Vec<KeyValue>, scrub: &mut dyn FnMut(&str, &mut AttrValue)) -> Self {
        let mut r = Self::default();
        let mut rest = Shared::default();
        let mut older_environment = None;
        for KeyValue { key, value, .. } in attributes {
            let slot = match key.as_str() {
                "service.name" => {
                    if let Some(AnyValue {
                        value: Some(V::StringValue(s)),
                    }) = value
                        && r.service.is_none()
                    {
                        r.service = Some(bounded(s, MAX_NAME));
                    }
                    continue;
                }
                "service.version" => &mut r.release,
                "deployment.environment.name" => &mut r.environment,
                "deployment.environment" => &mut older_environment,
                _ => {
                    rest.push(&key, convert(value));
                    continue;
                }
            };
            if slot.is_none() {
                *slot = convert(value).ok().flatten().map(bound);
            }
        }
        r.environment = r.environment.or(older_environment);
        r.rest = rest.seal(scrub);
        r
    }
}

/// A span, or None, to be counted as `davy_invalid`, when its trace or
/// span id is not 16 or 8 bytes or is all zeros, or a time is past what
/// `i64` nanoseconds hold.
fn draft(
    span: Span,
    resource: &Resource,
    scope: Option<&str>,
    scrub: &mut dyn FnMut(&str, &mut AttrValue),
) -> Option<Draft> {
    let trace_id = from_bytes(&span.trace_id)?;
    let span_id = from_bytes(&span.span_id)?;
    let parent_span_id = from_bytes(&span.parent_span_id);
    let start = i64::try_from(span.start_time_unix_nano).ok()?;
    let end = i64::try_from(span.end_time_unix_nano).ok()?;
    let kind = SpanKind::from_otlp(span.kind);
    let segment = is_segment(parent_span_id.is_some(), span.flags, kind);
    let status = span.status.unwrap_or_default();
    let mut attrs = Attrs::new();
    if let Some(rate) = sample_rate(&span.trace_state) {
        attrs.put(SAMPLE_RATE, AttrValue::Float(rate));
    }
    let shared = [
        ("sentry.release", &resource.release),
        ("sentry.environment", &resource.environment),
    ];
    for (key, value) in shared {
        if let Some(value) = value {
            attrs.put(key, value.clone());
        }
    }
    for KeyValue { key, value, .. } in span.attributes {
        put(&mut attrs, key, convert(value));
    }
    if let Some(scope) = scope {
        attrs.put("otel.scope.name", scope.into());
    }
    if !status.message.is_empty() {
        attrs.put("otel.status_message", AttrValue::Str(status.message));
    }
    let counts = [
        (
            "otel.dropped_attributes_count",
            span.dropped_attributes_count,
        ),
        ("otel.dropped_events_count", span.dropped_events_count),
        ("otel.dropped_links_count", span.dropped_links_count),
    ];
    for (key, n) in counts {
        if n > 0 {
            attrs.put(key, AttrValue::Int(n.into()));
        }
    }
    attrs.put_list(
        List::Events,
        span.events.into_iter().map(|e| event(e, scrub)),
    );
    attrs.put_list(List::Links, span.links.into_iter().map(|l| link(l, scrub)));
    let kept = if segment {
        resource.rest.select(&mut attrs)
    } else {
        None
    };
    Some(Draft {
        trace_id,
        span_id,
        parent_span_id,
        start,
        end,
        name: span.name,
        op: None,
        service: resource.service.clone(),
        kind,
        status: SpanStatus::from_otlp(status.code),
        segment,
        source: SpanSource::Otlp,
        attributes: attrs,
        resource: kept,
    })
}

/// Bit 8 of a span's `flags` says whether the exporter knows if the
/// parent is remote, and bit 9 that it is.
const HAS_IS_REMOTE: u32 = 1 << 8;
const IS_REMOTE: u32 = 1 << 9;

/// Whether a span is where its service's part of the trace starts: it has
/// no parent, or a remote one. An exporter that does not say whether the
/// parent is remote gets the guess that a Server or Consumer span starts
/// one.
fn is_segment(has_parent: bool, flags: u32, kind: SpanKind) -> bool {
    if !has_parent {
        true
    } else if flags & HAS_IS_REMOTE != 0 {
        flags & IS_REMOTE != 0
    } else {
        matches!(kind, SpanKind::Server | SpanKind::Consumer)
    }
}

/// The probability a span was sampled with, from the `th` of the `ot`
/// entry of its W3C `tracestate`: a rejection threshold of 1 to 14
/// lowercase hex digits with trailing zeros left out, so the probability
/// is `(2^56 - th) / 2^56`. It is found from the integer difference, so
/// the largest threshold gives 2^-56 and never rounds to 0. Uppercase
/// digits are no rate: the OpenTelemetry sampling spec allows only
/// lowercase, and a span that breaks it is kept without a rate.
pub fn sample_rate(trace_state: &str) -> Option<f64> {
    let ot = trace_state
        .split(',')
        .find_map(|member| member.trim().strip_prefix("ot="))?;
    let th = ot.split(';').find_map(|field| field.strip_prefix("th:"))?;
    let lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if th.is_empty() || th.len() > 14 || !th.bytes().all(lower_hex) {
        return None;
    }
    let threshold = u64::from_str_radix(th, 16).ok()? << (4 * (14 - th.len()));
    #[expect(
        clippy::cast_precision_loss,
        reason = "rounded to 53 bits, the rate is off by under one part in 2^53"
    )]
    let kept = ((1u64 << 56) - threshold) as f64;
    Some(kept / 2f64.powi(56))
}

fn put(attrs: &mut Attrs, key: String, value: Result<Option<AttrValue>, Heavy>) {
    match value {
        Ok(Some(value)) => attrs.put(key, value),
        Ok(None) => {}
        Err(Heavy) => attrs.put_heavy(&key),
    }
}

/// An attribute value. A string, number, bool or bytes is itself, bytes
/// as base64, an empty value is no value, an array of those is an array,
/// and anything else is kept as its JSON text. [`Heavy`] for an array that
/// weighs more than a span's attributes may.
fn convert(value: Option<AnyValue>) -> Result<Option<AttrValue>, Heavy> {
    match value.and_then(|v| v.value) {
        Some(V::ArrayValue(a)) => array(a.values),
        Some(V::KvlistValue(l)) => Ok(Some(AttrValue::Str(json(|w| pairs(w, &l.values))))),
        value => Ok(value.and_then(scalar)),
    }
}

/// A string, number, bool or bytes. None for anything else, for a double
/// JSON cannot hold, and for an index into a string table, which only
/// profiles have.
fn scalar(value: V) -> Option<AttrValue> {
    match value {
        V::StringValue(s) => Some(AttrValue::Str(s)),
        V::BoolValue(b) => Some(AttrValue::Bool(b)),
        V::IntValue(n) => Some(AttrValue::Int(n)),
        V::DoubleValue(f) => f.is_finite().then_some(AttrValue::Float(f)),
        V::BytesValue(b) => Some(AttrValue::Str(base64(&b))),
        V::ArrayValue(_) | V::KvlistValue(_) | V::StringValueStrindex(_) => None,
    }
}

fn is_scalar(value: &AnyValue) -> bool {
    match &value.value {
        Some(V::StringValue(_) | V::BoolValue(_) | V::IntValue(_) | V::BytesValue(_)) => true,
        Some(V::DoubleValue(f)) => f.is_finite(),
        Some(V::ArrayValue(_) | V::KvlistValue(_) | V::StringValueStrindex(_)) | None => false,
    }
}

/// An array of scalars, which stops being read as soon as it weighs more
/// than a span's attributes may. Any other array is its JSON text.
fn array(values: Vec<AnyValue>) -> Result<Option<AttrValue>, Heavy> {
    if !values.iter().all(is_scalar) {
        return Ok(Some(AttrValue::Str(json(|w| items(w, &values)))));
    }
    let mut kept = Vec::new();
    let mut weight = 0;
    for item in values.into_iter().filter_map(|v| v.value.and_then(scalar)) {
        // A string is cut to MAX_TEXT when it is put.
        weight += item_weight(&item).min(MAX_TEXT);
        if weight > MAX_ATTRIBUTE_BYTES {
            return Err(Heavy);
        }
        kept.push(item);
    }
    Ok(Some(AttrValue::Array(kept)))
}

/// Bytes as base64, of no more of them than it takes to be over
/// [`MAX_TEXT`], so a huge value is never encoded whole.
pub(crate) fn base64(bytes: &[u8]) -> String {
    use base64::Engine;
    let read = bytes.len().min((MAX_TEXT / 4 + 1) * 3);
    base64::engine::general_purpose::STANDARD.encode(&bytes[..read])
}

/// The key an event's name is scrubbed under, the attribute OTel
/// conventions give it.
const EVENT_NAME: &str = "event.name";

/// An event as the JSON text a span's `events` keep, its name and the
/// values of its attributes scrubbed first.
fn event(e: Event, scrub: &mut dyn FnMut(&str, &mut AttrValue)) -> AttrValue {
    let mut name = AttrValue::Str(bounded(e.name, MAX_TEXT));
    scrub(EVENT_NAME, &mut name);
    AttrValue::Str(json(|w| {
        w.write_all(b"{\"name\":")?;
        value(w, &name)?;
        write!(
            w,
            ",\"time_unix_nano\":{},\"attributes\":",
            e.time_unix_nano
        )?;
        object(w, None, e.attributes, scrub)?;
        dropped(w, e.dropped_attributes_count)?;
        w.write_all(b"}")
    }))
}

/// A link as the JSON text a span's `links` keep, the values of its
/// attributes scrubbed first. An id is its hex, of no more bytes than a
/// valid one has.
fn link(l: Link, scrub: &mut dyn FnMut(&str, &mut AttrValue)) -> AttrValue {
    let id = |bytes: &[u8], len: usize| hex(&bytes[..bytes.len().min(len)]);
    AttrValue::Str(json(|w| {
        let (trace, span) = (id(&l.trace_id, 16), id(&l.span_id, 8));
        write!(w, "{{\"trace_id\":\"{trace}\",\"span_id\":\"{span}\"")?;
        if !l.trace_state.is_empty() {
            w.write_all(b",\"trace_state\":")?;
            serde_json::to_writer(&mut *w, &l.trace_state)?;
        }
        if l.flags != 0 {
            write!(w, ",\"flags\":{}", l.flags)?;
        }
        w.write_all(b",\"attributes\":")?;
        object(w, None, l.attributes, scrub)?;
        dropped(w, l.dropped_attributes_count)?;
        w.write_all(b"}")
    }))
}

/// A key-value list as a JSON object, each value scrubbed under its key:
/// below `parent`, the dotted path to it, cut to its last [`MAX_NAME`]
/// bytes, so a key nested in `http.request.header` is classed as one of
/// its headers and a deep path costs no more than that.
fn object(
    w: &mut Capped,
    parent: Option<&str>,
    pairs: Vec<KeyValue>,
    scrub: &mut dyn FnMut(&str, &mut AttrValue),
) -> io::Result<()> {
    w.write_all(b"{")?;
    for (i, KeyValue { key, value, .. }) in pairs.into_iter().enumerate() {
        if i > 0 {
            w.write_all(b",")?;
        }
        serde_json::to_writer(&mut *w, &key)?;
        w.write_all(b":")?;
        match parent {
            Some(parent) => {
                let path = format!("{parent}.{}", tail(&key, MAX_NAME));
                scrubbed(w, tail(&path, MAX_NAME), value, scrub)?;
            }
            None => scrubbed(w, &key, value, scrub)?,
        }
    }
    w.write_all(b"}")
}

/// The last `max` bytes of `s`, or a few less, at a char boundary.
fn tail(s: &str, max: usize) -> &str {
    &s[s.ceil_char_boundary(s.len().saturating_sub(max))..]
}

/// A value of an event or a link as JSON, each string, number or bytes in
/// it scrubbed under `key` first, a string [`bounded`] before that.
fn scrubbed(
    w: &mut Capped,
    key: &str,
    any: Option<AnyValue>,
    scrub: &mut dyn FnMut(&str, &mut AttrValue),
) -> io::Result<()> {
    let leaf = match any.and_then(|v| v.value) {
        Some(V::ArrayValue(a)) => {
            w.write_all(b"[")?;
            for (i, item) in a.values.into_iter().enumerate() {
                if i > 0 {
                    w.write_all(b",")?;
                }
                scrubbed(w, key, Some(item), scrub)?;
            }
            return w.write_all(b"]");
        }
        Some(V::KvlistValue(l)) => return object(w, Some(key), l.values, scrub),
        Some(V::StringValue(s)) => Some(AttrValue::Str(bounded(s, MAX_TEXT))),
        Some(other) => scalar(other),
        None => None,
    };
    match leaf {
        Some(mut leaf) => {
            scrub(key, &mut leaf);
            value(w, &leaf)
        }
        None => w.write_all(b"null"),
    }
}

/// An attribute value as JSON.
fn value(w: &mut Capped, v: &AttrValue) -> io::Result<()> {
    match v {
        AttrValue::Str(s) => serde_json::to_writer(&mut *w, s)?,
        AttrValue::Int(n) => write!(w, "{n}")?,
        AttrValue::Float(f) => serde_json::to_writer(&mut *w, f)?,
        AttrValue::Bool(b) => write!(w, "{b}")?,
        AttrValue::Array(values) => {
            w.write_all(b"[")?;
            for (i, v) in values.iter().enumerate() {
                if i > 0 {
                    w.write_all(b",")?;
                }
                value(w, v)?;
            }
            w.write_all(b"]")?;
        }
    }
    Ok(())
}

fn dropped(w: &mut Capped, n: u32) -> io::Result<()> {
    if n > 0 {
        write!(w, ",\"dropped_attributes_count\":{n}")?;
    }
    Ok(())
}

/// The JSON text `write` gives, stopped a little past [`MAX_TEXT`], so a
/// value of any size costs no more than the text a span keeps of it, and
/// is still seen to be cut.
fn json(write: impl FnOnce(&mut Capped) -> io::Result<()>) -> String {
    let mut w = Capped(Vec::new());
    // A full writer fails `write` to stop it; what it holds is the text.
    if write(&mut w).is_err() {
        let whole = std::str::from_utf8(&w.0).map_or_else(|e| e.valid_up_to(), str::len);
        w.0.truncate(whole);
    }
    String::from_utf8(w.0).unwrap_or_default()
}

/// An OTLP value as the JSON text a span keeps of it, stopped a little
/// past [`MAX_TEXT`]: what an array or a map is kept as.
pub(crate) fn json_text(value: &AnyValue) -> String {
    json(|w| any(w, value))
}

/// A writer that holds at most [`CAPPED`] bytes and fails past them.
struct Capped(Vec<u8>);

/// Room for a text cut in the middle of a char to still be over
/// [`MAX_TEXT`].
const CAPPED: usize = MAX_TEXT + 4;

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let room = CAPPED - self.0.len();
        if room == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let n = buf.len().min(room);
        self.0.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn any(w: &mut Capped, value: &AnyValue) -> io::Result<()> {
    match &value.value {
        Some(V::StringValue(s)) => serde_json::to_writer(&mut *w, s)?,
        Some(V::BoolValue(b)) => write!(w, "{b}")?,
        Some(V::IntValue(n)) => write!(w, "{n}")?,
        Some(V::DoubleValue(f)) if f.is_finite() => serde_json::to_writer(&mut *w, f)?,
        Some(V::BytesValue(b)) => write!(w, "\"{}\"", base64(b))?,
        Some(V::ArrayValue(a)) => items(w, &a.values)?,
        Some(V::KvlistValue(l)) => pairs(w, &l.values)?,
        Some(V::DoubleValue(_) | V::StringValueStrindex(_)) | None => w.write_all(b"null")?,
    }
    Ok(())
}

fn items(w: &mut Capped, values: &[AnyValue]) -> io::Result<()> {
    w.write_all(b"[")?;
    for (i, value) in values.iter().enumerate() {
        if i > 0 {
            w.write_all(b",")?;
        }
        any(w, value)?;
    }
    w.write_all(b"]")
}

fn pairs(w: &mut Capped, pairs: &[KeyValue]) -> io::Result<()> {
    w.write_all(b"{")?;
    for (i, kv) in pairs.iter().enumerate() {
        if i > 0 {
            w.write_all(b",")?;
        }
        serde_json::to_writer(&mut *w, &kv.key)?;
        w.write_all(b":")?;
        match &kv.value {
            Some(value) => any(w, value)?,
            None => w.write_all(b"null")?,
        }
    }
    w.write_all(b"}")
}
