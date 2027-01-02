//! Scrubbing spans with a project's rules, as log attributes are scrubbed
//! ("Server-side data scrubbing" in `docs/design.md`). A span's attributes
//! are a flat list of dotted keys, so the walk of an event's JSON does not
//! apply: each key is classed here, with `user.*`, `enduser.*`, the
//! client's address and its user agent personal as an event's `user` is.

use super::{CARD, Meter, PERSONAL, Policy, meter, patterns};
use crate::{
    heap,
    traces::{AttrValue, List, Span},
};

/// What a span keeps about the client behind a request, personal as an
/// event's `user` is, under the names of current OTel conventions and of
/// the older ones many agents still send.
const CLIENT: &[&str] = &[
    "client.address",
    "user_agent.original",
    "http.client_ip",
    "http.user_agent",
];
/// The prefixes of the attributes OTel conventions name a user by: `user.*`
/// now, `enduser.*` before. Their `id` and `name` are personal, as an
/// event's `user.id` is; a `user.hash` or `enduser.pseudo.id`, which the
/// conventions give for a pseudonym, and roles are not.
const USER: &[&str] = &["user.", "enduser."];
/// What a span copies from the release and environment, or keeps as ids:
/// structural, so a release `shop@1.2.3` is not read as an e-mail address.
const STRUCTURAL: &[&str] = &[
    "sentry.release",
    "sentry.environment",
    "sentry.segment.id",
    "sentry.sdk.version",
];

impl Policy {
    /// Scrubs spans in place, their names, ops, services and attributes,
    /// paying what they grow with `meter`. A refused payment stops it part
    /// way, and [`Meter::refused`] says so. The attributes of a resource
    /// the segments share, and those of an OTLP span's events and links,
    /// are scrubbed as they are read, by [`Policy::unmetered`]: the
    /// `events` and `links` Davy keeps them in are JSON text, which the
    /// patterns would break, so they are skipped here.
    pub fn spans(&self, spans: &mut [Span], meter: &mut Meter<'_>) {
        let text = |text: &mut Option<String>, meter: &mut Meter<'_>| {
            text.as_mut()
                .is_none_or(|text| patterns::scrub(self, text, meter))
        };
        for span in spans {
            let scrubbed = patterns::scrub(self, &mut span.name, meter)
                && text(&mut span.op, meter)
                && text(&mut span.service, meter)
                && span
                    .attributes
                    .iter_mut()
                    .filter(|(key, _)| !List::is_key(key))
                    .all(|(key, value)| self.attribute(key, value, meter))
                && self.rename(&mut span.attributes, meter);
            if !scrubbed {
                return;
            }
        }
    }

    /// Scrubs one value `otlp::parse` gives as it reads a request, as a
    /// span's own attribute: an attribute of a resource, as
    /// `resource.<k>`, or a value of an event or a link, by its key, the
    /// dotted path of the keys above it in a key-value list. Unmetered:
    /// each value is cut to the limits before and after it, and the batch
    /// weighs what it keeps.
    pub fn unmetered(&self, key: &str, value: &mut AttrValue) {
        let key = key.strip_prefix("resource.").unwrap_or(key);
        self.attribute(key, value, &mut Meter::unmetered());
    }

    /// Scrubs the value of a metric attribute the identity rule keeps as
    /// sent, such as a release or a host: by the key classes and extra
    /// keys, and of the secrets no release or host looks like, see
    /// `patterns::identity`; not by the e-mail, IP address and card
    /// patterns a release such as `shop@1.2.3` or a host id can look
    /// like, a bare `sk-` key a host such as `sk-prod-database-01` does,
    /// or `key: value` a release such as `auth-service:1.4.2` does.
    /// Unmetered, as [`Policy::unmetered`] is.
    pub fn structural(&self, key: &str, value: &mut AttrValue) {
        let meter = &mut Meter::unmetered();
        match self.span_class(key) {
            Some(marker) => {
                self.mark(value, marker, meter);
            }
            None => {
                if let AttrValue::Str(text) = value {
                    patterns::identity(self, text, meter);
                }
            }
        }
    }

    /// The marker an attribute's key becomes when it holds a value the
    /// patterns remove, as a span's keys are renamed, or None.
    pub fn key_marker(&self, key: &str) -> Option<&'static str> {
        patterns::key_marker(self, key)
    }

    /// The marker every string of the attribute under `key` becomes.
    fn span_class(&self, key: &str) -> Option<&'static str> {
        if let Some(field) = USER.iter().find_map(|p| key.strip_prefix(p)) {
            return self.class(field, true);
        }
        if self.personal && CLIENT.contains(&key) {
            return Some(PERSONAL);
        }
        self.class(key, false)
    }

    /// False when the meter refused to pay.
    fn attribute(&self, key: &str, value: &mut AttrValue, meter: &mut Meter<'_>) -> bool {
        match self.span_class(key) {
            Some(marker) => self.mark(value, marker, meter),
            None if STRUCTURAL.contains(&key) => match value {
                AttrValue::Str(text) => patterns::field(self, text, meter),
                _ => true,
            },
            None => self.free(value, meter),
        }
    }

    /// Scrubs a value as free text: its strings by the patterns, and a
    /// number that is a card number to [`CARD`].
    fn free(&self, value: &mut AttrValue, meter: &mut Meter<'_>) -> bool {
        match value {
            AttrValue::Str(text) => patterns::scrub(self, text, meter),
            AttrValue::Array(values) => values.iter_mut().all(|v| self.free(v, meter)),
            AttrValue::Int(_) | AttrValue::Float(_) if self.cards && card(value) => {
                if !meter.grow(heap::text(CARD.len())) {
                    return false;
                }
                *value = AttrValue::Str(CARD.to_owned());
                true
            }
            AttrValue::Int(_) | AttrValue::Float(_) | AttrValue::Bool(_) => true,
        }
    }

    /// Replaces every string of `value` with `marker`. A number stays, as
    /// it does in an event, unless it is a card number.
    fn mark(&self, value: &mut AttrValue, marker: &'static str, meter: &mut Meter<'_>) -> bool {
        match value {
            AttrValue::Str(text) => meter::set(text, marker, meter),
            AttrValue::Array(values) => values.iter_mut().all(|v| self.mark(v, marker, meter)),
            AttrValue::Int(_) | AttrValue::Float(_) | AttrValue::Bool(_) => self.free(value, meter),
        }
    }

    /// Renames keys that hold a value the patterns remove, to its marker,
    /// as an object's keys are renamed. A key the span holds already gets
    /// a counter: `[Filtered: email] 2`.
    fn rename(&self, attributes: &mut [(String, AttrValue)], meter: &mut Meter<'_>) -> bool {
        for i in 0..attributes.len() {
            let Some(marker) = patterns::key_marker(self, &attributes[i].0) else {
                continue;
            };
            let mut n = 1;
            let mut key = marker.to_owned();
            while attributes.iter().any(|(k, _)| *k == key) {
                n += 1;
                key = format!("{marker} {n}");
            }
            if !meter.grow(heap::text(key.len())) {
                return false;
            }
            meter.shrink(heap::text(attributes[i].0.capacity()));
            attributes[i].0 = key;
        }
        true
    }
}

/// Whether a number is a card number, as one in an event's JSON is.
fn card(value: &AttrValue) -> bool {
    let number = match value {
        AttrValue::Int(n) => serde_json::Number::from(*n),
        AttrValue::Float(f) => match serde_json::Number::from_f64(*f) {
            Some(n) => n,
            None => return false,
        },
        _ => return false,
    };
    patterns::is_card_number(&number)
}

#[cfg(test)]
#[path = "span_tests.rs"]
mod tests;
