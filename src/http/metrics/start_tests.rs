use super::*;
use crate::metrics::{
    Kind, Point, SeriesKey, Value,
    cumulative::{AHEAD, Cumulative, Draft},
    otlp_attributes,
};
use crate::traces::store::floor::roomy;
use std::convert::Infallible;

const SECOND: i64 = 1_000_000_000;
/// 2027-01-15 08:00:00 UTC.
const NOW: i64 = 1_800_000_000 * SECOND;
const P: i64 = 7;

fn clock(at: i64) -> Clock {
    Arc::new(move || at)
}

/// A cumulative sum of `v` at `at`, started an hour before [`NOW`].
fn served(v: f64, at: i64) -> Draft {
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    Draft {
        point: Point {
            project_id: P,
            series: SeriesKey::new("served", Kind::Counter, "", attrs).expect("series"),
            at,
            value: Value::Count(v),
            exemplar: None,
            stream: None,
            span: None,
        },
        cumulative: Some(Cumulative {
            id: 1,
            start: NOW - 3_600 * SECOND,
        }),
    }
}

/// The increments `draft` comes to at `now`.
fn feed(m: &Metrics, draft: Draft, now: i64) -> Vec<Value> {
    let mut out = Vec::new();
    m.otlp
        .streams()
        .take(P, vec![draft], now, |batch| {
            out = batch.points.into_iter().map(|p| p.value).collect();
            Ok::<_, Infallible>(())
        })
        .unwrap_or_else(|e| match e {});
    out
}

#[test]
fn a_clean_stop_saves_the_streams_and_the_next_start_reads_them_once() {
    let data = crate::test_support::scratch("metrics-streams");
    let file = saved::file(&writer::dir(&data));
    let (m, stop) = Metrics::start_with(&data, roomy, clock(NOW)).unwrap();
    assert_eq!(
        feed(&m, served(10.0, NOW - 60 * SECOND), NOW),
        [],
        "a baseline"
    );
    drop(m);
    stop.finish().unwrap();
    assert!(file.exists());

    let later = NOW + 60 * SECOND;
    let (m, stop) = Metrics::start_with(&data, roomy, clock(later)).unwrap();
    assert!(file.exists(), "kept until the server serves");
    stop.serving();
    assert!(
        !file.exists(),
        "removed once serving, so a kill never reads it again"
    );
    assert_eq!(feed(&m, served(15.0, NOW), later), [Value::Count(5.0)]);
    drop(m);
    stop.finish().unwrap();
}

/// A start that ignores `streams.bin`: the project's horizon is an hour
/// past its first request, so the stream's next point is a baseline.
fn ignored(data: &Path) {
    let file = saved::file(&writer::dir(data));
    let (m, stop) = Metrics::start_with(data, roomy, clock(NOW)).unwrap();
    stop.serving();
    assert!(!file.exists());
    assert_eq!(m.otlp.streams().horizon(P), None);
    assert_eq!(feed(&m, served(15.0, NOW), NOW), []);
    assert_eq!(m.otlp.streams().horizon(P), Some(NOW + AHEAD));
    drop(m);
    stop.finish().unwrap();
}

#[test]
fn a_corrupt_streams_bin_is_ignored() {
    let data = crate::test_support::scratch("metrics-streams-corrupt");
    let root = writer::dir(&data);
    fs::create_dir_all(&root).unwrap();
    fs::write(saved::file(&root), b"DAVYSTRM not a state").unwrap();
    ignored(&data);
}

#[test]
fn an_old_streams_bin_is_ignored() {
    let data = crate::test_support::scratch("metrics-streams-old");
    let root = writer::dir(&data);
    fs::create_dir_all(&root).unwrap();
    let then = NOW - saved::FRESH - SECOND;
    let mut streams = Streams::default();
    let mut baseline = served(10.0, then);
    baseline.cumulative = Some(Cumulative {
        id: 1,
        start: then - 3_600 * SECOND,
    });
    streams
        .take(P, vec![baseline], then, |_| Ok::<_, Infallible>(()))
        .unwrap_or_else(|e| match e {});
    let keys = saved::Keys {
        streams: [1; 32],
        bounds: [2; 32],
    };
    fs::write(saved::file(&root), streams.save(&keys, then)).unwrap();
    ignored(&data);
}

/// Saves a baseline of 10 at [`NOW`] to `data`'s `streams.bin`.
fn saved_baseline(data: &Path) {
    let (m, stop) = Metrics::start_with(data, roomy, clock(NOW)).unwrap();
    assert_eq!(feed(&m, served(10.0, NOW - 60 * SECOND), NOW), []);
    drop(m);
    stop.finish().unwrap();
}

#[test]
fn a_start_that_never_serves_keeps_streams_bin_for_the_next() {
    let data = crate::test_support::scratch("metrics-streams-failed");
    let file = saved::file(&writer::dir(&data));
    saved_baseline(&data);

    // The listener failed to bind: the writer stops, nothing is saved.
    let later = NOW + 60 * SECOND;
    let (m, stop) = Metrics::start_with(&data, roomy, clock(later)).unwrap();
    drop(m);
    assert!(stop.thread.join().unwrap(), "a clean stop");
    assert!(file.exists(), "kept for the next start");

    let (m, stop) = Metrics::start_with(&data, roomy, clock(later)).unwrap();
    stop.serving();
    assert_eq!(feed(&m, served(15.0, NOW), later), [Value::Count(5.0)]);
    drop(m);
    stop.finish().unwrap();
}

#[test]
fn a_streams_bin_that_cannot_be_removed_is_forgotten_and_emptied() {
    let data = crate::test_support::scratch("metrics-streams-stuck");
    let file = saved::file(&writer::dir(&data));
    saved_baseline(&data);

    let later = NOW + 60 * SECOND;
    let (m, stop) = Metrics::start_with(&data, roomy, clock(later)).unwrap();
    assert!(m.otlp.streams().horizon(P).is_some(), "read");
    let refused = |_: &Path| Err(io::Error::from(io::ErrorKind::PermissionDenied));
    stop.serving_with(refused, empty);
    assert_eq!(m.otlp.streams().horizon(P), None, "forgotten");
    assert_eq!(
        feed(&m, served(15.0, NOW), later),
        [],
        "a baseline, never counted twice by the start after a kill"
    );
    assert_eq!(fs::read(&file).unwrap(), b"", "emptied");
    // Killed: nothing is saved.
    drop(m);
    assert!(stop.thread.join().unwrap());

    let (m, stop) = Metrics::start_with(&data, roomy, clock(later)).unwrap();
    assert_eq!(m.otlp.streams().horizon(P), None, "not read again");
    assert_eq!(feed(&m, served(20.0, NOW + SECOND), later), []);
    drop(m);
    stop.finish().unwrap();
}

#[test]
fn a_streams_bin_that_cannot_be_removed_nor_emptied_is_still_forgotten() {
    let data = crate::test_support::scratch("metrics-streams-stuck-full");
    saved_baseline(&data);

    let later = NOW + 60 * SECOND;
    let (m, stop) = Metrics::start_with(&data, roomy, clock(later)).unwrap();
    let refused = |_: &Path| Err(io::Error::from(io::ErrorKind::PermissionDenied));
    stop.serving_with(refused, refused);
    assert_eq!(m.otlp.streams().horizon(P), None, "forgotten");
    drop(m);
    stop.finish().unwrap();
}
