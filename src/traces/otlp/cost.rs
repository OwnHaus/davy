//! What decoding an OTLP trace request takes, found without decoding.
//!
//! Protobuf is walked by its tags, as for OTLP logs. JSON is walked by its
//! field names and priced at what serde builds from it: the messages, the
//! scratch `serde_json` unescapes into, and the buffers of an `AnyValue`.
//! `opentelemetry-proto` reads an `AnyValue` through `#[serde(flatten)]`,
//! which first copies the object into a buffer of its own, and an
//! `AnyValue` inside it copies its part again. The buffers go once the
//! attribute is built, so a request holds those of one attribute at a
//! time, and [`cost`] adds the largest.
//!
//! The generic price of JSON, [`crate::heap::json`], counts every object
//! as a tree that stays: about 50 times the bytes of what SDKs send, more
//! than the span budget holds for a request of 1.5 MB.

use super::super::{CHARGE, charge as charge_bytes};
use crate::{
    heap::text,
    logs::otlp::{Encoding, Field, KEY_VALUE, RESOURCE, SCOPE, walk},
};
use opentelemetry_proto::tonic::{
    common::v1::{AnyValue, EntityRef, KeyValue},
    trace::v1::{
        ResourceSpans, ScopeSpans, Span,
        span::{Event, Link},
    },
};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;

/// The heap [`super::parse`] takes to decode `body`, found without
/// decoding. Errs where the body does not hold the messages it reads, or
/// where JSON gives a message as an array, which serde would read by field
/// order and OTLP never sends.
pub fn cost(body: &[u8], encoding: Encoding) -> Result<usize, String> {
    match encoding {
        Encoding::Json => json(body),
        Encoding::Protobuf => walk(body, &REQUEST, 0),
    }
}

/// What the span budget is charged for an OTLP request before it is
/// parsed: its [`cost`], and the [`super::super::charge`] of the bytes its
/// batch is granted.
pub fn charge(body: &[u8], encoding: Encoding) -> Result<usize, String> {
    let decoded = cost(body, encoding)?;
    Ok(decoded.saturating_add(charge_bytes(granted(body.len(), decoded))))
}

/// The bytes a batch is granted room for: the body's own, or a
/// [`CHARGE`]th of what it decodes into when that is more. [`CHARGE`] was
/// measured on JSON, and protobuf packs short attributes four times
/// tighter, so its bytes alone would drop spans SDKs send.
pub(super) fn granted(len: usize, decoded: usize) -> usize {
    len.max(decoded / CHARGE)
}

static REQUEST: [(u32, Field); 1] = [(1, Field::Many(size_of::<ResourceSpans>(), &RESOURCE_SPANS))];
static RESOURCE_SPANS: [(u32, Field); 3] = [
    (1, Field::One(&RESOURCE)),
    (2, Field::Many(size_of::<ScopeSpans>(), &SCOPE_SPANS)),
    (3, Field::Text),
];
static SCOPE_SPANS: [(u32, Field); 3] = [
    (1, Field::One(&SCOPE)),
    (2, Field::Many(size_of::<Span>(), &SPAN)),
    (3, Field::Text),
];
static SPAN: [(u32, Field); 9] = [
    (1, Field::Text),
    (2, Field::Text),
    (3, Field::Text),
    (4, Field::Text),
    (5, Field::Text),
    (9, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
    (11, Field::Many(size_of::<Event>(), &EVENT)),
    (13, Field::Many(size_of::<Link>(), &LINK)),
    (15, Field::One(&STATUS)),
];
static EVENT: [(u32, Field); 2] = [
    (2, Field::Text),
    (3, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
];
static LINK: [(u32, Field); 4] = [
    (1, Field::Text),
    (2, Field::Text),
    (3, Field::Text),
    (4, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
];
static STATUS: [(u32, Field); 1] = [(2, Field::Text)];

/// What serde builds from a JSON value, by where it is in a request.
enum Shape {
    /// A string, or bytes written as one: hex ids, base64.
    Text,
    /// A message, by the names of its fields that take heap.
    Message(&'static [(&'static str, Shape)]),
    /// A list of entries of a size.
    List(usize, &'static Shape),
    /// An `AnyValue`, read through a buffer.
    Any,
    /// A field serde skips, or one an `AnyValue` only buffers.
    Other,
}

/// One slot of serde's buffer, which is as large as a JSON value.
const SLOT: usize = size_of::<serde_json::Value>();

/// The first room and the growth of a list of `n` entries of `size`, as
/// for protobuf.
fn list(n: usize, size: usize) -> usize {
    if n == 0 { 0 } else { (4 + 3 * n) * size }
}

static JSON_REQUEST: Shape = Shape::Message(&[(
    "resourceSpans",
    Shape::List(size_of::<ResourceSpans>(), &JSON_RESOURCE_SPANS),
)]);
static JSON_RESOURCE_SPANS: Shape = Shape::Message(&[
    ("resource", Shape::Message(&JSON_RESOURCE)),
    (
        "scopeSpans",
        Shape::List(size_of::<ScopeSpans>(), &JSON_SCOPE_SPANS),
    ),
    ("schemaUrl", Shape::Text),
]);
static JSON_RESOURCE: [(&str, Shape); 2] = [
    (
        "attributes",
        Shape::List(size_of::<KeyValue>(), &JSON_KEY_VALUE),
    ),
    (
        "entityRefs",
        Shape::List(size_of::<EntityRef>(), &JSON_ENTITY_REF),
    ),
];
static JSON_ENTITY_REF: Shape = Shape::Message(&[
    ("schemaUrl", Shape::Text),
    ("type", Shape::Text),
    ("idKeys", Shape::List(size_of::<String>(), &Shape::Text)),
    (
        "descriptionKeys",
        Shape::List(size_of::<String>(), &Shape::Text),
    ),
]);
static JSON_SCOPE_SPANS: Shape = Shape::Message(&[
    ("scope", Shape::Message(&JSON_SCOPE)),
    ("spans", Shape::List(size_of::<Span>(), &JSON_SPAN)),
    ("schemaUrl", Shape::Text),
]);
static JSON_SCOPE: [(&str, Shape); 3] = [
    ("name", Shape::Text),
    ("version", Shape::Text),
    (
        "attributes",
        Shape::List(size_of::<KeyValue>(), &JSON_KEY_VALUE),
    ),
];
static JSON_SPAN: Shape = Shape::Message(&[
    ("traceId", Shape::Text),
    ("spanId", Shape::Text),
    ("traceState", Shape::Text),
    ("parentSpanId", Shape::Text),
    ("name", Shape::Text),
    (
        "attributes",
        Shape::List(size_of::<KeyValue>(), &JSON_KEY_VALUE),
    ),
    ("events", Shape::List(size_of::<Event>(), &JSON_EVENT)),
    ("links", Shape::List(size_of::<Link>(), &JSON_LINK)),
    ("status", Shape::Message(&[("message", Shape::Text)])),
]);
static JSON_EVENT: Shape = Shape::Message(&[
    ("name", Shape::Text),
    (
        "attributes",
        Shape::List(size_of::<KeyValue>(), &JSON_KEY_VALUE),
    ),
]);
static JSON_LINK: Shape = Shape::Message(&[
    ("traceId", Shape::Text),
    ("spanId", Shape::Text),
    ("traceState", Shape::Text),
    (
        "attributes",
        Shape::List(size_of::<KeyValue>(), &JSON_KEY_VALUE),
    ),
]);
static JSON_KEY_VALUE: Shape = Shape::Message(&[("key", Shape::Text), ("value", Shape::Any)]);
static JSON_ANY_VALUE: [(&str, Shape); 4] = [
    ("stringValue", Shape::Text),
    ("bytesValue", Shape::Text),
    (
        "arrayValue",
        Shape::Message(&[("values", Shape::List(size_of::<AnyValue>(), &Shape::Any))]),
    ),
    (
        "kvlistValue",
        Shape::Message(&[(
            "values",
            Shape::List(size_of::<KeyValue>(), &JSON_KEY_VALUE),
        )]),
    ),
];

#[derive(Default)]
struct Tally {
    /// What the decoded request holds.
    held: usize,
    /// The buffers of the attribute being read.
    buffers: usize,
    /// The most the buffers of one attribute took.
    most: usize,
    /// The longest string `serde_json` unescaped.
    escaped: usize,
}

fn json(body: &[u8]) -> Result<usize, String> {
    let text = std::str::from_utf8(body).map_err(|e| e.to_string())?;
    let mut tally = Tally::default();
    let mut de = serde_json::Deserializer::from_str(text);
    Walk {
        tally: &mut tally,
        shape: &JSON_REQUEST,
        copies: 0,
    }
    .deserialize(&mut de)
    .and_then(|()| de.end())
    .map_err(|e| e.to_string())?;
    // The scratch grows by doubling to fit the longest escaped string, and
    // stays for the whole parse, as `heap::json` says.
    Ok(tally.held + tally.most + 2 * tally.escaped)
}

/// A JSON value walked as serde reads it into `shape`, inside `copies`
/// buffers of the `AnyValue`s that hold it.
struct Walk<'a> {
    tally: &'a mut Tally,
    shape: &'static Shape,
    copies: usize,
}

impl Walk<'_> {
    /// A string of `len` bytes: its text if it is kept, and in each buffer
    /// its copy and the key or value serde reads out of it.
    fn string(&mut self, len: usize, escaped: bool) {
        if escaped {
            self.tally.escaped = self.tally.escaped.max(len);
        }
        if matches!(self.shape, Shape::Text) {
            self.tally.held += text(len);
        }
        self.tally.buffers += self.copies * 2 * text(len);
    }
}

impl<'de> DeserializeSeed<'de> for Walk<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an OTLP trace request")
    }
    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_borrowed_str<E>(mut self, s: &'de str) -> Result<(), E> {
        self.string(s.len(), false);
        Ok(())
    }
    fn visit_str<E>(mut self, s: &str) -> Result<(), E> {
        self.string(s.len(), true);
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let (size, item) = match self.shape {
            Shape::List(size, item) => (*size, *item),
            Shape::Message(_) | Shape::Any => {
                return Err(de::Error::custom("a message given as an array"));
            }
            Shape::Text | Shape::Other => (0, &Shape::Other),
        };
        let mut n = 0;
        while seq
            .next_element_seed(Walk {
                tally: &mut *self.tally,
                shape: item,
                copies: self.copies,
            })?
            .is_some()
        {
            n += 1;
        }
        self.tally.held += list(n, size);
        self.tally.buffers += self.copies * list(n, SLOT);
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let (fields, copies): (&[(&str, Shape)], _) = match self.shape {
            Shape::Message(fields) => (fields, self.copies),
            Shape::Any => (&JSON_ANY_VALUE, self.copies + 1),
            Shape::List(..) | Shape::Text | Shape::Other => (&[], self.copies),
        };
        let mut n = 0;
        while let Some(shape) = map.next_key_seed(Key {
            tally: &mut *self.tally,
            fields,
            copies,
        })? {
            map.next_value_seed(Walk {
                tally: &mut *self.tally,
                shape,
                copies,
            })?;
            n += 1;
        }
        // A buffer holds each entry as a key and a value.
        self.tally.buffers += copies * list(n, 2 * SLOT);
        if matches!(self.shape, Shape::Any) && self.copies == 0 {
            self.tally.most = self.tally.most.max(self.tally.buffers);
            self.tally.buffers = 0;
        }
        Ok(())
    }
}

/// A key of a message, read as serde matches it to a field.
struct Key<'a> {
    tally: &'a mut Tally,
    fields: &'static [(&'static str, Shape)],
    copies: usize,
}

impl Key<'_> {
    fn shape(self, key: &str, escaped: bool) -> &'static Shape {
        Walk {
            tally: self.tally,
            shape: &Shape::Other,
            copies: self.copies,
        }
        .string(key.len(), escaped);
        self.fields
            .iter()
            .find(|(name, _)| *name == key)
            .map_or(&Shape::Other, |(_, shape)| shape)
    }
}

impl<'de> DeserializeSeed<'de> for Key<'_> {
    type Value = &'static Shape;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<&'static Shape, D::Error> {
        d.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Key<'_> {
    type Value = &'static Shape;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a field name")
    }
    fn visit_borrowed_str<E>(self, key: &'de str) -> Result<&'static Shape, E> {
        Ok(self.shape(key, false))
    }
    fn visit_str<E>(self, key: &str) -> Result<&'static Shape, E> {
        Ok(self.shape(key, true))
    }
}
