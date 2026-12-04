//! What an OTLP trace request is charged, found without decoding it.
//!
//! Protobuf is walked by its tags. JSON is walked by its field names and
//! priced at what serde builds from it: the messages, the scratch
//! `serde_json` unescapes into, and the buffers of an `AnyValue`.
//! `opentelemetry-proto` reads an `AnyValue` through `#[serde(flatten)]`,
//! which first copies the object into a buffer of its own, and an
//! `AnyValue` inside it copies its part again. The first copy grows one
//! entry at a time, so while it grows its old room sits beside its new
//! one; the copies after it know their length. The buffers go once the
//! attribute is built, so a request holds those of one attribute at a
//! time, and the walk adds the largest.
//!
//! A list is priced at the room a `Vec` grown one entry at a time keeps,
//! the next power of two of its length, and the walk adds the one growth
//! that holds the most at once: the old room of the largest list beside
//! its new one, or the copy prost reads the longest string through. Only
//! one list grows at a time, because an entry is pushed once it is whole.
//! prost merges every occurrence of a message field into the one it holds,
//! so a list inside it grows across occurrences: the walk counts a list
//! by the message it ends up in, not by the occurrence that sent it.
//!
//! The generic price of JSON, [`crate::heap::json`], counts every object
//! as a tree that stays: about 50 times the bytes of what SDKs send, more
//! than the span budget holds for a request of 1.5 MB.

use super::super::{FIXED, MAX_SPANS, SLOT as SPAN_SLOT, charge as charge_bytes};
use crate::{
    heap::text,
    logs::otlp::{Encoding, Field, KEY_VALUE, RESOURCE, SCOPE},
};
use opentelemetry_proto::tonic::{
    common::v1::{AnyValue, EntityRef, KeyValue, any_value::Value as V},
    trace::v1::{
        ResourceSpans, ScopeSpans, Span,
        span::{Event, Link},
    },
};
use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;

/// What an OTLP request is charged, found by walking it without decoding
/// it. [`super::parse`] takes it, so the body is walked once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Price {
    /// The heap the decoded request takes. It stays until the last span is
    /// moved out of it.
    pub decoded: usize,
    /// The room [`super::parse`] gives the request's [`super::Batch`]
    /// beyond what every batch has: what its spans may add beyond the
    /// strings they move out of the decoded request.
    pub room: usize,
}

impl Price {
    /// What the span budget is charged: the decoded request, the room, and
    /// [`FIXED`], which holds the room every batch has and [`SCRATCH`] for
    /// the span being built. Never less than [`super::super::charge`] of
    /// the body's bytes, which the budget is charged before the walk, so
    /// the walk itself is covered.
    pub fn charge(self) -> usize {
        self.decoded.saturating_add(FIXED).saturating_add(self.room)
    }
}

/// The price of `body`. Errs where the body does not hold the messages it
/// reads, where JSON gives a message as an array, which serde would read
/// by field order and OTLP never sends, and where it holds more than
/// [`MAX_SPANS`] spans, which is refused whole before it is decoded.
pub fn price(body: &[u8], encoding: Encoding) -> Result<Price, String> {
    let tally = match encoding {
        Encoding::Json => json(body)?,
        Encoding::Protobuf => {
            let mut tally = Tally::default();
            entry(body, &REQUEST, 0, &mut tally)?;
            tally
        }
    };
    let decoded = tally.decoded();
    let room = tally.spans.saturating_mul(PER_SPAN);
    let floor = charge_bytes(body.len()).saturating_sub(decoded.saturating_add(FIXED));
    Ok(Price {
        decoded,
        room: room.max(floor),
    })
}

/// The room a span is given beyond the strings and lists it moves out of
/// the decoded request: its slot, and twice that for what it copies from
/// its resource and scope, the attributes Davy adds, and the rounding of
/// its strings. A segment shares its resource's attributes, which the
/// batch counts once, in the room their decoded list gives back. Measured by `tests/span_heap`, a bare span under the
/// resource and scope the OTel JS SDK sends takes about two slots.
pub const PER_SPAN: usize = 3 * SPAN_SLOT;

/// What the span budget is charged for `body`, [`Price::charge`].
pub fn charge(body: &[u8], encoding: Encoding) -> Result<usize, String> {
    price(body, encoding).map(Price::charge)
}

/// The heap a decoded span holds behind it, in its strings and lists. It is
/// exact, where the batch rounds a span's heap up, so a span never gives
/// its batch more room than it gave up.
pub(in crate::traces) fn held(span: &Span) -> usize {
    let events = span
        .events
        .iter()
        .map(|e| e.name.capacity() + pairs(&e.attributes));
    let links = span.links.iter().map(|l| {
        l.trace_id.capacity()
            + l.span_id.capacity()
            + l.trace_state.capacity()
            + pairs(&l.attributes)
    });
    span.trace_id.capacity()
        + span.span_id.capacity()
        + span.trace_state.capacity()
        + span.parent_span_id.capacity()
        + span.name.capacity()
        + pairs(&span.attributes)
        + span.events.capacity() * size_of::<Event>()
        + events.sum::<usize>()
        + span.links.capacity() * size_of::<Link>()
        + links.sum::<usize>()
        + span.status.as_ref().map_or(0, |s| s.message.capacity())
}

pub(in crate::traces) fn pairs(kvs: &Vec<KeyValue>) -> usize {
    kvs.capacity() * size_of::<KeyValue>()
        + kvs
            .iter()
            .map(|kv| kv.key.capacity() + kv.value.as_ref().map_or(0, any))
            .sum::<usize>()
}

fn any(v: &AnyValue) -> usize {
    match &v.value {
        Some(V::StringValue(s)) => s.capacity(),
        Some(V::BytesValue(b)) => b.capacity(),
        Some(V::ArrayValue(a)) => {
            a.values.capacity() * size_of::<AnyValue>() + a.values.iter().map(any).sum::<usize>()
        }
        Some(V::KvlistValue(l)) => pairs(&l.values),
        Some(V::BoolValue(_) | V::IntValue(_) | V::DoubleValue(_) | V::StringValueStrindex(_))
        | None => 0,
    }
}

/// What a walk adds up.
#[derive(Default)]
struct Tally {
    /// What the decoded request holds.
    held: usize,
    /// The most one growth holds at once beyond that.
    growth: usize,
    /// The spans, so a request of too many is refused before it is decoded.
    spans: usize,
    /// The buffers of the JSON attribute being read.
    buffers: usize,
    /// The most one buffer of that attribute holds while it grows: serde
    /// pushes what it buffers one entry at a time, so a list's old room
    /// stays beside its new one while it moves.
    spike: usize,
    /// The most the buffers of one JSON attribute took.
    most: usize,
    /// The longest string `serde_json` unescaped.
    escaped: usize,
}

impl Tally {
    fn decoded(&self) -> usize {
        // serde_json's scratch grows by doubling to fit the longest escaped
        // string, and stays for the whole parse, as `heap::json` says.
        self.held + self.growth + self.most + 2 * self.escaped
    }

    /// A string or bytes of `len`, which prost reads through a copy.
    fn string(&mut self, len: usize) {
        self.held += text(len);
        self.growth = self.growth.max(len);
    }

    /// A list of `n` entries of `size`.
    fn list(&mut self, n: usize, size: usize) {
        self.held += room(n) * size;
        self.growth = self.growth.max(room(n) / 2 * size);
    }

    /// `n` entries of `size` in each of `copies` buffers. The first is
    /// grown one push at a time, which the spike holds; serde knows the
    /// length when it copies one buffer into the next.
    fn buffer(&mut self, copies: usize, n: usize, size: usize) {
        self.buffers += copies * room(n) * size;
        if copies > 0 {
            self.spike = self.spike.max(room(n) / 2 * size);
        }
    }

    fn span(&mut self) -> Result<(), String> {
        self.spans += 1;
        if self.spans > MAX_SPANS {
            return Err(format!("more than {MAX_SPANS} spans"));
        }
        Ok(())
    }
}

/// The entries a `Vec` of `n` has room for once grown one push at a time:
/// four at first, then doubled.
fn room(n: usize) -> usize {
    if n == 0 {
        0
    } else {
        n.next_power_of_two().max(4)
    }
}

/// prost refuses messages nested deeper.
const MAX_DEPTH: usize = 100;

/// Walks the fields in `bytes` of a message with `fields`, as prost decodes
/// them.
fn walk(
    mut bytes: &[u8],
    fields: &[(u32, Field)],
    depth: usize,
    tally: &mut Tally,
    merged: &mut Merged,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("message nested too deep".into());
    }
    while !bytes.is_empty() {
        let (tag, wire) = decode_key(&mut bytes).map_err(|e| e.to_string())?;
        let skip = match wire {
            WireType::Varint => {
                decode_varint(&mut bytes).map_err(|e| e.to_string())?;
                0
            }
            WireType::SixtyFourBit => 8,
            WireType::ThirtyTwoBit => 4,
            WireType::LengthDelimited => {
                usize::try_from(decode_varint(&mut bytes).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?
            }
            // No OTLP field is a group, so a group is unknown and skipped,
            // as prost skips it, without allocating.
            WireType::StartGroup => {
                skip_field(wire, tag, &mut bytes, DecodeContext::default())
                    .map_err(|e| e.to_string())?;
                continue;
            }
            WireType::EndGroup => return Err("end of a group that never started".into()),
        };
        let (inner, rest) = bytes.split_at_checked(skip).ok_or("message cut short")?;
        bytes = rest;
        let Some(i) = fields.iter().position(|(t, _)| *t == tag) else {
            continue;
        };
        if wire != WireType::LengthDelimited {
            continue;
        }
        match &fields[i].1 {
            Field::Text => tally.string(inner.len()),
            Field::Texts => {
                merged.entries[i] += 1;
                tally.string(inner.len());
            }
            Field::One(sub) => walk(inner, sub, depth + 1, tally, merged.one(i))?,
            Field::Many(_, sub) | Field::Counted(_, sub) => {
                merged.entries[i] += 1;
                if matches!(fields[i].1, Field::Counted(..)) {
                    tally.span()?;
                }
                entry(inner, sub, depth + 1, tally)?;
            }
        }
    }
    Ok(())
}

/// Walks a message of `fields` that is a whole entry of a list, so its own
/// lists are priced once it is read.
fn entry(
    bytes: &[u8],
    fields: &[(u32, Field)],
    depth: usize,
    tally: &mut Tally,
) -> Result<(), String> {
    let mut merged = Merged::default();
    walk(bytes, fields, depth, tally, &mut merged)?;
    merged.close(fields, tally);
    Ok(())
}

/// How many entries the lists of a message hold once prost has merged
/// every occurrence of it, and so of the messages in its singular fields.
/// A field of a oneof that another variant replaces is still counted,
/// which only charges more.
#[derive(Default)]
struct Merged {
    /// By the position of the field in its table, which no table passes.
    entries: [usize; 16],
    /// The singular message fields read so far, by their position.
    ones: Vec<(usize, Merged)>,
}

impl Merged {
    fn one(&mut self, i: usize) -> &mut Merged {
        let at = if let Some(at) = self.ones.iter().position(|(j, _)| *j == i) {
            at
        } else {
            self.ones.push((i, Merged::default()));
            self.ones.len() - 1
        };
        &mut self.ones[at].1
    }

    /// Prices the lists, now that the message is whole.
    fn close(self, fields: &[(u32, Field)], tally: &mut Tally) {
        for ((_, field), n) in fields.iter().zip(self.entries) {
            match field {
                Field::Many(size, _) | Field::Counted(size, _) => tally.list(n, *size),
                Field::Texts => tally.list(n, size_of::<String>()),
                Field::Text | Field::One(_) => {}
            }
        }
        for (i, merged) in self.ones {
            if let Field::One(sub) = &fields[i].1 {
                merged.close(sub, tally);
            }
        }
    }
}

static REQUEST: [(u32, Field); 1] = [(1, Field::Many(size_of::<ResourceSpans>(), &RESOURCE_SPANS))];
static RESOURCE_SPANS: [(u32, Field); 3] = [
    (1, Field::One(&RESOURCE)),
    (2, Field::Many(size_of::<ScopeSpans>(), &SCOPE_SPANS)),
    (3, Field::Text),
];
static SCOPE_SPANS: [(u32, Field); 3] = [
    (1, Field::One(&SCOPE)),
    (2, Field::Counted(size_of::<Span>(), &SPAN)),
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
    /// The spans of a scope, a list whose entries the walk counts.
    Spans,
    /// An `AnyValue`, read through a buffer.
    Any,
    /// A field that takes no heap, such as a time or a count, though
    /// `serde_json` unescapes it into its scratch when it is a string.
    Other,
    /// A field serde does not know and skips without reading it, unless an
    /// `AnyValue` buffers it.
    Unknown,
}

/// One slot of serde's buffer, which is as large as a JSON value.
const SLOT: usize = size_of::<serde_json::Value>();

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
static JSON_RESOURCE: [(&str, Shape); 3] = [
    ("droppedAttributesCount", Shape::Other),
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
    ("spans", Shape::Spans),
    ("schemaUrl", Shape::Text),
]);
static JSON_SCOPE: [(&str, Shape); 4] = [
    ("droppedAttributesCount", Shape::Other),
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
    (
        "status",
        Shape::Message(&[("message", Shape::Text), ("code", Shape::Other)]),
    ),
    ("flags", Shape::Other),
    ("kind", Shape::Other),
    ("startTimeUnixNano", Shape::Other),
    ("endTimeUnixNano", Shape::Other),
    ("droppedAttributesCount", Shape::Other),
    ("droppedEventsCount", Shape::Other),
    ("droppedLinksCount", Shape::Other),
]);
static JSON_EVENT: Shape = Shape::Message(&[
    ("timeUnixNano", Shape::Other),
    ("droppedAttributesCount", Shape::Other),
    ("name", Shape::Text),
    (
        "attributes",
        Shape::List(size_of::<KeyValue>(), &JSON_KEY_VALUE),
    ),
]);
static JSON_LINK: Shape = Shape::Message(&[
    ("flags", Shape::Other),
    ("droppedAttributesCount", Shape::Other),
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

fn json(body: &[u8]) -> Result<Tally, String> {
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
    Ok(tally)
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
        // What serde skips is not unescaped and takes nothing, unless an
        // `AnyValue` buffers it.
        if matches!(self.shape, Shape::Unknown) && self.copies == 0 {
            return d.deserialize_ignored_any(IgnoredAny).map(|_| ());
        }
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
            Shape::Spans => (size_of::<Span>(), &JSON_SPAN),
            Shape::Message(_) | Shape::Any => {
                return Err(de::Error::custom("a message given as an array"));
            }
            Shape::Text | Shape::Other | Shape::Unknown => (0, &Shape::Other),
        };
        let spans = matches!(self.shape, Shape::Spans);
        let mut n = 0;
        while seq
            .next_element_seed(Walk {
                tally: &mut *self.tally,
                shape: item,
                copies: self.copies,
            })?
            .is_some()
        {
            if spans {
                self.tally.span().map_err(de::Error::custom)?;
            }
            n += 1;
        }
        if size > 0 {
            self.tally.list(n, size);
        }
        self.tally.buffer(self.copies, n, SLOT);
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let (fields, copies): (&[(&str, Shape)], _) = match self.shape {
            Shape::Message(fields) => (fields, self.copies),
            Shape::Any => (&JSON_ANY_VALUE, self.copies + 1),
            Shape::List(..) | Shape::Spans | Shape::Text | Shape::Other | Shape::Unknown => {
                (&[], self.copies)
            }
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
        self.tally.buffer(copies, n, 2 * SLOT);
        if matches!(self.shape, Shape::Any) && self.copies == 0 {
            let most = self.tally.buffers + self.tally.spike;
            self.tally.most = self.tally.most.max(most);
            self.tally.buffers = 0;
            self.tally.spike = 0;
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
            .map_or(&Shape::Unknown, |(_, shape)| shape)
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
