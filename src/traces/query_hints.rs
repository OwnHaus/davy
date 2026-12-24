//! What every match of a span query has, from its required leaves: the
//! status, kind, segment and duration a cold block's columns decide, and
//! the release and environment its columns decide on a block with
//! `TAGS`. A block without them lets every row through on those two, and
//! the index in memory decides.

use super::{
    super::{
        super::{SpanKind, SpanStatus},
        cold::{Columns, Texts},
    },
    place::tag_field,
};
use std::collections::BTreeSet;
use tantivy::{
    query::Occur,
    query_grammar::{UserInputAst, UserInputBound, UserInputLeaf},
};

/// What every match has, from the query's required terms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Hints {
    pub(super) status: Option<SpanStatus>,
    pub(super) kind: Option<SpanKind>,
    pub(super) segment: Option<bool>,
    /// The least and the most duration, in nanoseconds, both included.
    pub(super) duration: (u64, u64),
    /// The releases one of which a match has.
    pub(super) release: Option<BTreeSet<String>>,
    /// The environments one of which a match has.
    pub(super) environment: Option<BTreeSet<String>>,
}

impl Default for Hints {
    fn default() -> Self {
        Self {
            status: None,
            kind: None,
            segment: None,
            duration: (0, u64::MAX),
            release: None,
            environment: None,
        }
    }
}

impl Hints {
    /// Whether a hint is of the release or the environment, which only a
    /// block with their columns decides.
    pub(super) fn tagged(&self) -> bool {
        self.release.is_some() || self.environment.is_some()
    }

    /// Whether row `i` of `c` has the hints. A block without the release
    /// and environment columns lets each row through on those.
    pub(super) fn has(&self, c: &Columns, i: usize) -> bool {
        let d = c.durations[i];
        let among = |want: &Option<BTreeSet<String>>, column: Option<&Texts>| match (want, column) {
            (Some(want), Some(col)) => col.get(i).is_some_and(|v| want.contains(v)),
            _ => true,
        };
        self.status.is_none_or(|s| c.status(i) == s)
            && self.kind.is_none_or(|k| c.kind(i) == k)
            && self.segment.is_none_or(|s| c.segment(i) == s)
            && (self.duration.0..=self.duration.1).contains(&d)
            && among(&self.release, c.releases.as_ref())
            && among(&self.environment, c.environments.as_ref())
    }
}

/// The hints of the rewritten `ast`, and whether they are all it asks:
/// the leaves every match has, those of a single term or of `+` (`AND`)
/// at the top. With the log language's `OR` between bare terms, two terms
/// side by side give none.
pub(super) fn hints(ast: &UserInputAst) -> (Hints, bool) {
    let one;
    let items: &[(Option<Occur>, UserInputAst)] = match ast {
        UserInputAst::Clause(group) => group,
        other => {
            one = [(Some(Occur::Must), other.clone())];
            &one
        }
    };
    let musts = items.iter().any(|(o, _)| *o == Some(Occur::Must));
    let mut h = Hints::default();
    let mut whole = !items.is_empty();
    for (o, a) in items {
        let required = *o == Some(Occur::Must) || (!musts && items.len() == 1 && o.is_none());
        let took = required
            && match a {
                UserInputAst::Leaf(leaf) => hint(&mut h, leaf),
                _ => false,
            };
        whole &= took;
    }
    (h, whole)
}

/// Adds what `leaf` requires to `h`. Whether it is all the leaf asks.
fn hint(h: &mut Hints, leaf: &UserInputLeaf) -> bool {
    let code = |v: &str| v.parse::<u64>().ok();
    match leaf {
        // Every span: no hint, and nothing for the index to decide.
        UserInputLeaf::All => true,
        UserInputLeaf::Literal(l) if !l.prefix => {
            if let Some(field) = l.field_name.as_deref().and_then(tag_field) {
                return among(h, field, BTreeSet::from([l.phrase.clone()]));
            }
            let Some(n) = code(&l.phrase) else {
                return false;
            };
            let n32 = i32::try_from(n).unwrap_or(-1);
            match l.field_name.as_deref() {
                Some("status") => set(&mut h.status, SpanStatus::from_otlp(n32)),
                Some("kind") => set(&mut h.kind, SpanKind::from_otlp(n32)),
                Some("segment") => set(&mut h.segment, n == 1),
                Some("dur") => narrow(h, (n, n)),
                _ => false,
            }
        }
        UserInputLeaf::Set {
            field: Some(f),
            elements,
        } => match tag_field(f) {
            Some(field) => among(h, field, elements.iter().cloned().collect()),
            None => false,
        },
        UserInputLeaf::Range {
            field: Some(f),
            lower,
            upper,
        } if f == "dur" => {
            let low = match lower {
                UserInputBound::Inclusive(v) => code(v),
                UserInputBound::Exclusive(v) => code(v).and_then(|n| n.checked_add(1)),
                UserInputBound::Unbounded => Some(0),
            };
            let high = match upper {
                UserInputBound::Inclusive(v) => code(v),
                // Below zero matches nothing, hot or cold.
                UserInputBound::Exclusive(v) => match code(v) {
                    Some(0) => return narrow(h, (u64::MAX, 0)),
                    n => n.map(|n| n.saturating_sub(1)),
                },
                UserInputBound::Unbounded => Some(u64::MAX),
            };
            low.zip(high).is_some_and(|r| narrow(h, r))
        }
        _ => false,
    }
}

/// Narrows the release or environment of `h`, as `field` names, to
/// `values`: a match has one of each leaf's values, so one of those they
/// share.
fn among(h: &mut Hints, field: &str, values: BTreeSet<String>) -> bool {
    let slot = if field == super::super::RELEASE {
        &mut h.release
    } else {
        &mut h.environment
    };
    *slot = Some(match slot.take() {
        Some(old) => old.intersection(&values).cloned().collect(),
        None => values,
    });
    true
}

/// Sets `slot` to `v` unless it holds another value, which the index
/// then decides.
fn set<T: PartialEq>(slot: &mut Option<T>, v: T) -> bool {
    if let Some(old) = slot {
        *old == v
    } else {
        *slot = Some(v);
        true
    }
}

fn narrow(h: &mut Hints, (low, high): (u64, u64)) -> bool {
    h.duration = (h.duration.0.max(low), h.duration.1.min(high));
    true
}
