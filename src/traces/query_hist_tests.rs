use super::{BUCKETS, Counts, EDGES, FEW, Histogram, bucket};

const DAY: u64 = 86_400_000_000_000;

fn of(durations: impl IntoIterator<Item = u64>) -> Histogram {
    let mut h = Histogram::new();
    for d in durations {
        h.add(d);
    }
    h
}

/// The `p`th percentile of `sorted` by nearest rank, exactly.
fn exact(sorted: &[u64], p: u64) -> u64 {
    let n = u64::try_from(sorted.len()).unwrap();
    let rank = (p * n).div_ceil(100).max(1);
    sorted[usize::try_from(rank - 1).unwrap()]
}

#[test]
fn a_duration_falls_between_the_edges_of_its_bucket() {
    assert_eq!(BUCKETS, 1_373);
    assert_eq!((bucket(0), bucket(999), bucket(1_000)), (0, 0, 1));
    assert_eq!((bucket(1_019), bucket(1_020)), (1, 2));
    assert_eq!(EDGES[EDGES.len() - 1], 617_782_334_651_718);
    assert_eq!((bucket(7 * DAY), bucket(8 * DAY)), (1_370, 1_372));
    assert_eq!(bucket(u64::MAX), 1_372);
    for (i, &edge) in EDGES.iter().enumerate() {
        assert_eq!((bucket(edge - 1), bucket(edge)), (i, i + 1), "edge {edge}");
    }
}

#[test]
fn percentiles_are_within_one_percent_of_the_exact_ones() {
    // 1 µs to 10 ms in steps of 1 µs: exactly 5, 9.5 and 9.9 ms.
    let h = of((1..=10_000).map(|i| i * 1_000));
    let got = [50, 95, 99, 100, 1].map(|p| h.percentile(p));
    assert_eq!(got, [5_039_344, 9_496_847, 9_880_520, 10_000_000, 99_894]);
    assert_eq!((h.len(), h.max()), (10_000, 10_000_000));
    // Every percentile of spread and bunched durations.
    let spreads: [Vec<u64>; 3] = [
        (1..=5_000).map(|i| i * i * 7_919).collect(),
        (0..2_000).map(|i| 1_000 + i % 17).collect(),
        (1..=3_000).map(|i| 2_000_000 + i * 997).collect(),
    ];
    for mut durations in spreads {
        let h = of(durations.iter().copied());
        durations.sort_unstable();
        for p in 1..=100 {
            let (got, want) = (h.percentile(p), exact(&durations, p));
            assert!(got.abs_diff(want) * 100 <= want, "p{p}: {got} for {want}");
        }
    }
}

#[test]
fn zero_durations_give_zero_and_short_ones_stay_within_what_was_seen() {
    let zeros = of([0, 0, 0]);
    let got = [50, 95, 99].map(|p| zeros.percentile(p));
    assert_eq!((got, zeros.max()), ([0, 0, 0], 0));
    let short = of([0, 0, 999]);
    assert_eq!([50, 100].map(|p| short.percentile(p)), [500, 500]);
    let one = of([700]);
    assert_eq!(one.percentile(50), 700);
    assert_eq!(
        (Histogram::new().percentile(50), Histogram::new().max()),
        (0, 0)
    );
}

#[test]
fn spans_over_seven_days_answer_the_longest_seen() {
    let long = of([8 * DAY, 9 * DAY]);
    assert_eq!([50, 95, 99].map(|p| long.percentile(p)), [9 * DAY; 3]);
    let mixed = of([1_000_000, 8 * DAY]);
    assert_eq!([50, 99].map(|p| mixed.percentile(p)), [1_000_000, 8 * DAY]);
}

#[test]
fn a_full_bucket_stays_full() {
    let mut h = of([5]);
    h.counts = Counts::Few(vec![(0, u32::MAX)]);
    h.add(5);
    assert_eq!(h.len(), u64::from(u32::MAX));
    let mut all = Box::new([0; BUCKETS]);
    all[0] = u32::MAX;
    h.counts = Counts::All(all);
    h.add(5);
    assert_eq!(h.len(), u64::from(u32::MAX));
}

#[test]
fn a_histogram_past_its_short_list_keeps_every_count() {
    // One duration inside each bucket from bucket 1 up, each counted
    // twice; an edge itself answers just over 1% off.
    let durations: Vec<u64> = EDGES.iter().take(FEW + 4).map(|e| e + e / 100).collect();
    let mut h = Histogram::new();
    for (n, &d) in durations.iter().chain(&durations).enumerate() {
        h.add(d);
        let few = matches!(h.counts, Counts::Few(_));
        assert_eq!(few, n < FEW, "after {} adds", n + 1);
    }
    assert_eq!(h.len(), 2 * u64::try_from(FEW + 4).unwrap());
    let mut sorted: Vec<u64> = durations.iter().chain(&durations).copied().collect();
    sorted.sort_unstable();
    for p in [1, 25, 50, 75, 99, 100] {
        let (got, want) = (h.percentile(p), exact(&sorted, p));
        assert!(got.abs_diff(want) * 100 <= want, "p{p}: {got} for {want}");
    }
    // The same spans in a histogram that held them all from the start.
    let mut all = Histogram::new();
    all.counts = Counts::All(Box::new([0; BUCKETS]));
    for &d in durations.iter().chain(&durations) {
        all.add(d);
    }
    assert_eq!(h, all);
}
