//! The attributes of an OTLP resource that its segments get as
//! `resource.<k>`. They are read once per resource and held once, shared
//! by every segment of it, so a batch of thousands of segments under one
//! resource holds it once, not once per segment.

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

/// A resource's attributes as segments get them: the first value of each
/// key, at most what one segment keeps, [`MAX_ATTRIBUTES`] of them and
/// [`MAX_ATTRIBUTE_BYTES`] together, each string cut to [`super::MAX_TEXT`].
/// A key that is empty or that `resource.` would take past [`MAX_NAME`]
/// is not kept, and neither are the attributes past the limits: each
/// segment counts them as dropped.
#[derive(Debug, Default)]
pub struct Shared {
    entries: Vec<Entry>,
    /// What the entries weigh together.
    weight: usize,
    /// The attributes not kept, which each segment counts as dropped.
    extra: u64,
    /// Keyed per process, so no input picks keys that hash alike.
    hasher: RandomState,
}

#[derive(Debug)]
struct Entry {
    /// With `resource.` before it.
    key: String,
    /// None for an array too heavy to be built, which every segment counts
    /// as dropped unless the span has the key itself.
    value: Option<AttrValue>,
    /// What the key and the value weigh, as [`Attrs`] weighs them.
    weight: usize,
    /// Whether the value was cut.
    cut: bool,
    hash: u64,
}

impl Shared {
    /// Reads an attribute `key` of the resource, with its value: None for
    /// an empty one, which is no attribute, and Err for one too heavy to be
    /// built. A key it holds already keeps its first value.
    pub(super) fn push(&mut self, key: &str, value: Result<Option<AttrValue>, Heavy>) {
        let value = match value {
            Ok(None) => return,
            Ok(Some(v)) => Some(v),
            Err(Heavy) => None,
        };
        if self.entries.len() >= MAX_ATTRIBUTES
            || key.is_empty()
            || PREFIX.len() + key.len() > MAX_NAME
        {
            self.extra += 1;
            return;
        }
        let key = format!("{PREFIX}{key}");
        let hash = self.hasher.hash_one(key.as_str());
        if self.entries.iter().any(|e| e.hash == hash && e.key == key) {
            return;
        }
        let (value, cut) = match value {
            Some(mut v) => {
                let c = cut(&mut v);
                (Some(v), c)
            }
            None => (None, false),
        };
        let weight = key.len() + value.as_ref().map_or(0, weigh);
        if self.weight + weight > MAX_ATTRIBUTE_BYTES {
            self.extra += 1;
            return;
        }
        self.weight += weight;
        self.entries.push(Entry {
            key,
            value,
            weight,
            cut,
            hash,
        });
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
        let shadowed = |e: &Entry| {
            let from = own.partition_point(|(h, _)| *h < e.hash);
            own[from..]
                .iter()
                .take_while(|(h, _)| *h == e.hash)
                .any(|(_, k)| *k == e.key)
        };
        let (mut len, mut weight) = (attrs.len(), attrs.weight());
        let (mut kept, mut dropped, mut truncated) = (0u128, self.extra, false);
        for (i, e) in self.entries.iter().enumerate() {
            if shadowed(e) {
                continue;
            }
            if e.value.is_none() || len >= MAX_ATTRIBUTES || weight + e.weight > MAX_ATTRIBUTE_BYTES
            {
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
            .map(|e| text(e.key.capacity()) + e.value.as_ref().map_or(0, value_heap));
        text(2 * size_of::<usize>() + size_of::<Self>())
            + text(self.entries.capacity() * size_of::<Entry>())
            + entries.sum::<usize>()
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
    pub fn iter(&self) -> impl Iterator<Item = (&str, &AttrValue)> {
        self.shared
            .entries
            .iter()
            .enumerate()
            .filter(|(i, _)| self.kept & (1 << i) != 0)
            .filter_map(|(_, e)| Some((e.key.as_str(), e.value.as_ref()?)))
    }

    pub(super) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }
}

impl PartialEq for ResourceAttrs {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}
