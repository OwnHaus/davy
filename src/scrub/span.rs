//! Scrubbing spans with a project's rules, as log attributes are scrubbed
//! ("Server-side data scrubbing" in `docs/design.md`). A span's attributes
//! are a flat list of dotted keys, so the walk of an event's JSON does not
//! apply: each key is classed here, with `user.*`, `client.address` and
//! `user_agent.original` personal as an event's `user` is.

use super::{CARD, Meter, PERSONAL, Policy, meter, patterns};
use crate::{
    heap,
    traces::{AttrValue, Span},
};

/// What a span keeps about the client behind a request, personal as an
/// event's `user` is.
const CLIENT: &[&str] = &["client.address", "user_agent.original"];
/// What a span copies from the release and environment, or keeps as ids:
/// structural, so a release `shop@1.2.3` is not read as an e-mail address.
const STRUCTURAL: &[&str] = &[
    "sentry.release",
    "sentry.environment",
    "sentry.segment.id",
    "sentry.sdk.version",
];

impl Policy {
    /// Scrubs spans in place, their names, services and attributes, paying
    /// what they grow with `meter`. A refused payment stops it part way,
    /// and [`Meter::refused`] says so. The attributes of a resource the
    /// segments share are scrubbed once, by [`Policy::resource`].
    pub fn spans(&self, spans: &mut [Span], meter: &mut Meter<'_>) {
        for span in spans {
            let scrubbed = patterns::scrub(self, &mut span.name, meter)
                && span
                    .service
                    .as_mut()
                    .is_none_or(|service| patterns::scrub(self, service, meter))
                && span
                    .attributes
                    .iter_mut()
                    .all(|(key, value)| self.attribute(key, value, meter))
                && self.rename(&mut span.attributes, meter);
            if !scrubbed {
                return;
            }
        }
    }

    /// Scrubs one attribute of an OTLP resource, given as `resource.<k>`,
    /// as a span's own. Unmetered: the resource is cut to the limits again
    /// after it, and its batch weighs it then.
    pub fn resource(&self, key: &str, value: &mut AttrValue) {
        let key = key.strip_prefix("resource.").unwrap_or(key);
        self.attribute(key, value, &mut Meter::unmetered());
    }

    /// The marker every string of the attribute under `key` becomes.
    fn span_class(&self, key: &str) -> Option<&'static str> {
        if let Some(field) = key.strip_prefix("user.") {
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
