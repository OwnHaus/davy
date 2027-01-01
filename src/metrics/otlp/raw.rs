//! OTLP attributes in bytes: as received, which the key map hashes, and
//! in their canonical order, which the stream identity hashes, and their
//! values as a series reads them.

use crate::{
    logs::store::cold::format::put_varint,
    metrics::{AttrValue, identity::WINDOW, limits::MAX_KEY, series::otlp_keeps},
    traces::otlp::{base64, json_text},
};
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use prost::Message;

/// Appends `attrs` as received: their count, then each key and its value
/// after a type byte. Two lists give the same bytes only when they are
/// the same list.
pub(super) fn put_attrs(out: &mut Vec<u8>, attrs: &[KeyValue]) {
    put_list(out, attrs.iter());
}

/// Appends `attrs` in their canonical order, as a set: sorted by key,
/// each key once, the first of a repeated key kept, as a series keeps
/// it. Two lists give the same bytes when they hold the same attributes
/// in any order.
pub(super) fn put_canonical(out: &mut Vec<u8>, attrs: &[KeyValue]) {
    let mut sorted: Vec<&KeyValue> = attrs.iter().collect();
    // A stable sort keeps the first of a key first, and dedup keeps it.
    sorted.sort_by(|a, b| a.key.cmp(&b.key));
    sorted.dedup_by(|later, first| later.key == first.key);
    put_list(out, sorted.into_iter());
}

fn put_list<'a>(out: &mut Vec<u8>, attrs: impl ExactSizeIterator<Item = &'a KeyValue>) {
    put_varint(out, attrs.len() as u64);
    for kv in attrs {
        put_bytes(out, kv.key.as_bytes());
        put_value(out, kv.value.as_ref());
    }
}

/// Appends a scope's name, version and attributes, in their canonical
/// order.
pub(super) fn put_scope(out: &mut Vec<u8>, scope: Option<&InstrumentationScope>) {
    match scope {
        Some(s) => {
            out.push(1);
            put_bytes(out, s.name.as_bytes());
            put_bytes(out, s.version.as_bytes());
            put_canonical(out, &s.attributes);
        }
        None => out.push(0),
    }
}

pub(super) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_value(out: &mut Vec<u8>, value: Option<&AnyValue>) {
    use any_value::Value as V;
    match value.and_then(|v| v.value.as_ref()) {
        Some(V::StringValue(s)) => {
            out.push(0);
            put_bytes(out, s.as_bytes());
        }
        Some(V::BoolValue(b)) => out.extend_from_slice(&[1, u8::from(*b)]),
        Some(V::IntValue(i)) => {
            out.push(2);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Some(V::DoubleValue(d)) => {
            out.push(3);
            out.extend_from_slice(&d.to_bits().to_le_bytes());
        }
        Some(V::BytesValue(b)) => {
            out.push(4);
            put_bytes(out, b);
        }
        Some(V::StringValueStrindex(i)) => {
            out.push(5);
            out.extend_from_slice(&i.to_le_bytes());
        }
        // prost encodes one message to one sequence of bytes.
        Some(V::ArrayValue(_) | V::KvlistValue(_)) => {
            out.push(6);
            if let Some(v) = value {
                put_bytes(out, &v.encode_to_vec());
            }
        }
        None => out.push(7),
    }
}

/// The resource attributes a series may keep, each key once, as
/// [`otlp_keeps`] allows.
pub(super) fn resource(attrs: &[KeyValue]) -> Vec<(String, AttrValue)> {
    let cluster = attrs.iter().any(|kv| kv.key.starts_with("k8s."));
    let mut kept: Vec<(String, AttrValue)> = Vec::new();
    for kv in attrs {
        if !otlp_keeps(&kv.key, cluster) || kept.iter().any(|(k, _)| *k == kv.key) {
            continue;
        }
        if let Some(value) = convert(kv.value.as_ref()) {
            kept.push((kv.key.clone(), value));
        }
    }
    kept
}

/// A point's attributes as a series reads them.
pub(super) fn point(attrs: &[KeyValue]) -> Vec<(String, AttrValue)> {
    attrs
        .iter()
        .filter_map(|kv| Some((head(&kv.key, MAX_KEY), convert(kv.value.as_ref())?)))
        .collect()
}

/// A value as a series reads it: an array or a map as its JSON text,
/// bytes as base64, and no value or an index into a string table as
/// nothing. A string is copied only as far as the series can read it.
fn convert(value: Option<&AnyValue>) -> Option<AttrValue> {
    use any_value::Value as V;
    let value = value?;
    Some(match value.value.as_ref()? {
        V::StringValue(s) => AttrValue::Str(head(s, WINDOW)),
        V::BoolValue(b) => AttrValue::Bool(*b),
        V::IntValue(i) => AttrValue::Int(*i),
        V::DoubleValue(d) => AttrValue::Double(*d),
        V::BytesValue(b) => AttrValue::Str(head(&base64(b), WINDOW)),
        V::ArrayValue(_) | V::KvlistValue(_) => AttrValue::Str(head(&json_text(value), WINDOW)),
        V::StringValueStrindex(_) => return None,
    })
}

/// The first `limit` bytes of `s` and one character more, so a text that
/// a limit cuts or refuses is still past it, and a huge one is never
/// copied whole.
fn head(s: &str, limit: usize) -> String {
    s[..s.floor_char_boundary(limit + 4)].to_owned()
}

#[cfg(test)]
#[path = "raw_tests.rs"]
mod tests;
