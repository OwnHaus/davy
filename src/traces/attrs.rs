use super::{
    DROPPED_ATTRIBUTES, DROPPED_EVENTS, DROPPED_LINKS, LONG_SPAN, MAX_ATTRIBUTE_BYTES,
    MAX_ATTRIBUTES, MAX_EVENTS, MAX_LINKS, MAX_NAME, MAX_TEXT, SAMPLE_RATE, TRUNCATED, cut_text,
};
use crate::heap::text;

/// An attribute value. An array holds scalars only: a value Davy does not
/// type, such as an object or an array inside an array, is kept as its
/// JSON text.
#[derive(Debug, Clone, PartialEq)]
pub enum AttrValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<AttrValue>),
}

impl From<&str> for AttrValue {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}

impl From<String> for AttrValue {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}

/// The lists a span keeps beside its attributes, as attributes that hold
/// an array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum List {
    Events,
    Links,
}

impl List {
    /// Whether `key` is the key of a list, which only Davy writes.
    pub fn is_key(key: &str) -> bool {
        key == Self::Events.key() || key == Self::Links.key()
    }

    fn key(self) -> &'static str {
        match self {
            Self::Events => "events",
            Self::Links => "links",
        }
    }
    fn max(self) -> usize {
        match self {
            Self::Events => MAX_EVENTS,
            Self::Links => MAX_LINKS,
        }
    }
}

/// A span's attributes as an adapter collects them. It keeps the first
/// value of a key, at most [`MAX_ATTRIBUTES`] of them and
/// [`MAX_ATTRIBUTE_BYTES`] together, cuts strings at [`MAX_TEXT`], and
/// counts what it dropped, so a span never holds more than the limits
/// whatever its source sent.
///
/// The keys Davy writes itself are reserved: a client's `events`,
/// `links` or `davy.*` attribute, and a `sentry.sample_rate` that is not
/// a number in (0, 1], is dropped and counted, so no client value reads
/// as a list or a mark of Davy's.
#[derive(Debug, Default)]
pub struct Attrs {
    entries: Vec<(String, AttrValue)>,
    weight: usize,
    dropped: u64,
    dropped_events: u64,
    dropped_links: u64,
    truncated: bool,
}

impl Attrs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// What the attributes weigh against [`MAX_ATTRIBUTE_BYTES`].
    pub fn weight(&self) -> usize {
        self.weight
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(k, _)| k.as_str())
    }

    /// What a value of `key` may weigh and still be kept beside the
    /// attributes there are.
    pub fn left(&self, key: &str) -> usize {
        MAX_ATTRIBUTE_BYTES.saturating_sub(self.weight + key.len())
    }

    pub fn get(&self, key: &str) -> Option<&AttrValue> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Adds `key` unless it is there already. An empty key, one over
    /// [`MAX_NAME`] or a reserved one is dropped and counted, as is a
    /// value past the count or the bytes.
    pub fn put(&mut self, key: impl Into<String>, mut value: AttrValue) {
        let key = key.into();
        if self.get(&key).is_some() {
            return;
        }
        if !allowed(&key, &mut value) {
            self.dropped += 1;
            return;
        }
        let cut = cut(&mut value);
        let weight = key.len() + weigh(&value);
        if self.entries.len() >= MAX_ATTRIBUTES || self.weight + weight > MAX_ATTRIBUTE_BYTES {
            self.dropped += 1;
            return;
        }
        self.truncated |= cut;
        self.weight += weight;
        self.entries.push((key, value));
    }

    /// Adds the events or links of a span as one array. Past the list's
    /// limit, or past the bytes, an item is dropped and counted.
    pub fn put_list(&mut self, list: List, values: impl IntoIterator<Item = AttrValue>) {
        let mut kept = Vec::new();
        let mut dropped = 0;
        let mut weight = list.key().len();
        let mut truncated = false;
        for mut v in values {
            let cut = cut(&mut v);
            let w = weigh(&v);
            if kept.len() >= list.max() || self.weight + weight + w > MAX_ATTRIBUTE_BYTES {
                dropped += 1;
                continue;
            }
            truncated |= cut;
            weight += w;
            kept.push(v);
        }
        match list {
            List::Events => self.dropped_events += dropped,
            List::Links => self.dropped_links += dropped,
        }
        if kept.is_empty() || self.get(list.key()).is_some() {
            return;
        }
        if self.entries.len() >= MAX_ATTRIBUTES {
            self.dropped += 1;
            return;
        }
        self.truncated |= truncated;
        self.weight += weight;
        self.entries
            .push((list.key().into(), AttrValue::Array(kept)));
    }

    /// Counts an attribute too heavy to be built as dropped, unless its key
    /// is there already. An array is never a sample rate, so a reserved key
    /// is dropped and counted the same.
    pub fn put_heavy(&mut self, key: &str) {
        if self.get(key).is_none() {
            self.dropped += 1;
        }
    }

    /// Counts `n` attributes dropped before they were read, such as the
    /// fields of an object past the most a span keeps.
    pub fn drop_unread(&mut self, n: u64) {
        self.dropped += n;
    }

    /// Notes that a name, an op or a service was cut.
    pub fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    /// The attributes with Davy's marks of what the limits did, which are
    /// added past the limits. `long` marks a span of over
    /// [`super::MAX_DURATION`]. A mark replaces any value of its key, so
    /// each is there once and is Davy's.
    pub fn finish(mut self, long: bool) -> Vec<(String, AttrValue)> {
        let counts = [
            (DROPPED_ATTRIBUTES, self.dropped),
            (DROPPED_EVENTS, self.dropped_events),
            (DROPPED_LINKS, self.dropped_links),
        ];
        for (key, n) in counts {
            if n > 0 {
                let n = i64::try_from(n).unwrap_or(i64::MAX);
                self.mark(key, AttrValue::Int(n));
            }
        }
        for (key, set) in [(TRUNCATED, self.truncated), (LONG_SPAN, long)] {
            if set {
                self.mark(key, AttrValue::Bool(true));
            }
        }
        self.entries.shrink_to_fit();
        self.entries
    }

    fn mark(&mut self, key: &str, value: AttrValue) {
        self.entries.retain(|(k, _)| k != key);
        self.entries.push((key.into(), value));
    }
}

/// Whether a client may set `key` to `value`. A sample rate is kept as a
/// float, the type Davy writes it as.
fn allowed(key: &str, value: &mut AttrValue) -> bool {
    if key.is_empty() || key.len() > MAX_NAME || reserved(key) {
        return false;
    }
    if key != SAMPLE_RATE {
        return true;
    }
    #[expect(clippy::cast_precision_loss, reason = "a rate of 0 or 1 is exact")]
    let rate = match *value {
        AttrValue::Float(r) => r,
        AttrValue::Int(r) => r as f64,
        _ => return false,
    };
    *value = AttrValue::Float(rate);
    rate > 0.0 && rate <= 1.0
}

/// The keys only Davy writes: the lists and its own marks.
fn reserved(key: &str) -> bool {
    List::is_key(key) || key.starts_with("davy.")
}

/// Cuts every string of `v` to [`MAX_TEXT`]. True when it cut one.
pub(super) fn cut(v: &mut AttrValue) -> bool {
    match v {
        AttrValue::Str(s) => cut_text(s, MAX_TEXT),
        AttrValue::Array(a) => a.iter_mut().fold(false, |cut_any, v| cut(v) | cut_any),
        AttrValue::Int(_) | AttrValue::Float(_) | AttrValue::Bool(_) => false,
    }
}

/// The bytes a value counts for against [`MAX_ATTRIBUTE_BYTES`]: its text,
/// and eight for a number or a bool. An item of an array weighs at least
/// eight, so an array of empty strings is not free.
pub(super) fn weigh(v: &AttrValue) -> usize {
    match v {
        AttrValue::Str(s) => s.len(),
        AttrValue::Array(a) => a.iter().map(item_weight).sum(),
        AttrValue::Int(_) | AttrValue::Float(_) | AttrValue::Bool(_) => ITEM,
    }
}

/// What a number or a bool weighs, and the least an item of an array does.
pub(super) const ITEM: usize = 8;

/// What an item of an array weighs.
pub(super) fn item_weight(v: &AttrValue) -> usize {
    weigh(v).max(ITEM)
}

/// The heap of a span's attributes, by the room they hold.
pub(super) fn heap(entries: &Vec<(String, AttrValue)>) -> usize {
    text(entries.capacity() * size_of::<(String, AttrValue)>())
        + entries
            .iter()
            .map(|(k, v)| text(k.capacity()) + value_heap(v))
            .sum::<usize>()
}

pub(super) fn value_heap(v: &AttrValue) -> usize {
    match v {
        AttrValue::Str(s) => text(s.capacity()),
        AttrValue::Array(a) => {
            text(a.capacity() * size_of::<AttrValue>()) + a.iter().map(value_heap).sum::<usize>()
        }
        AttrValue::Int(_) | AttrValue::Float(_) | AttrValue::Bool(_) => 0,
    }
}
