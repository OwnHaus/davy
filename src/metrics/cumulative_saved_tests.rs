use super::*;
use crate::metrics::{
    Bounds, HashKey, Kind, Point, SeriesKey, Value,
    cumulative::{AHEAD, Cumulative, Draft},
    otlp_attributes,
};
use std::convert::Infallible;

const SECOND: i64 = 1_000_000_000;
/// 2027-01-15 08:00:00 UTC.
const NOW: i64 = 1_800_000_000 * SECOND;
const KEYS: Keys = Keys {
    streams: [1; 32],
    bounds: [2; 32],
};

fn draft(kind: Kind, id: u128, at: i64, value: Value) -> Draft {
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    Draft {
        point: Point {
            project_id: 7,
            series: SeriesKey::new("requests", kind, "", attrs).expect("series"),
            at,
            value,
            exemplar: None,
            stream: None,
            span: None,
        },
        cumulative: Some(Cumulative {
            id,
            start: NOW - 3_600 * SECOND,
        }),
    }
}

fn hist(at: i64, counts: &[u64]) -> Draft {
    let bounds = Bounds::new(&[1.0, 2.0], &HashKey::new(KEYS.bounds)).expect("bounds");
    let n = counts.iter().sum();
    let value = Value::buckets(bounds, counts.to_vec(), n, Some(4.0), None, None).expect("value");
    draft(Kind::Histogram, 2, at, value)
}

fn take(s: &mut Streams, drafts: Vec<Draft>, now: i64) -> Vec<Point> {
    let mut out = Vec::new();
    s.take(7, drafts, now, |batch| {
        out = batch.points;
        Ok::<_, Infallible>(())
    })
    .unwrap_or_else(|e| match e {});
    out
}

/// A state with a sum at 10 and a histogram at [1, 2, 0], both last
/// written a minute before [`NOW`].
fn state() -> Streams {
    let mut s = Streams::default();
    let at = NOW - 60 * SECOND;
    let first = vec![
        draft(Kind::Counter, 1, at, Value::Count(10.0)),
        hist(at, &[1, 2, 0]),
    ];
    assert!(take(&mut s, first, at).is_empty(), "baselines");
    s
}

#[test]
fn a_saved_state_reads_back_and_counts_on_from_its_last_values() {
    let saved = state().save(&KEYS, NOW);
    let (mut s, keys) = Streams::load(&saved, BUDGET_FOR_TESTS, NOW + 5 * SECOND).expect("load");
    assert_eq!(keys, KEYS);
    assert_eq!(s.len(7), 2);
    assert_eq!(s.horizon(7), Some(NOW - 60 * SECOND + AHEAD));
    let next = vec![
        draft(Kind::Counter, 1, NOW, Value::Count(14.0)),
        hist(NOW, &[2, 2, 1]),
    ];
    let points = take(&mut s, next, NOW + 10 * SECOND);
    assert_eq!(points.len(), 2);
    assert_eq!(points[0].value, Value::Count(4.0));
    let Value::Buckets(b) = &points[1].value else {
        panic!("a histogram: {:?}", points[1].value);
    };
    assert_eq!(b.counts(), &[1, 0, 1]);
    assert_eq!(s.save(&KEYS, NOW), {
        let mut again = state();
        take(
            &mut again,
            vec![
                draft(Kind::Counter, 1, NOW, Value::Count(14.0)),
                hist(NOW, &[2, 2, 1]),
            ],
            NOW + 10 * SECOND,
        );
        again.save(&KEYS, NOW)
    });
}

const BUDGET_FOR_TESTS: usize = 1 << 20;

#[test]
fn a_saved_refusal_still_makes_the_next_points_baselines() {
    let mut s = state();
    s.refused(7, NOW - 30 * SECOND);
    let saved = s.save(&KEYS, NOW);
    let (mut s, _) = Streams::load(&saved, BUDGET_FOR_TESTS, NOW).expect("load");
    let next = vec![draft(Kind::Counter, 1, NOW, Value::Count(14.0))];
    assert_eq!(take(&mut s, next, NOW + SECOND), Vec::new());
}

#[test]
fn a_corrupt_short_old_future_or_other_version_file_is_refused() {
    let saved = state().save(&KEYS, NOW);
    let mut flipped = saved.clone();
    flipped[20] ^= 1;
    let mut version = saved.clone();
    version[8] = 2;
    let body = version.len() - 32;
    let hash = *blake3::hash(&version[..body]).as_bytes();
    version[body..].copy_from_slice(&hash);
    let cases: [(&[u8], i64, &str); 6] = [
        (&flipped, NOW, "checksum"),
        (&saved[..10], NOW, "checksum"),
        (&[], NOW, "checksum"),
        (&saved, NOW + FRESH, "saved 900s"),
        (&saved, NOW - SECOND, "saved -1s"),
        (&version, NOW, "version 2"),
    ];
    for (bytes, now, why) in cases {
        let Err(e) = Streams::load(bytes, BUDGET_FOR_TESTS, now) else {
            panic!("{why}: read");
        };
        assert!(format!("{e:#}").contains(why), "{why}: {e:#}");
    }
}

#[test]
fn a_state_read_with_a_smaller_budget_keeps_within_it() {
    let mut s = Streams::default();
    let at = NOW - 60 * SECOND;
    let drafts = (0..1_000)
        .map(|id| draft(Kind::Counter, id, at, Value::Count(1.0)))
        .collect();
    take(&mut s, drafts, at);
    let saved = s.save(&KEYS, NOW);
    let (small, _) = Streams::load(&saved, 64 << 10, NOW).expect("load");
    assert!(small.bytes() <= 64 << 10, "{} bytes", small.bytes());
    assert!(small.len(7) < 1_000 && small.len(7) > 0, "{}", small.len(7));
}
