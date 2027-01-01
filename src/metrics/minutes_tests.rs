use super::*;
use crate::metrics::{
    Bounds, Kind, Point, SeriesKey, Value, otlp_attributes,
    store::{self, Stored},
};
use std::path::PathBuf;

#[path = "minutes_fail_tests.rs"]
mod fail;
#[path = "minutes_lost_tests.rs"]
mod lost;
#[path = "minutes_mark_tests.rs"]
mod marks;
#[path = "minutes_segment_tests.rs"]
mod segments;

/// 2027-01-15 08:00:00 UTC, a whole hour, unix seconds.
const NOW: i64 = 1_800_000_000;
const HOUR: i64 = 3_600;
const KEY: [u8; 32] = [7; 32];

fn root(name: &str) -> PathBuf {
    crate::test_support::scratch(name).join("metrics")
}

fn start(root: &Path, now: i64) -> State {
    start_with(root, Limits::default(), now)
}

fn start_with(root: &Path, limits: Limits, now: i64) -> State {
    State::start(root, HashKey::new(KEY), limits, now * NS).expect("start")
}

fn point(name: &str, kind: Kind, at: i64, value: Value) -> Point {
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    Point {
        project_id: 1,
        series: SeriesKey::new(name, kind, "", attrs).expect("series"),
        at: at * NS,
        value,
        exemplar: None,
        stream: None,
        span: None,
    }
}

fn count(name: &str, at: i64, v: f64) -> Point {
    point(name, Kind::Counter, at, Value::Count(v))
}

fn buckets(bounds: &[f64], counts: &[u64], sum: f64, min: f64, max: f64) -> Value {
    let bounds = Bounds::new(bounds, &HashKey::new(KEY)).expect("bounds");
    let n = counts.iter().sum();
    Value::buckets(bounds, counts.to_vec(), n, Some(sum), Some(min), Some(max)).expect("value")
}

fn add(state: &mut State, points: Vec<Point>, now: i64) {
    let batch = Batch {
        points,
        noisy: Vec::new(),
    };
    state.add(&batch, now * NS).expect("add");
}

fn tick(state: &mut State, now: i64) {
    state.tick(&Refusals::default(), now * NS).expect("tick");
}

fn day(at: i64) -> Date {
    day_of(at * NS)
}

/// The committed rows of kind `doc` in `[from, to)` of the open segment
/// of `from`'s day, none when it has none: a day opens at its first write.
fn rows(state: &State, doc: Doc, from: i64, to: i64) -> Vec<Stored> {
    state.segment(day(from)).map_or_else(Vec::new, |segment| {
        store::rows(segment, doc, from, to).expect("rows")
    })
}

/// `rows` folded per series and bounds id.
fn folded(rows: &[Stored]) -> Folded {
    let mut out = Folded::new();
    for s in rows {
        hours::fold(&mut out, (s.series, s.bounds), &s.row);
    }
    out
}

/// Time, series and sum of each row, in that order: rows of one series
/// and time come in no set order.
fn sums(rows: &[Stored]) -> Vec<(i64, u64, Option<f64>)> {
    let mut out: Vec<_> = rows.iter().map(|s| (s.at, s.series, s.row.sum)).collect();
    out.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    out
}

#[test]
fn each_kind_makes_its_row() {
    let dir = root("minutes-kinds");
    let mut state = start(&dir, NOW);
    let mut gauge = point("heat", Kind::Gauge, NOW + 10, Value::Gauge(4.0));
    gauge.stream = Some(9);
    add(
        &mut state,
        vec![
            count("sent", NOW + 10, 2.5),
            gauge,
            point("took", Kind::Histogram, NOW + 20, Value::Measure(3.0)),
            point(
                "size",
                Kind::Histogram,
                NOW + 30,
                buckets(&[1.0, 10.0], &[1, 2, 0], 12.0, 0.5, 9.0),
            ),
        ],
        NOW + 40,
    );
    tick(&mut state, NOW + 119);
    assert_eq!(
        rows(&state, Doc::Minute, NOW, NOW + 60),
        [],
        "not closed yet"
    );
    tick(&mut state, NOW + 120);

    let mut sent = Row::empty(Kind::Counter);
    sent.sum = Some(2.5);
    let mut heat = Row::empty(Kind::Gauge);
    (heat.count, heat.sum, heat.min, heat.max) = (1, Some(4.0), Some(4.0), Some(4.0));
    (heat.last, heat.last_at, heat.writers) = (Some(4.0), Some((NOW + 10) * 1_000), 1);
    let mut took = Row::empty(Kind::Histogram);
    (took.count, took.sum, took.min, took.max) = (1, Some(3.0), Some(3.0), Some(3.0));
    took.buckets = vec![(crate::metrics::hist::log_bucket(3.0), 1)];
    let mut size = Row::empty(Kind::Histogram);
    (size.count, size.sum, size.min, size.max) = (3, Some(12.0), Some(0.5), Some(9.0));
    size.buckets = vec![(0, 1), (1, 2)];
    let got: Vec<(u64, u64, Row)> = rows(&state, Doc::Minute, NOW, NOW + 60)
        .into_iter()
        .map(|s| (s.series, s.bounds, s.row))
        .collect();
    assert_eq!(
        got,
        [(1, 0, sent), (2, 0, heat), (3, 0, took), (4, 1, size)]
    );
}

#[test]
fn three_streams_of_one_gauge_store_three_writers() {
    let dir = root("minutes-writers");
    let mut state = start(&dir, NOW);
    let points = (1..=3)
        .map(|s| {
            let mut p = point("heat", Kind::Gauge, NOW + s, Value::Gauge(1.0));
            p.stream = Some(s.cast_unsigned());
            p
        })
        .collect();
    add(&mut state, points, NOW + 5);
    tick(&mut state, NOW + 120);
    let got = rows(&state, Doc::Minute, NOW, NOW + 60);
    assert_eq!((got.len(), got[0].row.writers, got[0].row.count), (1, 3, 3));
}

#[test]
fn a_late_hour_row_counts_the_most_writers_of_a_minute() {
    let dir = root("minutes-late-writers");
    let now = NOW + 400;
    let mut state = start(&dir, now);
    let points = [(1, 10), (2, 70)]
        .map(|(stream, at)| {
            let mut p = point("heat", Kind::Gauge, NOW - HOUR + at, Value::Gauge(1.0));
            p.stream = Some(stream);
            p
        })
        .to_vec();
    add(&mut state, points, now);
    tick(&mut state, now);
    let hour = rows(&state, Doc::Hour, NOW - HOUR, NOW);
    assert_eq!(hour.len(), 1);
    assert_eq!(hour[0].row.writers, 1, "one stream in each minute");
    let minutes = rows(&state, Doc::Minute, NOW - HOUR, NOW);
    assert_eq!(folded(&minutes)[&(1, 0)].writers, 1, "as a build from disk");
}

#[test]
fn written_minutes_give_back_every_byte_they_held() {
    let dir = root("minutes-bytes");
    let mut state = start(&dir, NOW);
    for m in 0..3 {
        let at = NOW + m * 60 + 10;
        let mut gauge = point("heat", Kind::Gauge, at, Value::Gauge(1.0));
        gauge.stream = Some(1);
        let measure = point("took", Kind::Histogram, at, Value::Measure(3.0));
        add(&mut state, vec![gauge, count("sent", at, 1.0), measure], at);
        assert!(state.bytes() > 0);
        tick(&mut state, at);
    }
    tick(&mut state, NOW + 300);
    assert_eq!(state.bytes(), 0);
}

#[test]
fn a_point_out_of_the_window_is_dropped() {
    let dir = root("minutes-window");
    let mut state = start(&dir, NOW);
    let old = NOW - BEHIND - MINUTE;
    add(&mut state, vec![count("sent", old, 1.0)], NOW);
    tick(&mut state, NOW + 120);
    assert!(state.segment(day(old)).is_none(), "its day is never opened");
    assert_eq!(state.bytes(), 0);
}

#[test]
fn a_late_point_makes_a_second_row_and_an_hour_delta() {
    let dir = root("minutes-late");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    tick(&mut state, NOW + 120);
    tick(&mut state, NOW + HOUR + hours::BUILD_AFTER);
    assert_eq!(
        sums(&rows(&state, Doc::Hour, NOW, NOW + 1)),
        [(NOW, 1, Some(1.0))]
    );

    add(
        &mut state,
        vec![count("sent", NOW + 30, 2.0)],
        NOW + 2 * HOUR,
    );
    tick(&mut state, NOW + 2 * HOUR);
    let minutes = rows(&state, Doc::Minute, NOW, NOW + 60);
    assert_eq!(sums(&minutes), [(NOW, 1, Some(1.0)), (NOW, 1, Some(2.0))]);
    assert_eq!(
        folded(&minutes)[&(1, 0)].sum,
        Some(3.0),
        "a read merges them"
    );
    let hour = rows(&state, Doc::Hour, NOW, NOW + 1);
    assert_eq!(sums(&hour), [(NOW, 1, Some(1.0)), (NOW, 1, Some(2.0))]);
    assert_eq!(folded(&hour), folded(&minutes));
}

#[test]
fn a_spread_point_across_a_closed_hour_writes_one_hour_row_each() {
    let dir = root("minutes-spread");
    let mut state = start(&dir, NOW - 2 * HOUR);
    // Four minutes, two before 08:00 and two after: 1.5 each.
    let mut spread = count("sent", NOW + 60, 6.0);
    spread.span = Some((NOW - 120, NOW + 60));
    add(&mut state, vec![spread], NOW + 2 * HOUR);
    assert_eq!(
        rows(&state, Doc::Hour, NOW - HOUR, NOW + 1),
        [],
        "nothing committed"
    );
    tick(&mut state, NOW + 2 * HOUR);

    let minutes = rows(&state, Doc::Minute, NOW - HOUR, NOW + HOUR);
    assert_eq!(
        sums(&minutes),
        [
            (NOW - 120, 1, Some(1.5)),
            (NOW - 60, 1, Some(1.5)),
            (NOW, 1, Some(1.5)),
            (NOW + 60, 1, Some(1.5)),
        ]
    );
    let hours = rows(&state, Doc::Hour, NOW - HOUR, NOW + 1);
    assert_eq!(
        sums(&hours),
        [(NOW - HOUR, 1, Some(3.0)), (NOW, 1, Some(3.0))]
    );
    let segment = state.segment(day(NOW)).expect("open");
    assert!(segment.marked.contains(&(NOW - HOUR)) && segment.marked.contains(&NOW));
    assert!(segment.unbuilt.is_empty());
}

#[test]
fn two_bounds_in_one_series_and_minute_stay_two_rows() {
    let dir = root("minutes-bounds");
    let mut state = start(&dir, NOW);
    add(
        &mut state,
        vec![
            point(
                "size",
                Kind::Histogram,
                NOW + 1,
                buckets(&[1.0, 10.0], &[1, 0, 0], 0.5, 0.5, 0.5),
            ),
            point(
                "size",
                Kind::Histogram,
                NOW + 2,
                buckets(&[1.0, 5.0, 10.0], &[0, 1, 0, 0], 2.0, 2.0, 2.0),
            ),
            point(
                "size",
                Kind::Histogram,
                NOW + 3,
                buckets(&[1.0, 10.0], &[0, 1, 0], 4.0, 4.0, 4.0),
            ),
        ],
        NOW + 5,
    );
    tick(&mut state, NOW + 120);
    let got: Vec<(u64, u64, u64)> = rows(&state, Doc::Minute, NOW, NOW + 60)
        .iter()
        .map(|s| (s.series, s.bounds, s.row.count))
        .collect();
    assert_eq!(got, [(1, 1, 2), (1, 2, 1)]);
}

#[test]
fn the_memory_bound_makes_more_rows_with_the_same_totals() {
    let run = |name: &str, limits: Limits| {
        let dir = root(name);
        let mut state = start_with(&dir, limits, NOW);
        for (i, v) in [1.0, 2.0, 4.0].into_iter().enumerate() {
            let at = NOW + 10 + i64::try_from(i).unwrap();
            add(
                &mut state,
                vec![
                    count("sent", at, v),
                    point("heat", Kind::Gauge, at, Value::Gauge(v)),
                    point("took", Kind::Histogram, at, Value::Measure(v)),
                ],
                NOW + 20,
            );
        }
        tick(&mut state, NOW + 120);
        rows(&state, Doc::Minute, NOW, NOW + 60)
    };
    let whole = run("minutes-unbounded", Limits::default());
    let bound = Limits {
        accumulators: 1,
        maps: MAPS,
    };
    let split = run("minutes-bounded", bound);
    assert_eq!((whole.len(), split.len()), (3, 9));
    assert_eq!(folded(&whole), folded(&split));
}

#[test]
fn a_kill_between_a_minute_and_its_hour_leaves_the_hour_for_the_next_start() {
    let dir = root("minutes-kill");
    let mut state = start(&dir, NOW);
    add(
        &mut state,
        vec![count("sent", NOW + 10, 1.0), count("sent", NOW + 70, 2.0)],
        NOW + 80,
    );
    tick(&mut state, NOW + 180);
    assert_eq!(rows(&state, Doc::Minute, NOW, NOW + HOUR).len(), 2);
    drop(state);

    let state = start(&dir, NOW + HOUR + hours::BUILD_AFTER);
    let hour = rows(&state, Doc::Hour, NOW, NOW + 1);
    assert_eq!(
        sums(&hour),
        [(NOW, 1, Some(3.0))],
        "built whole at the start"
    );
    let segment = state.segment(day(NOW)).expect("open");
    assert!(segment.marked.contains(&NOW) && segment.unbuilt.is_empty());
}

/// A xorshift, so the random points are the same every run.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn int(&mut self, n: u64) -> f64 {
        f64::from(u32::try_from(self.below(n)).unwrap())
    }
}

/// A random point at `minute`, of whole values so any order of a fold
/// adds up to the same.
fn random_point(r: &mut Random, minute: i64) -> Point {
    let at = minute + i64::try_from(r.below(60)).unwrap();
    let name = ["a", "b"][usize::try_from(r.below(2)).unwrap()];
    match r.below(6) {
        0 => count(name, at, r.int(100)),
        1 => {
            let mut p = count(name, at, 4.0 * r.int(25));
            p.span = Some((minute - 180, minute));
            p
        }
        2 => point(name, Kind::Gauge, at, Value::Gauge(r.int(100))),
        3 => point(name, Kind::Gauge, at, Value::Stale),
        4 => point(name, Kind::Histogram, at, Value::Measure(r.int(1_000))),
        _ => {
            let counts = [r.below(5), r.below(5), r.below(5)];
            let bounds = if r.below(2) == 0 {
                [1.0, 10.0]
            } else {
                [2.0, 20.0]
            };
            let value = buckets(&bounds, &counts, r.int(100), 0.0, 50.0);
            point(name, Kind::Histogram, at, value)
        }
    }
}

#[test]
fn minute_rows_add_up_to_the_hour_rows_over_random_points() {
    let dir = root("minutes-random");
    let mut state = start(&dir, NOW);
    let mut r = Random(0x9e37_79b9_7f4a_7c15);
    for step in 0..180 {
        let now = NOW + step * MINUTE + 30;
        let points = (0..6)
            .map(|_| {
                let back = i64::try_from(r.below(40)).unwrap().min(step);
                random_point(&mut r, NOW + (step - back) * MINUTE)
            })
            .collect();
        add(&mut state, points, now);
        tick(&mut state, now);
    }
    tick(&mut state, NOW + 4 * HOUR + hours::BUILD_AFTER);
    let mut seen = 0;
    for hour in [NOW, NOW + HOUR, NOW + 2 * HOUR] {
        let minutes = rows(&state, Doc::Minute, hour, hour + HOUR);
        let hours = rows(&state, Doc::Hour, hour, hour + 1);
        assert!(hours.len() >= 8, "every kind in every hour");
        assert_eq!(folded(&hours), folded(&minutes), "the hour at {hour}");
        seen += minutes.len();
    }
    assert!(seen > 500, "{seen} minute rows");
}
