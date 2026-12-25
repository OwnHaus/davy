//! The limits a metric point meets before it is queued. Each refuses the
//! point as `davy_invalid` with its reason in words, except a long value,
//! which is cut so it still counts under one series. See "Limits" under
//! "Series" in docs/design.md.

use std::fmt;

/// Bytes of a metric name, OpenTelemetry's limit for an instrument name.
pub const MAX_NAME: usize = 255;
/// Bytes of a unit.
pub const MAX_UNIT: usize = 63;
/// Attributes of a series, after the dropped ones.
pub const MAX_ATTRIBUTES: usize = 32;
/// Bytes of an attribute key.
pub const MAX_KEY: usize = 128;
/// Bytes of an attribute value; a longer one is cut and ends in `…`.
pub const MAX_VALUE: usize = 256;
/// Bytes of a series key in its canonical encoding.
pub const MAX_SERIES_KEY: usize = 4096;
/// Explicit bounds of one histogram point.
pub const MAX_BOUNDS: usize = 128;

const ELLIPSIS: &str = "…";

/// Why a point is refused as `davy_invalid`, in the words OTLP's
/// `partial_success` carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid(pub String);

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Invalid {}

fn refuse<T>(reason: String) -> Result<T, Invalid> {
    Err(Invalid(reason))
}

/// A metric name: 1 to 255 bytes, an ASCII letter first, then letters,
/// digits, `_`, `.`, `-` and `/`. Anything else is refused, never
/// rewritten, so no one searches for a name Davy made up.
pub fn name(name: &str) -> Result<&str, Invalid> {
    if name.is_empty() {
        return refuse("metric name is empty".into());
    }
    if name.len() > MAX_NAME {
        return refuse(format!(
            "metric name is {} bytes, at most {MAX_NAME}",
            name.len()
        ));
    }
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return refuse("metric name must start with a letter".into());
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/');
    if let Some(c) = name.chars().find(|&c| !allowed(c)) {
        return refuse(format!(
            "metric name holds {c:?}; letters, digits, _ . - and / are allowed"
        ));
    }
    Ok(name)
}

/// A unit: at most 63 printable ASCII bytes. The empty unit is no unit.
pub fn unit(unit: &str) -> Result<&str, Invalid> {
    if unit.len() > MAX_UNIT {
        return refuse(format!("unit is {} bytes, at most {MAX_UNIT}", unit.len()));
    }
    if !unit.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return refuse("unit must be printable ASCII".into());
    }
    Ok(unit)
}

/// An attribute key: 1 to 128 bytes.
pub fn key(key: &str) -> Result<&str, Invalid> {
    if key.is_empty() {
        return refuse("attribute key is empty".into());
    }
    if key.len() > MAX_KEY {
        return refuse(format!(
            "attribute key is {} bytes, at most {MAX_KEY}",
            key.len()
        ));
    }
    Ok(key)
}

/// The count of a series' attributes after the dropped ones.
pub fn attributes(count: usize) -> Result<usize, Invalid> {
    if count > MAX_ATTRIBUTES {
        return refuse(format!("{count} attributes, at most {MAX_ATTRIBUTES}"));
    }
    Ok(count)
}

/// The length of a series key's canonical encoding.
pub fn series_key(len: usize) -> Result<usize, Invalid> {
    if len > MAX_SERIES_KEY {
        return refuse(format!(
            "series key is {len} bytes, at most {MAX_SERIES_KEY}"
        ));
    }
    Ok(len)
}

/// A value of a point, a sum, a min or a max: finite.
pub fn finite(value: f64) -> Result<f64, Invalid> {
    if value.is_finite() {
        Ok(value)
    } else {
        refuse(format!("value {value} is not finite"))
    }
}

/// Explicit bounds: at most 128, finite and increasing.
pub fn bounds(bounds: &[f64]) -> Result<&[f64], Invalid> {
    if bounds.len() > MAX_BOUNDS {
        return refuse(format!(
            "{} histogram bounds, at most {MAX_BOUNDS}",
            bounds.len()
        ));
    }
    if let Some(b) = bounds.iter().find(|b| !b.is_finite()) {
        return refuse(format!("histogram bound {b} is not finite"));
    }
    for pair in bounds.windows(2) {
        if let &[a, b] = pair
            && a >= b
        {
            return refuse(format!(
                "histogram bounds must increase, {a} is followed by {b}"
            ));
        }
    }
    Ok(bounds)
}

/// `value` cut to [`MAX_VALUE`] bytes on a character boundary, ending in
/// `…` when it was cut, so a long value still counts under one series.
pub fn cut(mut value: String) -> String {
    if value.len() <= MAX_VALUE {
        return value;
    }
    let keep = value.floor_char_boundary(MAX_VALUE - ELLIPSIS.len());
    value.truncate(keep);
    value.push_str(ELLIPSIS);
    value
}

/// `value` as the head of a longer text: cut to the limit as [`cut`]
/// cuts it, and ending in the ellipsis even when the head is shorter, so
/// a value read only over its window never looks whole.
pub fn cut_head(mut value: String) -> String {
    let keep = value.floor_char_boundary(MAX_VALUE - ELLIPSIS.len());
    value.truncate(keep);
    value.push_str(ELLIPSIS);
    value
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
