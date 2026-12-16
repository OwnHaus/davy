use super::{MAX_BINS, ms, of};
use crate::traces::store::query::{BUCKETS, Histogram, bottom};

const MS: u64 = 1_000_000;

fn hist(durations: &[u64]) -> Histogram {
    let mut h = Histogram::new();
    for d in durations {
        h.add(*d);
    }
    h
}

#[test]
fn no_span_has_no_bins() {
    assert_eq!(of(&[&Histogram::new(), &Histogram::new()]), None);
}

#[test]
fn few_buckets_are_a_bin_each_on_their_edges() {
    let (a, b) = (hist(&[0, 999, 1_000]), hist(&[1_010, 1_020]));
    let bins = of(&[&a, &b]).unwrap();
    assert_eq!(bins.edges_ms, [0.0, 0.001, 0.00102, 0.001_041]);
    assert_eq!(bins.counts, [vec![2, 1, 0], vec![0, 1, 1]]);
}

#[test]
fn the_bins_of_each_cohort_sum_to_its_count_and_share_their_edges() {
    let a: Vec<u64> = (1..=300).map(|i| i * i * MS / 10).collect();
    let b: Vec<u64> = (1..=50).map(|i| i * 3 * MS).collect();
    let (a, b) = (hist(&a), hist(&b));
    let bins = of(&[&a, &b]).unwrap();
    assert_eq!(bins.edges_ms.len(), MAX_BINS + 1);
    assert!(bins.edges_ms.windows(2).all(|w| w[0] < w[1]), "{bins:?}");
    let sums: Vec<u64> = bins.counts.iter().map(|c| c.iter().sum()).collect();
    assert_eq!(sums, [300, 50]);
    assert_eq!(
        bins.counts,
        [
            vec![
                1, 0, 1, 0, 1, 1, 1, 1, 2, 2, 3, 4, 4, 6, 8, 9, 12, 15, 19, 25, 31, 39, 50, 65
            ],
            vec![
                0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 3, 3, 6, 10, 16, 9, 0, 0, 0, 0, 0, 0, 0, 0
            ],
        ]
    );
    let ends = (bins.edges_ms[0], bins.edges_ms[MAX_BINS]);
    assert_eq!(ends, (0.098_91, 9_068.573_044));
}

#[test]
fn the_last_bucket_ends_at_the_longest_span() {
    let week = 8 * 24 * 3_600 * 1_000 * MS;
    let bins = of(&[&hist(&[week, week + MS])]).unwrap();
    assert_eq!(bins.edges_ms, [617_782_334.651_718, 691_200_001.0]);
    assert_eq!(bins.counts, [vec![2]]);
}

#[test]
fn a_longest_span_on_the_bottom_of_the_last_bucket_leaves_no_bin_zero_wide() {
    let last = bottom(BUCKETS - 1);
    let bins = of(&[&hist(&[last, last])]).unwrap();
    assert_eq!(bins.edges_ms, [ms(last), ms(last + 1)]);
    assert_eq!(bins.counts, [vec![2]]);
}
