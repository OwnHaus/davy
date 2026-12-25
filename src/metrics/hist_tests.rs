use super::*;

fn q(value: f64, bound: Bound) -> Quantile {
    Quantile { value, bound }
}

/// Adds a row whose count is that of its buckets.
fn row(
    merge: &mut Merge,
    grid: Grid<'_>,
    buckets: &[(u32, u64)],
    min: Option<f64>,
    max: Option<f64>,
) -> Result<()> {
    let count = buckets.iter().map(|b| b.1).sum();
    merge.add(grid, count, buckets, min, max)
}

fn close(got: Option<Quantile>, want: f64) {
    let got = got.expect("a percentile");
    assert_eq!(got.bound, Bound::Exact);
    assert!(
        (got.value - want).abs() < 1e-9,
        "{} is not {want}",
        got.value
    );
}

#[test]
fn log_buckets_span_1e_minus_9_to_1e18_each_way() {
    assert_eq!(ZERO, 3_141);
    assert_eq!(LOG_BUCKETS, 6_283);
    let top = EDGES[SIDE as usize];
    assert!((1.0e18..1.02e18).contains(&top), "{top}");

    assert_eq!(log_bucket(0.0), ZERO);
    assert_eq!(log_bucket(-0.0), ZERO);
    assert_eq!(log_bucket(9.9e-10), ZERO);
    assert_eq!(log_bucket(1e-9), ZERO + 1);
    assert_eq!(log_bucket(-1e-9), ZERO - 1);
    assert_eq!(log_bucket(f64::MAX), LOG_BUCKETS - 1);
    assert_eq!(log_bucket(-f64::MAX), 0);
    assert_eq!(log_bucket(2e18), LOG_BUCKETS - 1);

    assert_eq!(log_interval(ZERO), Some((-1e-9, 1e-9)));
    assert_eq!(log_interval(ZERO + 1), Some((1e-9, 1e-9 * 1.02)));
    assert_eq!(log_interval(0), Some((f64::NEG_INFINITY, -top)));
    assert_eq!(log_interval(LOG_BUCKETS - 1), Some((top, f64::INFINITY)));
    assert_eq!(log_interval(LOG_BUCKETS), None);
}

#[test]
fn explicit_buckets_are_open_at_both_ends() {
    let grid = Grid::Explicit(&[0.0, 10.0, 100.0]);
    assert_eq!(grid.interval(0), Some((f64::NEG_INFINITY, 0.0)));
    assert_eq!(grid.interval(1), Some((0.0, 10.0)));
    assert_eq!(grid.interval(2), Some((10.0, 100.0)));
    assert_eq!(grid.interval(3), Some((100.0, f64::INFINITY)));
    assert_eq!(grid.interval(4), None);
    assert_eq!(
        Grid::Explicit(&[]).interval(0),
        Some((f64::NEG_INFINITY, f64::INFINITY))
    );
}

/// Over values from 1e-9 to 1e18 of both signs: each lies in its
/// bucket, a bucket is at most 2% wide, the p50 of a value alone, the
/// middle of its bucket, is within 1% of it, and every other percentile
/// of it, interpolated in the bucket, within 2%.
#[test]
fn log_buckets_hold_a_value_within_1_percent_over_a_sweep() {
    let mut m = 1e-9;
    let mut checked = 0;
    while m < 1e18 {
        for v in [m, -m] {
            let index = log_bucket(v);
            let (lo, hi) = log_interval(index).expect("an interval");
            assert!(lo <= v && v <= hi, "{v} is not in [{lo}, {hi}]");
            assert!(hi.abs().max(lo.abs()) <= lo.abs().min(hi.abs()) * 1.02 * (1.0 + 1e-12));

            let mut merge = Merge::new();
            merge
                .add(Grid::Log, 1, &[(index, 1)], None, None)
                .expect("add");
            for (q, most) in [
                (0.01, 0.02),
                (0.25, 0.02),
                (0.5, 0.01),
                (0.75, 0.02),
                (0.95, 0.02),
                (0.99, 0.02),
                (1.0, 0.02),
            ] {
                let got = merge.percentile(q).expect("percentile");
                assert_eq!(got.bound, Bound::Exact);
                let off = ((got.value - v) / v).abs();
                assert!(off <= most + 1e-12, "p{q} {} of {v}", got.value);
            }
        }
        m *= 1.013;
        checked += 1;
    }
    assert!(checked > 3_000, "{checked}");
}

/// The lone value 100 reads as p50 100.91 and p99 101.89: within 1% and
/// 2% of it.
#[test]
fn a_lone_value_reads_within_1_percent_at_p50_and_2_at_others() {
    let mut merge = Merge::new();
    merge
        .add(Grid::Log, 1, &[(log_bucket(100.0), 1)], None, None)
        .expect("add");
    let p50 = merge.percentile(0.5).expect("p50").value;
    let p99 = merge.percentile(0.99).expect("p99").value;
    assert!((100.9..100.92).contains(&p50), "{p50}");
    assert!((101.88..101.9).contains(&p99), "{p99}");
}

#[test]
fn explicit_percentiles_interpolate_within_buckets() {
    // 5 values in (0, 10] and 5 in (10, 100]: p50 is the shared edge, p95
    // is 4.5 of the 5 values into (10, 100], 10 + 0.9 * 90.
    let mut merge = Merge::new();
    row(
        &mut merge,
        Grid::Explicit(&[0.0, 10.0, 100.0]),
        &[(1, 5), (2, 5)],
        None,
        None,
    )
    .expect("add");
    assert_eq!(merge.count(), 10);
    assert!(merge.explicit());
    close(merge.percentile(0.5), 10.0);
    close(merge.percentile(0.95), 91.0);
    close(merge.percentile(0.1), 2.0);
    close(merge.percentile(1.0), 100.0);
}

#[test]
fn log_percentiles_interpolate_within_buckets() {
    // 1, 2, 3, 4 once each: p50 is the top of 2's bucket.
    let mut merge = Merge::new();
    let buckets: Vec<_> = [1.0, 2.0, 3.0, 4.0]
        .iter()
        .map(|v| (log_bucket(*v), 1))
        .collect();
    row(&mut merge, Grid::Log, &buckets, None, None).expect("add");
    assert!(!merge.explicit());
    let (_, top_of_2) = log_interval(log_bucket(2.0)).expect("interval");
    close(merge.percentile(0.5), top_of_2);
    // p75 is the top of 3's bucket, p100 the top of 4's.
    let (_, top_of_3) = log_interval(log_bucket(3.0)).expect("interval");
    close(merge.percentile(0.75), top_of_3);
    assert!((top_of_3 - 3.0).abs() < 3.0 * 0.02);

    // With min and max the ends are the values themselves.
    let mut merge = Merge::new();
    row(&mut merge, Grid::Log, &buckets, Some(1.0), Some(4.0)).expect("add");
    close(merge.percentile(1.0), 4.0);
    close(
        merge.percentile(0.01),
        1.0 + 0.04 * (log_interval(log_bucket(1.0)).expect("i").1 - 1.0),
    );
}

#[test]
fn rows_with_different_bounds_merge() {
    // 4 in (0, 10] and 2 in (0, 5], 2 in (5, 20]: over (0, 5] the density
    // is 0.4 + 0.4, so 4 values lie below 5; past it 0.4 + 2/15 a unit,
    // and the 6th value is 2 / (8/15) = 3.75 further, at 8.75.
    let mut merge = Merge::new();
    row(
        &mut merge,
        Grid::Explicit(&[0.0, 10.0]),
        &[(1, 4)],
        None,
        None,
    )
    .expect("a");
    row(
        &mut merge,
        Grid::Explicit(&[0.0, 5.0, 20.0]),
        &[(1, 2), (2, 2)],
        None,
        None,
    )
    .expect("b");
    assert_eq!(merge.count(), 8);
    close(merge.percentile(0.5), 5.0);
    close(merge.percentile(0.75), 8.75);
    close(merge.percentile(1.0), 20.0);

    // A log row merges with them too, and the answer stays explicit.
    row(&mut merge, Grid::Log, &[(log_bucket(50.0), 2)], None, None).expect("log");
    assert_eq!(merge.count(), 10);
    assert!(merge.explicit());
    let p100 = merge.percentile(1.0).expect("p100");
    assert!((p100.value - 50.0).abs() < 1.0, "{}", p100.value);
}

#[test]
fn intervals_are_clamped_to_min_and_max() {
    // (0, 10] 5, (10, 100] 4, (100, inf) 1 with min 2 and max 150.
    let grid = Grid::Explicit(&[0.0, 10.0, 100.0]);
    let mut merge = Merge::new();
    row(
        &mut merge,
        grid,
        &[(1, 5), (2, 4), (3, 1)],
        Some(2.0),
        Some(150.0),
    )
    .expect("add");
    close(merge.percentile(0.1), 2.0 + 1.0 / (5.0 / 8.0));
    close(merge.percentile(0.99), 100.0 + 0.9 * 50.0);
    close(merge.percentile(1.0), 150.0);

    // A bucket wholly below min or above max is a value at it.
    let mut merge = Merge::new();
    row(&mut merge, grid, &[(1, 1), (3, 1)], Some(20.0), Some(50.0)).expect("add");
    assert_eq!(merge.percentile(0.5), Some(q(20.0, Bound::Exact)));
    assert_eq!(merge.percentile(1.0), Some(q(50.0, Bound::Exact)));

    // min equal to max is that value.
    let mut merge = Merge::new();
    row(&mut merge, grid, &[(1, 3)], Some(7.0), Some(7.0)).expect("add");
    assert_eq!(merge.percentile(0.5), Some(q(7.0, Bound::Exact)));

    // An open low end with min is spread from it.
    let mut merge = Merge::new();
    row(&mut merge, grid, &[(0, 2), (1, 2)], Some(-4.0), None).expect("add");
    close(merge.percentile(0.25), -2.0);
}

#[test]
fn an_open_end_without_min_and_max_is_a_bound() {
    // 1 of 10 in (100, inf) and no max: p99 is at least 100.
    let grid = Grid::Explicit(&[0.0, 10.0, 100.0]);
    let mut merge = Merge::new();
    row(&mut merge, grid, &[(1, 5), (2, 4), (3, 1)], None, None).expect("add");
    assert_eq!(merge.percentile(0.99), Some(q(100.0, Bound::AtLeast)));
    close(merge.percentile(0.9), 100.0);

    // 5 of 10 in (-inf, 0] and no min: p10 is at most 0.
    let mut merge = Merge::new();
    row(&mut merge, grid, &[(0, 5), (1, 5)], None, None).expect("add");
    assert_eq!(merge.percentile(0.1), Some(q(0.0, Bound::AtMost)));
    assert_eq!(merge.percentile(0.5), Some(q(0.0, Bound::AtMost)));
    close(merge.percentile(0.6), 2.0);

    // Log overflow buckets read the same.
    let mut merge = Merge::new();
    row(&mut merge, Grid::Log, &[(LOG_BUCKETS - 1, 1)], None, None).expect("add");
    let top = EDGES[SIDE as usize];
    assert_eq!(merge.percentile(0.99), Some(q(top, Bound::AtLeast)));
}

#[test]
fn rows_without_buckets_answer_no_percentile() {
    let mut merge = Merge::new();
    assert_eq!(merge.percentile(0.5), None);
    merge.add_no_buckets();
    merge
        .add(Grid::Explicit(&[0.0]), 5, &[], None, None)
        .expect("empty");
    // One bucket open at both ends, without min or max, places nothing.
    row(&mut merge, Grid::Explicit(&[]), &[(0, 3)], None, None).expect("open");
    assert_eq!(merge.no_buckets(), 3);
    assert_eq!(merge.count(), 0);
    assert_eq!(merge.percentile(0.5), None);

    // With min and max it does.
    row(
        &mut merge,
        Grid::Explicit(&[]),
        &[(0, 2)],
        Some(1.0),
        Some(3.0),
    )
    .expect("open");
    close(merge.percentile(0.5), 2.0);
    assert_eq!(merge.percentile(0.0), None);
    assert_eq!(merge.percentile(1.5), None);
    assert_eq!(merge.percentile(f64::NAN), None);
}

#[test]
fn a_bucket_past_the_grid_is_refused_whole() {
    let mut merge = Merge::new();
    let err = row(
        &mut merge,
        Grid::Explicit(&[1.0]),
        &[(0, 1), (2, 1)],
        None,
        None,
    )
    .expect_err("past");
    assert_eq!(err.to_string(), "bucket 2 is past the row's bounds");
    let err = row(&mut merge, Grid::Log, &[(LOG_BUCKETS, 1)], None, None).expect_err("past");
    assert_eq!(err.to_string(), "bucket 6283 is past the row's bounds");
    assert_eq!(merge.count(), 0);
    assert_eq!(merge.no_buckets(), 0);
}

#[test]
fn buckets_are_stored_sparse_with_index_steps() {
    assert_eq!(sparse(&[0, 3, 0, 0, 1]), [(1, 3), (4, 1)]);
    assert_eq!(sparse(&[0, 0]), []);

    let mut out = Vec::new();
    encode(&[(1, 3), (4, 1)], &mut out).expect("encode");
    assert_eq!(out, [1, 3, 3, 1]);

    // 3,141 is 0x0c45: 0xc5 0x18; a step of 159 is 0x9f 0x01; 200 is
    // 0xc8 0x01.
    let buckets = [(ZERO, 2), (3_300, 200)];
    let mut out = Vec::new();
    encode(&buckets, &mut out).expect("encode");
    assert_eq!(out, [0xc5, 0x18, 2, 0x9f, 0x01, 0xc8, 0x01]);
    assert_eq!(decode(&out).expect("decode"), buckets);
    assert_eq!(decode(&[]).expect("empty"), []);
}

#[test]
fn bad_sparse_buckets_are_refused() {
    let err = |bytes: &[u8]| decode(bytes).expect_err("refused").to_string();
    assert_eq!(err(&[1, 1, 0, 1]), "bucket index 1 repeated");
    assert_eq!(err(&[1, 0]), "bucket 1 with a count of 0");
    assert_eq!(
        err(&[0x80, 0x80, 0x80, 0x80, 0x10, 1]),
        "bucket index 4294967296 past u32"
    );
    assert_eq!(err(&[1]), "1 bytes wanted, 0 left");
    // Index 1, then a step of u64::MAX: refused, not wrapped to 0.
    assert_eq!(
        err(&[
            1, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01, 1
        ]),
        "bucket index 1 plus 18446744073709551615 past u32"
    );
    // A step that stays in u64 but passes u32.
    assert_eq!(
        err(&[0xff, 0xff, 0xff, 0xff, 0x0f, 1, 1, 1]),
        "bucket index 4294967296 past u32"
    );
}

#[test]
fn only_buckets_that_decode_are_encoded() {
    let mut out = vec![9];
    let err = encode(&[(4, 1), (1, 3)], &mut out).expect_err("unsorted");
    assert_eq!(err.to_string(), "bucket index 1 after 4");
    assert_eq!(out, [9]);
    let err = encode(&[(1, 1), (1, 3)], &mut out).expect_err("repeated");
    assert_eq!(err.to_string(), "bucket index 1 after 1");
    let err = encode(&[(1, 1), (2, 0)], &mut out).expect_err("zero");
    assert_eq!(err.to_string(), "bucket 2 with a count of 0");
    assert_eq!(out, [9]);
}
