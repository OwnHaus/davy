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

use super::super::{FIXED, MAX_SPANS, SLOT as SPAN_SLOT, charge as charge_bytes, too_many_spans};
use crate::{
    heap::text,
    logs::otlp::{Encoding, Field, KEY_VALUE, RESOURCE, SCOPE},
};
use opentelemetry_proto::tonic::{
    common::v1::{AnyValue, KeyValue, any_value::Value as V},
    trace::v1::{
        ResourceSpans, ScopeSpans, Span,
        span::{Event, Link},
    },
};
use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};

use std::fmt;

mod json;
use json::json;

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
    /// The spans the request holds, at most [`MAX_SPANS`].
    pub spans: usize,
}

/// Why a request has no price.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unpriced {
    /// The body does not hold the messages it reads.
    Bad(String),
    /// It holds this many spans, more than [`MAX_SPANS`], so it is refused
    /// whole before it is decoded. The walk counts them all, so the
    /// refusal counts each.
    TooMany(usize),
}

impl fmt::Display for Unpriced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bad(why) => f.write_str(why),
            Self::TooMany(_) => f.write_str(&too_many_spans()),
        }
    }
}

impl From<Unpriced> for String {
    fn from(unpriced: Unpriced) -> Self {
        unpriced.to_string()
    }
}

impl From<String> for Unpriced {
    fn from(why: String) -> Self {
        Self::Bad(why)
    }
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
pub fn price(body: &[u8], encoding: Encoding) -> Result<Price, Unpriced> {
    let tally = match encoding {
        Encoding::Json => json(body)?,
        Encoding::Protobuf => {
            let mut tally = Tally::default();
            entry(body, &REQUEST, 0, &mut tally)?;
            tally
        }
    };
    if tally.spans > MAX_SPANS {
        return Err(Unpriced::TooMany(tally.spans));
    }
    let decoded = tally.decoded();
    let room = tally.spans.saturating_mul(PER_SPAN);
    let floor = charge_bytes(body.len()).saturating_sub(decoded.saturating_add(FIXED));
    Ok(Price {
        decoded,
        room: room.max(floor),
        spans: tally.spans,
    })
}

/// The room a span is given beyond the strings and lists it moves out of
/// the decoded request: its slot, and that again for what it copies from
/// its resource and scope, the attributes Davy adds, and the rounding of
/// its strings. A segment shares its resource's attributes, which the
/// batch counts once, in the room their decoded list gives back.
/// `tests/span_heap` keeps every span of each shape SDKs and the Collector
/// send with this room; a bare span under the resource and scope the OTel
/// JS SDK sends takes about two slots.
pub const PER_SPAN: usize = 2 * SPAN_SLOT;

/// What the span budget is charged for `body`, [`Price::charge`].
pub fn charge(body: &[u8], encoding: Encoding) -> Result<usize, Unpriced> {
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
    /// The spans, so a request of too many is refused before it is
    /// decoded. The walk counts past [`MAX_SPANS`], as its memory does not
    /// grow with them, so the refusal counts every span.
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

    fn span(&mut self) {
        self.spans += 1;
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
                    tally.span();
                }
                entry(inner, sub, depth + 1, tally)?;
            }
            // No span field holds repeated numbers.
            Field::Numbers(_) => {}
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
                Field::Text | Field::One(_) | Field::Numbers(_) => {}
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
