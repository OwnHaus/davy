use super::*;
use crate::metrics::{Bounds, HashKey, SeriesKey, otlp_attributes};

const SECOND: i64 = 1_000_000_000;
/// 2027-01-15 08:00:00 UTC, a whole hour.
const NOW: i64 = 1_800_000_000;

fn point(kind: Kind, at: i64, value: Value) -> Point {
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    Point {
        project_id: 1,
        series: SeriesKey::new("requests", kind, "", attrs).expect("series"),
        at: at * SECOND,
        value,
        exemplar: None,
        stream: None,
        span: None,
    }
}

fn buckets(bounds: &[f64], counts: &[u64], sum: f64) -> Value {
    let bounds = Bounds::new(bounds, &HashKey::new([3; 32])).expect("bounds");
    let count = counts.iter().sum();
    Value::buckets(bounds, counts.to_vec(), count, Some(sum), None, None).expect("value")
}

fn one(point: &Point) -> Row {
    let mut shares = shares(point);
    assert_eq!(shares.len(), 1);
    shares.remove(0).1
}

#[test]
fn a_gauge_reading_fills_every_field_but_the_buckets() {
    let mut p = point(Kind::Gauge, NOW + 10, Value::Gauge(4.5));
    p.stream = Some(9);
    let row = one(&p);
    assert_eq!(
        (row.count, row.sum, row.min, row.max),
        (1, Some(4.5), Some(4.5), Some(4.5))
    );
    assert_eq!(
        (row.last, row.last_at),
        (Some(4.5), Some((NOW + 10) * 1_000))
    );
    assert_eq!((row.writers(), row.buckets.len()), (1, 0));
}

#[test]
fn a_measure_lands_in_its_log_bucket() {
    let row = one(&point(Kind::Histogram, NOW, Value::Measure(3.0)));
    assert_eq!((row.count, row.sum), (1, Some(3.0)));
    assert_eq!(row.buckets, vec![(hist::log_bucket(3.0), 1)]);
}

#[test]
fn a_spread_increment_is_split_evenly_with_the_remainder_in_the_latest() {
    let mut p = point(Kind::Counter, NOW + 150, Value::Count(6.0));
    p.span = Some((NOW, NOW + 120));
    let got: Vec<(i64, Option<f64>)> = shares(&p).into_iter().map(|(m, r)| (m, r.sum)).collect();
    assert_eq!(
        got,
        vec![
            (NOW, Some(2.0)),
            (NOW + 60, Some(2.0)),
            (NOW + 120, Some(2.0))
        ]
    );

    // 4 and 3 over three minutes: 1, 1, 2 and 1, 1, 1.
    let mut p = point(Kind::Histogram, NOW + 150, buckets(&[1.0], &[4, 3], 9.0));
    p.span = Some((NOW, NOW + 120));
    let got: Vec<(u64, Vec<(u32, u64)>)> = shares(&p)
        .into_iter()
        .map(|(_, r)| (r.count, r.buckets))
        .collect();
    assert_eq!(
        got,
        vec![
            (2, vec![(0, 1), (1, 1)]),
            (2, vec![(0, 1), (1, 1)]),
            (3, vec![(0, 2), (1, 1)]),
        ]
    );
}

#[test]
fn a_spread_split_adds_up_to_the_whole() {
    let mut p = point(
        Kind::Histogram,
        NOW,
        buckets(&[1.0, 5.0], &[7, 0, 11], 30.0),
    );
    p.span = Some((NOW - 3_540, NOW));
    let shares = shares(&p);
    assert_eq!(shares.len(), 60);
    let mut whole = Row::empty(Kind::Histogram);
    for (_, share) in &shares {
        whole.merge(share);
    }
    assert_eq!((whole.count, whole.buckets), (18, vec![(0, 7), (2, 11)]));
    assert!((whole.sum.unwrap() - 30.0).abs() < 1e-9);
}

#[test]
fn three_streams_of_one_gauge_make_three_writers() {
    let mut row = Row::empty(Kind::Gauge);
    for (stream, v) in [(1, 1.0), (2, 2.0), (3, 3.0), (2, 4.0)] {
        let mut p = point(Kind::Gauge, NOW, Value::Gauge(v));
        p.stream = Some(stream);
        row.merge(&one(&p));
    }
    assert_eq!((row.writers(), row.count), (3, 4));
}

#[test]
fn a_staleness_marker_ends_last_in_any_order() {
    let reading = one(&point(Kind::Gauge, NOW + 10, Value::Gauge(5.0)));
    let stale = one(&point(Kind::Gauge, NOW + 20, Value::Stale));
    for (a, b) in [(&reading, &stale), (&stale, &reading)] {
        let mut row = a.clone();
        row.merge(b);
        assert_eq!((row.last, row.last_at), (None, Some((NOW + 20) * 1_000)));
        assert_eq!(
            (row.count, row.max),
            (1, Some(5.0)),
            "the reading still counts"
        );
    }
    let later = one(&point(Kind::Gauge, NOW + 30, Value::Gauge(6.0)));
    let mut row = stale;
    row.merge(&later);
    assert_eq!(row.last, Some(6.0), "a later reading starts it again");
}

#[test]
fn two_rows_merge_in_any_order_to_one() {
    let a = one(&point(Kind::Histogram, NOW, buckets(&[1.0], &[2, 1], 4.0)));
    let b = one(&point(Kind::Histogram, NOW, buckets(&[1.0], &[0, 3], 9.0)));
    let (mut ab, mut ba) = (a.clone(), b.clone());
    ab.merge(&b);
    ba.merge(&a);
    assert_eq!(ab, ba);
    assert_eq!(
        (ab.count, ab.sum, ab.buckets),
        (6, Some(13.0), vec![(0, 2), (1, 4)])
    );
}
