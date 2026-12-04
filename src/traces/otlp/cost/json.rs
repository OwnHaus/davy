//! The JSON walk: a body priced at what serde builds from it.

use super::Tally;
use crate::heap::text;
use opentelemetry_proto::tonic::{
    common::v1::{AnyValue, EntityRef, KeyValue},
    trace::v1::{
        ResourceSpans, ScopeSpans, Span,
        span::{Event, Link},
    },
};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;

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

pub(super) fn json(body: &[u8]) -> Result<Tally, String> {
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
                self.tally.span();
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
