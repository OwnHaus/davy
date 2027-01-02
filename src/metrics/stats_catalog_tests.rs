//! A day the budget cuts leaves nothing of itself in the catalog: no
//! metric, no kind and no group only it had.

use super::Catalog;
use crate::metrics::{
    Kind, SeriesKey,
    read::{Budget, DAY},
    stats::{
        Agg, Step,
        fixture::{DAY0, NOW, counter, day, done, gauge, key, minute, query, root, segment},
    },
};
use std::path::Path;

const OLD: i64 = NOW - DAY;

/// Writes one segment a key on the day of `at`, numbered from 1.
fn write(dir: &Path, at: i64, keys: &[SeriesKey]) {
    for (n, k) in (1..).zip(keys) {
        let mut seg = segment(dir, at, n);
        let row = if k.kind() == Kind::Gauge {
            gauge(&[1.0], at)
        } else {
            counter(1.0)
        };
        minute(&mut seg, k, at, &row);
        done(seg);
    }
}

/// The catalog of `req` by `host` read with each budget that cuts the
/// older day, and the one read whole.
fn cuts(dir: &Path) -> (Vec<Catalog>, Catalog) {
    let mut q = query("req", Agg::Sum, OLD - 60, NOW, Step::Whole);
    q.by = vec!["host".to_owned()];
    let range = (DAY0 - DAY, DAY0 + DAY);
    let read = |b: &Budget| Catalog::read(dir, &q, range, b).expect("read");
    let cut: Vec<Catalog> = (0..200)
        .map(|n| read(&Budget::checks(n)))
        .filter(|c| c.cut == Some(day(OLD)))
        .collect();
    assert!(cut.len() > 2, "the older day cut at its start and inside");
    (cut, read(&Budget::checks(usize::MAX)))
}

fn req(kind: Kind, host: &str) -> SeriesKey {
    key("req", kind, "1", &[("host", host)])
}

#[test]
fn a_cut_day_leaves_no_second_metric() {
    let dir = root("stats-catalog-metrics");
    write(&dir, NOW, &[req(Kind::Counter, "a")]);
    let old = [
        req(Kind::Counter, "a"),
        req(Kind::Gauge, "a"),
        req(Kind::Counter, "b"),
    ];
    write(&dir, OLD, &old);
    let q = query("req", Agg::Sum, OLD, NOW, Step::Whole);
    let (cut, whole) = cuts(&dir);
    assert!(whole.metric(&q).is_err(), "read whole, req is 2 metrics");
    for c in cut {
        assert_eq!(c.metric(&q).expect("one metric"), Some(0));
    }
}

#[test]
fn a_cut_day_leaves_no_ghost_metric() {
    let dir = root("stats-catalog-ghost");
    write(&dir, NOW, &[key("other", Kind::Counter, "1", &[])]);
    write(&dir, OLD, &[req(Kind::Gauge, "a"), req(Kind::Gauge, "b")]);
    let q = query("req", Agg::Sum, OLD, NOW, Step::Whole);
    let (cut, whole) = cuts(&dir);
    assert_eq!(whole.metric(&q).expect("one metric"), Some(0));
    for c in cut {
        assert_eq!(c.metric(&q).expect("no metric"), None, "no gauge");
        assert!(c.segments.is_empty());
    }
}

#[test]
fn a_cut_day_leaves_no_group() {
    let dir = root("stats-catalog-groups");
    write(&dir, NOW, &[req(Kind::Counter, "a")]);
    let old = ["a", "b", "c"].map(|h| req(Kind::Counter, h));
    write(&dir, OLD, &old);
    let (cut, whole) = cuts(&dir);
    assert_eq!(whole.of(0).keys.len(), 3);
    for c in cut {
        assert_eq!(c.of(0).keys.len(), 1, "host a only");
        assert_eq!((c.series.len(), c.seen.len()), (1, 1));
    }
}
