//! The attributes of an OTLP resource that its segments get as
//! `resource.<k>`. They are read and scrubbed once per resource and held
//! once, shared by every segment of it, so a batch of thousands of
//! segments under one resource holds it once, not once per segment.

use super::{
    AttrValue, Attrs, MAX_ATTRIBUTE_BYTES, MAX_ATTRIBUTES, MAX_NAME,
    attrs::{cut, value_heap, weigh},
    raw::Heavy,
};
use crate::heap::text;
use std::{
    hash::{BuildHasher, RandomState},
    sync::Arc,
};

/// What `resource.` adds to a key.
const PREFIX: &str = "resource.";

// A segment marks the entries it keeps in a `u128`.
const _: () = assert!(MAX_ATTRIBUTES <= u128::BITS as usize);

/// A resource's attributes as segments get them, reduced once to what a
/// span with no attributes of its own would keep of them: the first
/// value of each key, [`MAX_ATTRIBUTES`] of them and
/// [`MAX_ATTRIBUTE_BYTES`] together, each string cut to
/// [`super::MAX_TEXT`]. An array too heavy to be built is no value, so a
/// later value of its key is still read, and each segment counts it as
/// dropped unless the segment has the key itself. A key that `resource.`
/// takes past [`MAX_NAME`], and the attributes past the limits, are
/// counted as dropped by every segment.
#[derive(Debug, Default)]
pub struct Shared {
    entries: Vec<Entry>,
    /// The arrays too heavy to be built, at most [`MAX_ATTRIBUTES`] of
    /// them; the rest are counted in `extra`.
    heavy: Vec<Key>,
    /// What the entries weigh together.
    weight: usize,
    /// The attributes not kept, which each segment counts as dropped.
    extra: u64,
    /// A new random key for each resource, so no input picks keys that
    /// hash alike.
    hasher: RandomState,
}

#[derive(Debug)]
struct Entry {
    key: Key,
    value: AttrValue,
    /// What the key and the value weigh, as [`Attrs`] weighs them.
    weight: usize,
    /// Whether the value was cut.
    cut: bool,
}

/// A key with `resource.` before it, and its hash.
#[derive(Debug, PartialEq, Eq)]
struct Key {
    hash: u64,
    text: String,
}

impl Shared {
    /// Reads an attribute `key` of the resource, with its value: None for
    /// an empty one, which is no attribute, and Err for one too heavy to be
    /// built. A key it holds a value of already keeps that value.
    pub(super) fn push(&mut self, key: &str, value: Result<Option<AttrValue>, Heavy>) {
        let value = match value {
            Ok(None) => return,
            Ok(Some(v)) => Some(v),
            Err(Heavy) => None,
        };
        if PREFIX.len() + key.len() > MAX_NAME {
            self.extra += 1;
            return;
        }
        let text = format!("{PREFIX}{key}");
        let key = Key {
            hash: self.hasher.hash_one(text.as_str()),
            text,
        };
        if self.entries.iter().any(|e| e.key == key) {
            return;
        }
        let Some(mut value) = value else {
            if self.heavy.len() < MAX_ATTRIBUTES {
                self.heavy.push(key);
            } else {
                self.extra += 1;
            }
            return;
        };
        let cut = cut(&mut value);
        let weight = key.text.len() + weigh(&value);
        if self.entries.len() >= MAX_ATTRIBUTES || self.weight + weight > MAX_ATTRIBUTE_BYTES {
            self.extra += 1;
            return;
        }
        self.weight += weight;
        self.entries.push(Entry {
            key,
            value,
            weight,
            cut,
        });
    }

    /// Scrubs each value once with `scrub`, which is given its
    /// `resource.<k>` key, holds the values to the limits again, and
    /// gives the resource to share. A value scrubbing makes heavier than
    /// the bytes left is dropped, as [`Shared::push`] drops it.
    pub(super) fn seal(mut self, scrub: &mut dyn FnMut(&str, &mut AttrValue)) -> Arc<Self> {
        for e in &mut self.entries {
            scrub(&e.key.text, &mut e.value);
            e.cut |= cut(&mut e.value);
            e.weight = e.key.text.len() + weigh(&e.value);
        }
        let (before, mut weight) = (self.entries.len(), 0);
        self.entries.retain(|e| {
            let fits = weight + e.weight <= MAX_ATTRIBUTE_BYTES;
            weight += if fits { e.weight } else { 0 };
            fits
        });
        self.extra += (before - self.entries.len()) as u64;
        self.weight = weight;
        self.entries.shrink_to_fit();
        self.heavy.shrink_to_fit();
        Arc::new(self)
    }

    /// Whether `other` holds the same attributes, bit for bit, so the
    /// segments of both can share one of them.
    pub(super) fn same(&self, other: &Self) -> bool {
        let entry = |(a, b): (&Entry, &Entry)| {
            a.key.text == b.key.text && a.cut == b.cut && identical(&a.value, &b.value)
        };
        let keys = |a: &[Key], b: &[Key]| a.iter().map(|k| &k.text).eq(b.iter().map(|k| &k.text));
        self.extra == other.extra
            && self.entries.len() == other.entries.len()
            && self.entries.iter().zip(&other.entries).all(entry)
            && keys(&self.heavy, &other.heavy)
    }

    /// The resource's attributes a segment keeps after its own, which are
    /// in `attrs`, as [`Attrs::put`] would add them one by one, and counts
    /// those it does not keep in `attrs`. None when it keeps none.
    pub(super) fn select(self: &Arc<Self>, attrs: &mut Attrs) -> Option<Box<ResourceAttrs>> {
        let mut own: Vec<(u64, &str)> = attrs
            .keys()
            .filter(|k| k.starts_with(PREFIX))
            .map(|k| (self.hasher.hash_one(k), k))
            .collect();
        own.sort_unstable();
        let shadowed = |key: &Key| {
            let from = own.partition_point(|(h, _)| *h < key.hash);
            own[from..]
                .iter()
                .take_while(|(h, _)| *h == key.hash)
                .any(|(_, k)| *k == key.text)
        };
        let heavy = self.heavy.iter().filter(|k| !shadowed(k)).count() as u64;
        let (mut len, mut weight) = (attrs.len(), attrs.weight());
        let (mut kept, mut dropped, mut truncated) = (0u128, self.extra + heavy, false);
        for (i, e) in self.entries.iter().enumerate() {
            if shadowed(&e.key) {
                continue;
            }
            if len >= MAX_ATTRIBUTES || weight + e.weight > MAX_ATTRIBUTE_BYTES {
                dropped += 1;
                continue;
            }
            kept |= 1 << i;
            len += 1;
            weight += e.weight;
            truncated |= e.cut;
        }
        drop(own);
        attrs.drop_unread(dropped);
        if truncated {
            attrs.mark_truncated();
        }
        (kept != 0).then(|| {
            Box::new(ResourceAttrs {
                shared: Arc::clone(self),
                kept,
            })
        })
    }

    /// The heap it holds, its own allocation in the `Arc` included.
    pub(super) fn heap(&self) -> usize {
        let entries = self
            .entries
            .iter()
            .map(|e| text(e.key.text.capacity()) + value_heap(&e.value));
        let heavy = self.heavy.iter().map(|k| text(k.text.capacity()));
        text(2 * size_of::<usize>() + size_of::<Self>())
            + text(self.entries.capacity() * size_of::<Entry>())
            + text(self.heavy.capacity() * size_of::<Key>())
            + entries.sum::<usize>()
            + heavy.sum::<usize>()
    }
}

/// Whether two values are the same to the bit, so a float of `-0.0` is
/// not `0.0`.
fn identical(a: &AttrValue, b: &AttrValue) -> bool {
    match (a, b) {
        (AttrValue::Float(x), AttrValue::Float(y)) => x.to_bits() == y.to_bits(),
        (AttrValue::Array(x), AttrValue::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| identical(x, y))
        }
        (a, b) => a == b,
    }
}

/// The attributes of its resource a segment keeps, which the segments of
/// one resource share.
#[derive(Debug, Clone)]
pub struct ResourceAttrs {
    shared: Arc<Shared>,
    /// The entries of `shared` this segment keeps, by their position.
    kept: u128,
}

impl ResourceAttrs {
    /// The attributes, as `resource.<k>` and their values.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &AttrValue)> {
        self.shared
            .entries
            .iter()
            .enumerate()
            .filter(|(i, _)| self.kept & (1 << i) != 0)
            .map(|(_, e)| (e.key.text.as_str(), &e.value))
    }

    pub(super) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// The heap the attributes this segment keeps would take as its own,
    /// priced as [`super::attrs::heap`] prices a span's: what a copy of
    /// them into the segment's document holds, where the batch counts the
    /// shared copy once.
    pub(super) fn heap(&self) -> usize {
        let (count, inside) = self.iter().fold((0, 0), |(n, sum), (k, v)| {
            (n + 1, sum + text(k.len()) + value_heap(v))
        });
        text(count * size_of::<(String, AttrValue)>()) + inside
    }
}

impl PartialEq for ResourceAttrs {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}
