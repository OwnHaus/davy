use super::*;
use crate::metrics::{
    Kind, Point, SeriesKey, Value,
    cumulative::{AHEAD, Batch, Cumulative, Draft},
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

/// A point of a series of its own named `name` at [`NOW`].
fn named(name: &str) -> Point {
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    Point {
        project_id: P,
        series: SeriesKey::new(name, Kind::Counter, "", attrs).expect("series"),
        at: NOW,
        value: Value::Count(1.0),
        exemplar: None,
        stream: None,
        span: None,
    }
}

/// A restart rebuilds the series book from the series the writer stored:
/// today's keep their room, and the next day yesterday's keep their
/// reserve, so new series get only the rest of the cap.
#[test]
fn a_start_rebuilds_the_series_book_from_the_stored_series() {
    use crate::metrics::cap::{Caps, Verdict};
    let data = crate::test_support::scratch("metrics-book");
    let (m, stop) = Metrics::start_with(&data, roomy, clock(NOW)).unwrap();
    let points = ["a", "b", "c"].map(named).to_vec();
    m.take(Batch {
        points,
        noisy: Vec::new(),
    })
    .unwrap();
    drop(m);
    stop.finish().unwrap();

    let (m, stop) = Metrics::start_with(&data, roomy, clock(NOW + 60 * SECOND)).unwrap();
    m.restore(&data, Caps::default());
    assert_eq!(m.book().kept(P), (3, 3));
    drop(m);
    stop.finish().unwrap();

    let tomorrow = NOW + 86_400 * SECOND;
    let (m, stop) = Metrics::start_with(&data, roomy, clock(tomorrow)).unwrap();
    let caps = Caps {
        projects: [(P, 4)].into(),
        ..Caps::default()
    };
    m.restore(&data, caps);
    let day = crate::time::day_of(tomorrow);
    let verdicts: Vec<_> = ["x", "y", "z"]
        .map(|n| m.book().admit(day, P, &named(n).series))
        .to_vec();
    assert_eq!(verdicts, [Verdict::Keep, Verdict::Keep, Verdict::Fold]);
    assert_eq!(m.book().admit(day, P, &named("a").series), Verdict::Keep);
    drop(m);
    stop.finish().unwrap();
}

/// Starts on `data` at `at`, stores a series of each of `names`, and
/// stops cleanly.
fn stored(data: &Path, at: i64, names: &[&str]) {
    let (m, stop) = Metrics::start_with(data, roomy, clock(at)).unwrap();
    m.take(Batch {
        points: names.iter().map(|n| named(n)).collect(),
        noisy: Vec::new(),
    })
    .unwrap();
    drop(m);
    stop.finish().unwrap();
}

/// A clean stop saves the series book to `book.bin`; the next start keeps
/// it, warning and all, rather than rebuilding it from the stored series,
/// and removes the file once it serves.
#[test]
fn a_clean_stop_saves_the_series_book_and_the_next_start_keeps_it() {
    use crate::metrics::cap::{Caps, Verdict};
    let data = crate::test_support::scratch("metrics-book-saved");
    let file = cap::file(&writer::dir(&data));
    let caps = || Caps {
        projects: [(P, 2)].into(),
        ..Caps::default()
    };
    let day = crate::time::day_of(NOW);
    let (m, stop) = Metrics::start_with(&data, roomy, clock(NOW)).unwrap();
    m.restore(&data, caps());
    let verdicts = ["a", "b", "c"].map(|n| m.book().admit(day, P, &named(n).series));
    assert_eq!(verdicts, [Verdict::Keep, Verdict::Keep, Verdict::Fold]);
    assert_eq!(m.book().warnings().len(), 1);
    drop(m);
    stop.finish().unwrap();
    assert!(file.exists());

    let (m, stop) = Metrics::start_with(&data, roomy, clock(NOW + 60 * SECOND)).unwrap();
    m.restore(&data, caps());
    assert_eq!(m.book().kept(P), (2, 3), "as saved: no series was stored");
    assert_eq!(m.book().admit(day, P, &named("d").series), Verdict::Fold);
    assert_eq!(m.book().warnings(), [], "warned before the stop");
    assert!(file.exists(), "kept until the server serves");
    stop.serving();
    assert!(!file.exists(), "removed once serving");
    drop(m);
    stop.finish().unwrap();
}

#[test]
fn a_corrupt_book_bin_is_ignored_and_the_book_rebuilt() {
    use crate::metrics::cap::Caps;
    let data = crate::test_support::scratch("metrics-book-corrupt");
    stored(&data, NOW, &["a", "b"]);
    let file = cap::file(&writer::dir(&data));
    assert!(!file.exists(), "a book that never saw a day is not saved");
    fs::write(&file, b"DAVYBOOK not a book").unwrap();
    let (m, stop) = Metrics::start_with(&data, roomy, clock(NOW + 60 * SECOND)).unwrap();
    m.restore(&data, Caps::default());
    assert_eq!(m.book().kept(P), (2, 2), "rebuilt");
    drop(m);
    stop.finish().unwrap();
}

/// The rebuild reads the stored series segment by segment: one that does
/// not read is left out with its error, and the others are fed.
#[test]
fn a_segment_that_does_not_read_leaves_the_others_to_the_rebuild() {
    let data = crate::test_support::scratch("metrics-book-segment");
    stored(&data, NOW, &["a", "b", "c"]);
    let root = writer::dir(&data);
    let day = crate::time::day_of(NOW);
    fs::create_dir_all(store::segment_dir(&root, day, 999)).unwrap();
    let mut fed = Vec::new();
    let errors = store::day_series(&root, day, |project, key| fed.push((project, key.len())));
    assert_eq!(fed.len(), 3, "{fed:?}");
    assert!(fed.iter().all(|(project, _)| *project == P));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        format!("{:#}", errors[0]).contains("999"),
        "{:#}",
        errors[0]
    );
}

/// A `book.bin` past the bytes a start reads is ignored unread, and one
/// within them reads.
#[test]
fn a_book_bin_past_the_bytes_a_start_reads_is_ignored() {
    let data = crate::test_support::scratch("metrics-book-large");
    let root = writer::dir(&data);
    fs::create_dir_all(&root).unwrap();
    let book = Book::new(HashKey::new([7; 32]));
    let day = crate::time::day_of(NOW);
    book.admit(day, P, &named("a").series);
    let bytes = book.save().expect("a day");
    fs::write(cap::file(&root), &bytes).unwrap();
    let len = bytes.len() as u64;
    assert!(load_book_within(&root, day, len - 1).is_none(), "too large");
    let read = load_book_within(&root, day, len).expect("within");
    assert_eq!(read.kept(P), (1, 1));
}

/// A save goes through a synced part file renamed over the last, which
/// leaves no part file behind; the removal once serving leaves no file.
#[test]
fn a_save_replaces_the_file_whole_and_serving_removes_it() {
    let data = crate::test_support::scratch("metrics-book-write");
    let root = writer::dir(&data);
    fs::create_dir_all(&root).unwrap();
    let file = cap::file(&root);
    write(&file, b"first").unwrap();
    write(&file, b"second").unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"second");
    assert!(!file.with_extension("bin.part").exists());
    let (m, stop) = Metrics::start_with(&data, roomy, clock(NOW)).unwrap();
    stop.serving();
    assert!(!file.exists(), "removed");
    assert!(!saved::file(&root).exists());
    drop(m);
    stop.finish().unwrap();
}

/// Writes an ended day of metrics `back` days before the fixture's day.
fn old_day(root: &Path, back: i64) -> jiff::civil::Date {
    use crate::metrics::{Kind, read::DAY, stats::fixture as f};
    let at = f::DAY0 - back * DAY;
    let mut seg = f::segment(root, at, 1);
    f::hour(
        &mut seg,
        &f::key("old", Kind::Counter, "", &[]),
        at,
        &f::counter(1.0),
    );
    f::done(seg);
    fs::write(store::ended_file(root, f::day(at), 1), b"").unwrap();
    f::day(at)
}

#[test]
fn a_restart_without_the_flag_keeps_the_metric_days_of_the_flag() {
    let data = crate::test_support::scratch("metrics-cut-only-days");
    let root = writer::dir(&data);
    let kept = old_day(&root, 500);
    let gone = old_day(&root, 900);
    let defaults = crate::retention::Defaults {
        hot_days: crate::retention::HotDays::OFF,
        ..crate::retention::Defaults::default()
    };
    let flags = Flags {
        on: false,
        series: cap::DEFAULT_SERIES,
        days: crate::retention::Days::new(800).unwrap(),
    };
    let lock = crate::retention::MetricLock::default();
    let now = crate::metrics::stats::fixture::NOW * SECOND;
    let (none, running) = on_serve_at(&data, defaults, lock, flags, clock(now)).unwrap();
    assert!(none.is_none());
    running.finish().unwrap();
    assert!(root.join(kept.to_string()).is_dir(), "800 days keep it");
    assert!(!root.join(gone.to_string()).exists(), "the pass ran");
}
