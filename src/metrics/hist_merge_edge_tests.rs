//! Merges built to break the sweep: spreads too narrow for a density,
//! keys made to collide, ties in the sort, and more pieces than a merge
//! holds.

use super::super::{ZERO, log_bucket, log_interval};
use super::*;
use std::{collections::HashSet, hash::BuildHasher};

/// Whether the answers at `qs` lie in the bucket of 100, exact.
fn in_the_bucket_of_100(merge: &Merge, qs: &[f64]) {
    let (lo, hi) = log_interval(log_bucket(100.0)).expect("bucket");
    for (p, got) in qs.iter().zip(merge.percentiles(qs)) {
        let got = got.expect("a percentile");
        assert_eq!(got.bound, Bound::Exact, "p{p} {got:?}");
        assert!(got.value >= lo && got.value <= hi, "p{p} {got:?}");
    }
}

/// A value at 0 clamped to a max of 1e-310 beside 1,000 at 100: the
/// first row is a mass at 0, not a spread whose count over half its
/// width is past the largest double and swallows the others.
#[test]
fn a_spread_too_narrow_for_its_density_is_a_mass() {
    let mut merge = Merge::new();
    merge
        .add(Grid::Log, 1, &[(ZERO, 1)], Some(0.0), Some(1e-310))
        .expect("narrow");
    let at_100 = log_bucket(100.0);
    merge
        .add(Grid::Log, 1000, &[(at_100, 1000)], None, None)
        .expect("100");
    in_the_bucket_of_100(&merge, &[0.01, 0.5, 0.99]);
    assert!(merge.spreads.len() == 1 && merge.masses.len() == 1);

    let mut merge = Merge::new();
    for max in [2.3e-308, 2.4e-308, 2.5e-308] {
        merge
            .add(Grid::Log, 1, &[(ZERO, 1)], Some(0.0), Some(max))
            .expect("narrow");
    }
    merge
        .add(Grid::Log, 1000, &[(at_100, 1000)], None, None)
        .expect("100");
    in_the_bucket_of_100(&merge, &[0.01, 0.5, 0.99]);

    // A quarter of the values at 0: p50 and p99 lie past them.
    let mut merge = Merge::new();
    merge
        .add(
            Grid::Explicit(&[0.0, 1e-300]),
            100_000_001,
            &[(1, 100_000_001)],
            None,
            None,
        )
        .expect("narrow");
    merge
        .add(Grid::Log, 300_000_000, &[(at_100, 300_000_000)], None, None)
        .expect("100");
    in_the_bucket_of_100(&merge, &[0.5, 0.99]);
    assert_eq!(merge.percentile(0.2).map(|q| q.value), Some(0.0));
}

/// The reviewer's keys, a min and a max whose bits differ where a
/// multiply and rotate cancels them: every key hashes apart, where the
/// old hash gave 256 keys one hash for any seed.
#[test]
fn keys_made_to_collide_hash_apart() {
    const J: u32 = 8;
    let top = 1e308_f64.to_bits() & !(((1u64 << J) - 1) << (31 - J));
    let mut merge = Merge::new();
    for p in 0..1u64 << J {
        for q in 0..1u64 << J {
            let min = f64::from_bits((p << (64 - J)) | 1);
            let max = f64::from_bits(top | (q << (31 - J)));
            merge
                .add(Grid::Explicit(&[]), 1, &[(0, 1)], Some(min), Some(max))
                .expect("row");
        }
    }
    assert_eq!(merge.spreads.len(), 1 << (2 * J));
    let keyed = merge.spreads.hasher();
    let hashes: HashSet<u64> = merge.spreads.keys().map(|k| keyed.hash_one(k)).collect();
    assert_eq!(hashes.len(), merge.spreads.len());
}

/// Spreads tied on their low end, merged twice with two random keys:
/// the answers agree to the bit, as the sweep's order is the values'.
#[test]
fn equal_merges_answer_to_the_bit() {
    let qs: Vec<f64> = (1..1000)
        .map(|i| f64::from(i) / 1000.0)
        .chain([0.999_999, 0.999_999_999_999])
        .collect();
    let answers = || {
        let mut merge = Merge::new();
        for i in 0..2000u32 {
            let low = f64::from(i % 7);
            let high = 10.0 + f64::from(i) * 0.37;
            merge
                .add(
                    Grid::Explicit(&[]),
                    u64::from(i % 13 + 1),
                    &[(0, u64::from(i % 13 + 1))],
                    Some(low),
                    Some(high),
                )
                .expect("row");
        }
        merge.percentiles(&qs)
    };
    let bits = |a: Vec<Option<Quantile>>| -> Vec<u64> {
        a.into_iter()
            .map(|q| q.expect("answer").value.to_bits())
            .collect()
    };
    let first = bits(answers());
    for _ in 0..4 {
        assert_eq!(bits(answers()), first);
    }
}

/// A merge of 5 pieces takes rows while their buckets fit, then refuses
/// each and counts it, and answers from the rows it took.
#[test]
fn a_row_past_the_budget_is_refused_and_counted() {
    let mut merge = Merge::with_budget(5);
    let grid = Grid::Explicit(&[0.0, 10.0, 20.0]);
    for row in 0..4u32 {
        let min = f64::from(row);
        merge
            .add(grid, 2, &[(1, 1), (2, 1)], Some(min), Some(15.0))
            .expect("row");
    }
    // Two rows of two pieces each, the shared one summed: 3 pieces; a
    // third row could take it to 5 and fits, making 4; the fourth could
    // reach 6.
    assert!(merge.pieces() <= 5, "{}", merge.pieces());
    assert_eq!(merge.over_budget(), 1);
    assert_eq!(merge.count(), 6);
    assert!(merge.percentile(0.5).is_some());
    assert_eq!(Merge::new().budget, PIECES);
}

/// The merges of two groups absorbed into one answer what one merge of
/// all their rows answers, as `other` of a read does.
#[test]
fn absorbed_merges_answer_as_one_merge_of_their_rows() {
    let a = Grid::Explicit(&[10.0, 20.0, 30.0]);
    let b = Grid::Explicit(&[15.0, 25.0, 50.0]);
    let mut all = Merge::new();
    let mut first = Merge::new();
    let mut second = Merge::new();
    for merge in [&mut all, &mut first] {
        merge
            .add(a, 3, &[(0, 1), (1, 1), (2, 1)], Some(5.0), Some(25.0))
            .expect("a");
    }
    for merge in [&mut all, &mut second] {
        merge
            .add(b, 3, &[(0, 1), (1, 1), (3, 1)], Some(12.0), Some(40.0))
            .expect("b");
    }
    second.add_no_buckets();
    first.absorb(&second);
    assert_eq!(
        (first.count(), first.no_buckets(), first.explicit()),
        (6, 1, true)
    );
    for q in [0.5, 0.9, 0.99] {
        assert_eq!(first.percentile(q), all.percentile(q), "{q}");
    }
    let mut small = Merge::with_budget(1);
    small.absorb(&first);
    assert_eq!(
        (small.count(), small.over_budget()),
        (0, 1),
        "past its budget"
    );
}
