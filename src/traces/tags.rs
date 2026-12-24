//! A span's release and environment as the day index and the cold frame
//! hold them in their own fields. One function per field feeds the
//! writer, the cold conversion and every read of a day or block without
//! the fields, so none can disagree on a value. See "Release and
//! environment as span fast fields" in docs/design.md.

use crate::logs::store::aggregate::{attribute, cut};
use serde_json::Value;
use std::borrow::Cow;

/// The attribute a span's release is in.
pub const RELEASE_KEY: &str = "sentry.release";
/// The attribute a span's environment is in.
pub const ENVIRONMENT_KEY: &str = "sentry.environment";

/// The release of a span with the merged span and resource `attributes`,
/// as `span_stats` by `attributes.sentry.release` groups it: a string as
/// it is, another value as its JSON text, cut to
/// [`MAX_VALUE_CHARS`](crate::logs::store::aggregate::MAX_VALUE_CHARS)
/// characters, never trimmed or folded. `None` when absent or null.
pub fn release(attributes: &Value) -> Option<Cow<'_, str>> {
    value(attributes, RELEASE_KEY)
}

/// The environment of a span, as [`release`] reads the release.
pub fn environment(attributes: &Value) -> Option<Cow<'_, str>> {
    value(attributes, ENVIRONMENT_KEY)
}

fn value<'v>(attributes: &'v Value, path: &str) -> Option<Cow<'v, str>> {
    attribute(attributes, path).map(shortened)
}

/// `text` cut as [`cut`] cuts it, an owned one in place.
fn shortened(text: Cow<'_, str>) -> Cow<'_, str> {
    match text {
        Cow::Borrowed(s) => Cow::Borrowed(cut(s)),
        Cow::Owned(mut s) => {
            s.truncate(cut(&s).len());
            Cow::Owned(s)
        }
    }
}

#[cfg(test)]
#[path = "tags_tests.rs"]
mod tests;
