//! What the Sentry adapters read JSON with: borrowed keys and values that
//! are parsed only when a span keeps them, so a span costs its strings and
//! not a tree of the input.
//!
//! The values are slices found by a scanner of its own, not serde_json's
//! `RawValue`: that feature makes every `Value` parse treat serde_json's
//! private key as a nested document, which `fix(http)` 307b566 took out.

use super::{
    AttrValue, MAX_ATTRIBUTES, MAX_TEXT, WireTime,
    attrs::{ITEM, item_weight},
    timestamp,
};
use std::borrow::Cow;

/// How many levels arrays and objects may nest, as many as serde_json
/// reads into a `Value`.
const MAX_DEPTH: usize = 127;

/// One JSON value as its text, borrowed from the input. Only [`parse`] and
/// the readers of an object or array make one, so it always holds one
/// whole, valid value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Raw<'a>(&'a str);

impl<'a> Raw<'a> {
    pub fn get(self) -> &'a str {
        self.0
    }
}

/// `json` as one value with only whitespace around it. None when it is not
/// UTF-8, not JSON, or nests deeper than [`MAX_DEPTH`].
pub fn parse(json: &[u8]) -> Option<Raw<'_>> {
    let s = std::str::from_utf8(json).ok()?;
    let b = s.as_bytes();
    let start = skip_ws(b, 0);
    let end = value_end(b, start, MAX_DEPTH)?;
    (skip_ws(b, end) == b.len()).then(|| Raw(&s[start..end]))
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while matches!(b.get(i), Some(b' ' | b'\n' | b'\r' | b'\t')) {
        i += 1;
    }
    i
}

/// Where the value that starts at `i` ends, or None when none does.
fn value_end(b: &[u8], i: usize, depth: usize) -> Option<usize> {
    match *b.get(i)? {
        b'"' => string_end(b, i),
        b'{' => members_end(b, i, depth.checked_sub(1)?, b'}'),
        b'[' => members_end(b, i, depth.checked_sub(1)?, b']'),
        b't' => literal_end(b, i, b"true"),
        b'f' => literal_end(b, i, b"false"),
        b'n' => literal_end(b, i, b"null"),
        _ => number_end(b, i),
    }
}

/// The end of the object or array that opens at `i` and closes with
/// `close`. An object's members are a key, a colon and a value.
fn members_end(b: &[u8], i: usize, depth: usize, close: u8) -> Option<usize> {
    let mut j = skip_ws(b, i + 1);
    if b.get(j) == Some(&close) {
        return Some(j + 1);
    }
    loop {
        if close == b'}' {
            if b.get(j) != Some(&b'"') {
                return None;
            }
            j = skip_ws(b, string_end(b, j)?);
            if b.get(j) != Some(&b':') {
                return None;
            }
            j = skip_ws(b, j + 1);
        }
        j = skip_ws(b, value_end(b, j, depth)?);
        match b.get(j) {
            Some(b',') => j = skip_ws(b, j + 1),
            Some(c) if *c == close => return Some(j + 1),
            _ => return None,
        }
    }
}

/// The end of the string that opens at `i`. JSON allows no control
/// character in a string and only its own escapes.
fn string_end(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    loop {
        match *b.get(j)? {
            b'"' => return Some(j + 1),
            b'\\' => match *b.get(j + 1)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => j += 2,
                b'u' if b.get(j + 2..j + 6)?.iter().all(u8::is_ascii_hexdigit) => j += 6,
                _ => return None,
            },
            0..0x20 => return None,
            _ => j += 1,
        }
    }
}

fn literal_end(b: &[u8], i: usize, literal: &[u8]) -> Option<usize> {
    let end = i + literal.len();
    (b.get(i..end)? == literal).then_some(end)
}

/// The end of a JSON number: `-? (0 | [1-9][0-9]*) (.[0-9]+)? ([eE][+-]?[0-9]+)?`.
fn number_end(b: &[u8], i: usize) -> Option<usize> {
    let digits = |j: usize| j + b[j..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut j = i + usize::from(b.get(i) == Some(&b'-'));
    match b.get(j)? {
        b'0' => j += 1,
        b'1'..=b'9' => j = digits(j),
        _ => return None,
    }
    if b.get(j) == Some(&b'.') {
        let end = digits(j + 1);
        j = (end > j + 1).then_some(end)?;
    }
    if matches!(b.get(j), Some(b'e' | b'E')) {
        let sign = j + 1 + usize::from(matches!(b.get(j + 1), Some(b'+' | b'-')));
        let end = digits(sign);
        j = (end > sign).then_some(end)?;
    }
    Some(j)
}

/// The members of an object, in order. Empty when `raw` is not an object.
pub fn entries(raw: Raw<'_>) -> Entries<'_> {
    let s = if raw.0.starts_with('{') { raw.0 } else { "" };
    Entries { s, i: 1 }
}

pub struct Entries<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> Iterator for Entries<'a> {
    type Item = (Cow<'a, str>, Raw<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        let b = self.s.as_bytes();
        let k = skip_ws(b, self.i);
        if b.get(k) != Some(&b'"') {
            return None;
        }
        let k_end = string_end(b, k)?;
        let v = skip_ws(b, skip_ws(b, k_end) + 1);
        let v_end = value_end(b, v, MAX_DEPTH)?;
        self.i = skip_ws(b, v_end) + 1;
        Some((text(Raw(&self.s[k..k_end]))?, Raw(&self.s[v..v_end])))
    }
}

/// The items of an array, in order. Empty when `raw` is not an array.
pub fn elements(raw: Raw<'_>) -> Elements<'_> {
    let s = if raw.0.starts_with('[') { raw.0 } else { "" };
    Elements { s, i: 1 }
}

pub struct Elements<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> Iterator for Elements<'a> {
    type Item = Raw<'a>;
    fn next(&mut self) -> Option<Raw<'a>> {
        let b = self.s.as_bytes();
        let v = skip_ws(b, self.i);
        if matches!(b.get(v), None | Some(b']')) {
            return None;
        }
        let v_end = value_end(b, v, MAX_DEPTH)?;
        self.i = skip_ws(b, v_end) + 1;
        Some(Raw(&self.s[v..v_end]))
    }
}

/// The first value of each of `names` in an object. None when `raw` is not
/// an object.
pub fn pick<'a, const N: usize>(raw: Raw<'a>, names: [&str; N]) -> Option<[Option<Raw<'a>>; N]> {
    if !raw.0.starts_with('{') {
        return None;
    }
    let mut found = [None; N];
    for (key, value) in entries(raw) {
        if let Some(i) = names.iter().position(|n| *n == key)
            && found[i].is_none()
        {
            found[i] = Some(value);
        }
    }
    Some(found)
}

/// A JSON object's fields as borrowed keys and unparsed values. It holds
/// at most [`MAX_ATTRIBUTES`] of them, more than a span keeps, and counts
/// the rest in `extra`, so a huge object costs no more than a full span.
#[derive(Debug, Default)]
pub struct Fields<'a> {
    pub entries: Vec<(Cow<'a, str>, Raw<'a>)>,
    pub extra: u64,
}

/// The fields of an object. Empty when `raw` is absent or not an object.
pub fn fields(raw: Option<Raw<'_>>) -> Fields<'_> {
    let mut fields = Fields::default();
    for entry in raw.into_iter().flat_map(entries) {
        if fields.entries.len() < MAX_ATTRIBUTES {
            fields.entries.push(entry);
        } else {
            fields.extra += 1;
        }
    }
    fields
}

/// A string value as its text, borrowed unless it holds an escape. None
/// for another type.
///
/// An escaped string is unescaped only until it is longer than
/// [`MAX_TEXT`], the most any reader keeps, so a huge one costs a kept
/// string and not its whole length; the text it gives is still long
/// enough for [`bounded`] and the limits to see that it is over. A lone
/// surrogate escape, which JSON allows and UTF-8 cannot hold, becomes
/// U+FFFD, so a key or value that holds one is kept and not lost.
pub fn text(raw: Raw<'_>) -> Option<Cow<'_, str>> {
    let inner = raw.0.strip_prefix('"')?.strip_suffix('"')?;
    if inner.contains('\\') {
        Some(Cow::Owned(unescape(inner, MAX_TEXT)))
    } else {
        Some(Cow::Borrowed(inner))
    }
}

/// The text of the escaped string `s` that the scanner found, unescaped
/// until it is over `max` bytes.
fn unescape(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max + 4));
    let mut rest = s;
    while out.len() <= max {
        let (plain, escaped) = rest.split_once('\\').unwrap_or((rest, ""));
        let room = max + 1 - out.len();
        out.push_str(&plain[..plain.ceil_char_boundary(room)]);
        if escaped.is_empty() || out.len() > max {
            break;
        }
        let (c, len) = escape(escaped);
        out.push(c);
        rest = escaped.get(len..).unwrap_or_default();
    }
    out
}

/// The character the escape at the start of `s`, just after its
/// backslash, stands for, and how many bytes it takes.
fn escape(s: &str) -> (char, usize) {
    let code = |at: usize| {
        s.get(at..at + 4)
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .unwrap_or(0xfffd)
    };
    match s.as_bytes().first() {
        Some(b'b') => ('\u{8}', 1),
        Some(b'f') => ('\u{c}', 1),
        Some(b'n') => ('\n', 1),
        Some(b'r') => ('\r', 1),
        Some(b't') => ('\t', 1),
        Some(b'u') => {
            let high = code(1);
            if (0xd800..0xdc00).contains(&high) && s.get(5..7) == Some("\\u") {
                let low = code(7);
                if (0xdc00..0xe000).contains(&low) {
                    let c = 0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00);
                    return (char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER), 11);
                }
            }
            (
                char::from_u32(high).unwrap_or(char::REPLACEMENT_CHARACTER),
                5,
            )
        }
        Some(&c) => (char::from(c), 1),
        None => (char::REPLACEMENT_CHARACTER, 0),
    }
}

/// A Sentry timestamp, float seconds or RFC 3339, as Unix nanoseconds.
/// None for anything else.
pub fn time(raw: Raw<'_>) -> Option<i64> {
    match text(raw) {
        Some(s) => timestamp(WireTime::Text(&s)),
        None => timestamp(WireTime::Seconds(raw.0.parse().ok()?)),
    }
}

/// A copy of `s` long enough for [`super::Draft`] and [`super::Attrs`] to
/// see that it is over `max` and cut it, and no longer, so a huge string
/// is never copied whole.
pub fn bounded(s: &str, max: usize) -> String {
    s[..s.ceil_char_boundary(max + 1)].to_owned()
}

/// An attribute value. A string, number or bool is itself, null is no
/// value, an array of those is an array, and anything else is kept as its
/// JSON text. [`Heavy`] for an array that weighs more than `left`, what
/// the span's attributes have left, which is dropped without being built.
pub fn value(raw: Raw<'_>, left: usize) -> Result<Option<AttrValue>, Heavy> {
    match raw.0.as_bytes().first() {
        Some(b'[') => match array(raw, left) {
            Array::Items(items) => Ok(Some(AttrValue::Array(items))),
            Array::Heavy => Err(Heavy),
            Array::Mixed => Ok(Some(AttrValue::Str(bounded(raw.0, MAX_TEXT)))),
        },
        Some(b'{') => Ok(Some(AttrValue::Str(bounded(raw.0, MAX_TEXT)))),
        _ => Ok(scalar(raw)),
    }
}

/// An array attribute heavier than a span's attributes have left.
#[derive(Debug, Clone, Copy)]
pub struct Heavy;

/// A string, number or bool. None for anything else.
fn scalar(raw: Raw<'_>) -> Option<AttrValue> {
    match raw.0.as_bytes().first()? {
        b'"' => Some(AttrValue::Str(bounded(&text(raw)?, MAX_TEXT))),
        b't' => Some(AttrValue::Bool(true)),
        b'f' => Some(AttrValue::Bool(false)),
        b'n' | b'[' | b'{' => None,
        _ => number(raw.0),
    }
}

fn number(json: &str) -> Option<AttrValue> {
    if let Ok(n) = json.parse::<i64>() {
        return Some(AttrValue::Int(n));
    }
    // JSON has no infinity; a number too big for f64 is no value.
    let n = json.parse::<f64>().ok()?;
    n.is_finite().then_some(AttrValue::Float(n))
}

enum Array {
    Items(Vec<AttrValue>),
    /// Weighs more than a span's attributes have left.
    Heavy,
    /// Holds an object, an array or null, so it is kept as JSON text.
    Mixed,
}

/// The items of an array of scalars. It stops keeping items before they
/// weigh more than `left`, what the span's attributes have left, so the
/// span being built and the array beside it never hold more than the
/// heaviest attributes a span keeps. Each item weighs at least
/// [`ITEM`], so no more than `left / ITEM` are kept, and the room for
/// them is taken once, counted first, rather than grown by doubling.
fn array(raw: Raw<'_>, left: usize) -> Array {
    let most = left / ITEM;
    let mut items = Vec::with_capacity(elements(raw).take(most + 1).count().min(most));
    let mut weight = 0;
    let mut heavy = false;
    for raw in elements(raw) {
        let Some(item) = scalar(raw) else {
            return Array::Mixed;
        };
        // A string is cut to MAX_TEXT when it is put.
        weight += item_weight(&item).min(MAX_TEXT);
        heavy |= weight > left;
        if !heavy {
            items.push(item);
        }
    }
    if heavy {
        Array::Heavy
    } else {
        Array::Items(items)
    }
}
