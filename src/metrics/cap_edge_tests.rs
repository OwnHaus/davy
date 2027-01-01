//! The edges of the cap: what a metric is, a cap changed during the day,
//! the book's bytes, a full book, a clock stepped back, the warning's
//! key, the counts, and `book.bin`.

use super::tests::{DAY, NEXT, admit, book, nth, point, series, word};
use super::*;
use crate::metrics::{Kind, otlp_attributes};
use jiff::civil::date;

fn of(name: &str, kind: Kind, unit: &str, i: usize) -> SeriesKey {
    let attrs = vec![("customer".to_owned(), AttrValue::Str(word(i)))];
    let attrs = otlp_attributes(vec![], attrs).expect("attrs");
    SeriesKey::new(name, kind, unit, attrs).expect("series")
}

fn caps(cap: u32) -> Caps {
    Caps {
        projects: [(1, cap)].into(),
        ..Caps::default()
    }
}

#[test]
fn a_unit_or_a_kind_of_its_own_is_a_metric_of_its_own() {
    let book = book(&[(1, 5)]);
    for (kind, unit) in [
        (Kind::Counter, ""),
        (Kind::Counter, "ms"),
        (Kind::Gauge, ""),
    ] {
        assert_eq!(book.admit(DAY, 1, &of("app", kind, unit, 0)), Verdict::Keep);
    }
    assert_eq!(book.kept(1), (3, 3), "three metrics of one name");
    // A point sent as an overflow series takes a series like any other.
    let sent = of("app", Kind::Counter, "s", 0).overflow();
    assert_eq!(book.admit(DAY, 1, &sent), Verdict::Keep);
    assert_eq!(book.kept(1), (4, 4));
    assert_eq!(
        book.admit(DAY, 1, &of("app", Kind::Counter, "s", 1)),
        Verdict::Keep
    );
    // The cap is reached: each unit's and kind's new series fold, and one
    // sent as an overflow series is charged, so it folds too.
    for (kind, unit) in [
        (Kind::Counter, "B"),
        (Kind::Histogram, ""),
        (Kind::Counter, "ms"),
    ] {
        assert_eq!(book.admit(DAY, 1, &of("app", kind, unit, 9)), Verdict::Fold);
    }
    let sent = of("app", Kind::Counter, "h", 0).overflow();
    assert_eq!(book.admit(DAY, 1, &sent), Verdict::Fold);
    assert_eq!(book.kept(1).0, 5);
    assert_eq!(book.take_days()[0].2.overflow, 4);
}

/// A cap lowered during the day lets yesterday's in while today's are
/// under it and keeps the reserve left from new ones; raised again, the
/// rest of yesterday's come in first, then new ones up to the cap.
#[test]
fn a_cap_lowered_and_raised_during_the_day_counts_from_then_on() {
    let book = book(&[(1, 100)]);
    assert_eq!(admit(&book, DAY, 1, "app", 0..100), [100, 0, 0]);
    assert_eq!(admit(&book, NEXT, 1, "new", 0..60), [50, 10, 0]);
    book.set_caps(caps(60));
    assert_eq!(
        admit(&book, NEXT, 1, "new", 60..70),
        [0, 10, 0],
        "the reserve"
    );
    assert_eq!(admit(&book, NEXT, 1, "app", 0..100), [10, 90, 0]);
    book.set_caps(caps(200));
    assert_eq!(admit(&book, NEXT, 1, "app", 0..100), [100, 0, 0]);
    assert_eq!(admit(&book, NEXT, 1, "new", 70..130), [50, 10, 0]);
    assert_eq!(book.kept(1), (200, 2));
}

/// A series with 30 keys of 100 bytes each, valued `i`.
fn long(name: &str, i: usize) -> SeriesKey {
    let keys: Vec<String> = (0..30)
        .map(|k| format!("{k:02}{}", "k".repeat(98)))
        .collect();
    let attrs: Vec<(&str, String)> = keys.iter().map(|k| (k.as_str(), word(i))).collect();
    series(name, &attrs)
}

#[test]
fn the_book_stays_within_its_bytes_with_long_attribute_keys() {
    let limit = 50_000;
    let book = Book::with_bytes(HashKey::new([7; 32]), limit);
    book.set_caps(caps(5_000));
    for m in 0..40 {
        for i in 0..5 {
            book.admit(DAY, 1, &long(&format!("m{m}"), i));
            assert!(book.bytes() <= limit, "{} after m{m} {i}", book.bytes());
            let [kept, recounted] = book.recount();
            assert_eq!(kept, recounted);
        }
    }
    assert!(book.kept(1).0 > 0);
}

#[test]
fn the_sketches_of_a_project_stay_within_its_budget_and_go_with_its_warning() {
    let book = Book::with_bytes(HashKey::new([7; 32]), 1 << 30);
    book.set_caps(caps(300));
    for m in 0..200 {
        book.admit(DAY, 1, &long(&format!("m{m}"), 0));
    }
    let sketch_bytes = |book: &Book| book.lock().projects[&1].sketch_bytes;
    assert!(sketch_bytes(&book) > inner::SKETCH_BUDGET - 5_000);
    assert!(sketch_bytes(&book) <= inner::SKETCH_BUDGET);
    let [kept, recounted] = book.recount();
    assert_eq!(kept, recounted);
    for i in 1..200 {
        book.admit(DAY, 1, &long("m0", i));
    }
    assert_eq!(book.warnings().len(), 1);
    assert_eq!(sketch_bytes(&book), 0, "cleared with the warning");
    assert!(book.lock().projects[&1].sketches.is_empty());
    let [kept, recounted] = book.recount();
    assert_eq!(kept, recounted);
}

/// A book of `limit` bytes filled on [`DAY`] by project 1; returns the
/// series it kept.
fn filled(limit: usize) -> (Book, usize) {
    let book = Book::with_bytes(HashKey::new([7; 32]), limit);
    book.set_caps(Caps {
        default: Some(10_000),
        ..Caps::default()
    });
    let [kept, folded, refused] = admit(&book, DAY, 1, "app", 0..200);
    assert!(kept > 20 && folded > 0 && refused == 0, "{kept} {folded}");
    assert_eq!(book.warnings()[0].why, Why::Full);
    (book, kept)
}

#[test]
fn a_full_book_lets_yesterdays_series_through() {
    let (book, kept) = filled(5_000);
    assert_eq!(admit(&book, NEXT, 1, "app", 0..kept), [kept, 0, 0]);
    assert!(book.bytes() <= 5_000);
}

#[test]
fn a_full_book_drops_yesterdays_not_seen_today_for_new_ones() {
    let (book, kept) = filled(5_000);
    assert_eq!(admit(&book, NEXT, 2, "other", 0..10), [10, 0, 0]);
    assert!(book.bytes() <= 5_000, "{}", book.bytes());
    let [now, recounted] = book.recount();
    assert_eq!(now, recounted);
    let left = book.lock().projects[&1].series.yesterday.len();
    assert!(left < kept, "{left} of {kept}");
    assert_eq!(book.warnings(), vec![], "nothing folded");
}

#[test]
fn a_clock_stepped_back_counts_on_the_books_day() {
    let book = book(&[(1, 10)]);
    admit(&book, NEXT, 1, "app", 0..2);
    assert_eq!(admit(&book, DAY, 1, "app", 2..3), [1, 0, 0]);
    let days = book.take_days();
    assert_eq!(days.len(), 1);
    assert_eq!((days[0].0, days[0].2.series), (NEXT, 3));
}

#[test]
fn the_warning_quotes_its_key_and_hides_what_a_terminal_acts_on() {
    let book = book(&[(1, 1)]);
    for i in 0..3 {
        book.admit(DAY, 1, &series("app", &[("a\u{1b}[2Jb", word(i))]));
    }
    let warnings = book.warnings();
    assert_eq!(
        warnings[0].key.as_deref(),
        Some("a\u{1b}[2Jb"),
        "kept as sent"
    );
    assert!(
        warnings[0]
            .to_string()
            .ends_with("its attribute \"a\u{FFFD}[2Jb\" has the most values"),
        "{}",
        warnings[0]
    );
}

#[test]
fn a_batch_with_nothing_new_is_not_counted() {
    let book = book(&[(1, 10)]);
    admit(&book, DAY, 1, "app", 0..5);
    assert_eq!(book.take_days().len(), 1);
    assert_eq!(admit(&book, DAY, 1, "app", 0..5), [5, 0, 0]);
    assert_eq!(book.take_days(), vec![], "nothing new");
    admit(&book, DAY, 1, "app", 5..6);
    assert_eq!(book.take_days()[0].2.series, 6);
}

#[test]
fn a_batch_the_queue_refused_leaves_the_book_as_it_was() {
    let book = book(&[(1, 2)]);
    let mut points: Vec<_> = (0..5).map(|i| point(nth("app", i), 1.0)).collect();
    let mut noisy = vec![];
    let staged = book.stage(DAY, 1, &mut points, &mut noisy);
    drop(staged);
    assert_eq!(book.kept(1), (0, 0));
    assert_eq!(book.take_days(), vec![]);
    assert_eq!(book.warnings(), vec![]);
    let [kept, recounted] = book.recount();
    assert_eq!(kept, recounted);
    assert_eq!(kept, (0, 0));
}

#[test]
fn a_saved_book_is_read_back_whole() {
    let book = book(&[(1, 10)]);
    admit(&book, DAY, 1, "app", 0..30);
    assert_eq!(book.warnings().len(), 1);
    let bytes = book.save().expect("a day");

    let same = Book::load(&bytes, DAY).unwrap();
    same.set_caps(caps(10));
    assert!(!same.is_new());
    assert_eq!(same.kept(1), (10, 1));
    assert_eq!(
        admit(&same, DAY, 1, "app", 0..10),
        [10, 0, 0],
        "the same key"
    );
    assert_eq!(admit(&same, DAY, 1, "app", 30..31), [0, 1, 0]);
    assert_eq!(same.warnings(), vec![], "warned already");
    let [kept, recounted] = same.recount();
    assert_eq!(kept, recounted);

    let next = Book::load(&bytes, NEXT).unwrap();
    next.set_caps(caps(10));
    assert_eq!(next.kept(1), (0, 0));
    assert_eq!(
        admit(&next, NEXT, 1, "app", 0..10),
        [10, 0, 0],
        "yesterday's"
    );
    assert!(Book::load(&bytes, date(2027, 1, 16)).is_err(), "too old");
    assert!(
        Book::load(&bytes, date(2027, 1, 13)).is_err(),
        "of the future"
    );
    let mut flipped = bytes.clone();
    flipped[20] ^= 1;
    assert!(Book::load(&flipped, DAY).is_err(), "corrupt");
    assert!(Book::load(&bytes[..bytes.len() - 1], DAY).is_err(), "cut");
    assert!(Book::new(HashKey::new([7; 32])).save().is_none(), "no day");
}

#[test]
fn a_saved_book_keeps_its_sketches() {
    let book = book(&[(1, 100)]);
    let wide = |i: usize| series("app", &[("a", word(i % 2)), ("z", word(i))]);
    for i in 0..20 {
        book.admit(DAY, 1, &wide(i));
    }
    let loaded = Book::load(&book.save().expect("a day"), DAY).unwrap();
    loaded.set_caps(caps(20));
    assert_eq!(loaded.admit(DAY, 1, &wide(20)), Verdict::Fold);
    assert_eq!(loaded.warnings()[0].key.as_deref(), Some("z"));
}

/// Series `from..to` of `name` as points of project 1.
fn points(name: &str, range: std::ops::Range<usize>) -> Vec<Point> {
    range.map(|i| point(nth(name, i), 1.0)).collect()
}

/// A batch whose new series come before yesterday's: the new ones find
/// the room of yesterday's not seen today taken, as yesterday's are
/// judged first, so the book stays within its bytes and every one of
/// yesterday's gets through.
#[test]
fn new_series_before_yesterdays_in_one_batch_keep_the_book_within_its_bytes() {
    let limit = 5_000;
    let (book, kept) = filled(limit);
    let mut batch = points("app", 1_000..1_000 + kept);
    batch.extend(points("app", 0..kept));
    let capped = book.apply(NEXT, 1, &mut batch, &mut vec![]);
    assert!(book.bytes() <= limit, "{} of {limit}", book.bytes());
    assert_eq!(book.kept(1).0, kept as u64, "yesterday's all");
    assert_eq!(capped.folded, kept as u64, "the new ones fold");
    let [now, recounted] = book.recount();
    assert_eq!(now, recounted);
    assert!(Book::load(&book.save().expect("a day"), NEXT).is_ok());
}

/// Day after day of such batches the book does not grow.
#[test]
fn new_series_before_yesterdays_day_after_day_do_not_grow_the_book() {
    let limit = 5_000;
    let (book, kept) = filled(limit);
    let mut day = DAY;
    for n in 1..6 {
        day = day.tomorrow().unwrap();
        let mut batch = points("app", 1_000 * n..1_000 * n + kept);
        batch.extend(points("app", 0..kept));
        for i in 1..n {
            batch.extend(points("app", 1_000 * i..1_000 * i + kept));
        }
        book.apply(day, 1, &mut batch, &mut vec![]);
        assert!(book.bytes() <= limit, "{} on day {n}", book.bytes());
        let [now, recounted] = book.recount();
        assert_eq!(now, recounted);
        let saved = book.save().expect("a day");
        assert!(Book::load(&saved, day).is_ok(), "day {n} reads back");
    }
}

/// An eviction of yesterday's lowers the reserve kept for them, so a
/// project whose yesterday the book dropped has its whole cap again.
#[test]
fn an_eviction_gives_back_the_reserve_of_what_it_dropped() {
    let book = Book::with_bytes(HashKey::new([7; 32]), 3_000);
    book.set_caps(Caps {
        projects: [(1, 100), (2, 10_000)].into(),
        ..Caps::default()
    });
    assert_eq!(admit(&book, DAY, 1, "app", 0..50), [50, 0, 0]);
    admit(&book, NEXT, 2, "flood", 0..200);
    {
        let inner = book.lock();
        let p = &inner.projects[&1];
        assert!(p.series.yesterday.is_empty(), "evicted");
        assert_eq!(p.series.was(), 0, "no reserve for them");
    }
    book.lock().limit = 1 << 20;
    assert_eq!(admit(&book, NEXT, 1, "new", 0..100), [100, 0, 0]);
}

/// A restart that rebuilds a book yesterday filled keeps today's new
/// series, evicting yesterday's not seen today as the live book did.
#[test]
fn a_rebuild_keeps_todays_new_series_when_yesterday_filled_the_book() {
    let limit = 5_000;
    let (live, kept) = filled(limit);
    assert_eq!(admit(&live, NEXT, 1, "new", 0..10), [10, 0, 0]);
    let rebuilt = Book::with_bytes(HashKey::new([7; 32]), limit);
    rebuilt.set_caps(caps(10_000));
    for i in 0..kept {
        rebuilt.restore(NEXT, DAY, 1, &nth("app", i).encode());
    }
    rebuilt.restore(NEXT, DAY, 1, &nth("app", 0).overflow().encode());
    for i in 0..10 {
        rebuilt.restore(NEXT, NEXT, 1, &nth("new", i).encode());
    }
    assert_eq!(rebuilt.kept(1), live.kept(1));
    assert!(rebuilt.bytes() <= limit, "{}", rebuilt.bytes());
    let [now, recounted] = rebuilt.recount();
    assert_eq!(now, recounted);
}

/// The rebuild leaves out a series of yesterday whose metric found no
/// room.
#[test]
fn a_rebuild_keeps_no_series_of_yesterday_without_its_metric() {
    let book = Book::with_bytes(HashKey::new([7; 32]), 120);
    book.restore(NEXT, DAY, 1, &nth("app", 0).encode());
    book.restore(NEXT, DAY, 1, &nth("a_long_name_past_the_room", 0).encode());
    let inner = book.lock();
    assert_eq!(inner.projects[&1].names.yesterday.len(), 1);
    assert_eq!(inner.projects[&1].series.yesterday.len(), 1);
}

/// A clock run days ahead and set right starts the book on its own day
/// rather than keep the cap of a day that has not come.
#[test]
fn a_clock_set_back_from_days_ahead_starts_the_book_on_its_day() {
    let book = book(&[(1, 10)]);
    let ahead = date(2027, 1, 20);
    assert_eq!(admit(&book, ahead, 1, "app", 0..10), [10, 0, 0]);
    book.take_days();
    assert_eq!(
        admit(&book, DAY, 1, "new", 0..10),
        [10, 0, 0],
        "its own cap"
    );
    assert_eq!(book.kept(1), (10, 1));
    let days = book.take_days();
    assert_eq!((days[0].0, days[0].2.series), (DAY, 10));
    let day_before = DAY.yesterday().unwrap();
    assert_eq!(admit(&book, day_before, 1, "new", 10..11), [0, 1, 0]);
    assert_eq!(book.lock().day, Some(DAY), "a day back keeps it");
}

/// A project at its own cap is told so, even when the book is full too.
#[test]
fn the_cap_is_named_before_a_full_book() {
    let book = Book::with_bytes(HashKey::new([7; 32]), 1 << 20);
    book.set_caps(caps(5));
    assert_eq!(admit(&book, DAY, 1, "app", 0..5), [5, 0, 0]);
    let bytes = book.bytes();
    book.lock().limit = bytes;
    assert_eq!(admit(&book, DAY, 1, "app", 5..6), [0, 1, 0]);
    assert_eq!(book.warnings()[0].why, Why::Cap(5));
}

#[test]
fn the_warning_escapes_a_quote_in_its_key() {
    let warning = Warning {
        project: "shop".to_owned(),
        why: Why::Full,
        name: "app".to_owned(),
        key: Some("a\"b\\c".to_owned()),
    };
    assert!(
        warning
            .to_string()
            .ends_with(r#"its attribute "a\"b\\c" has the most values"#),
        "{warning}"
    );
}

#[test]
fn the_sketch_bits_are_keyed() {
    let values: Vec<_> = (0..64).map(|i| AttrValue::Str(word(i))).collect();
    let bits = |key: [u8; 32]| -> Vec<u8> { values.iter().map(|v| value_bit(&key, v)).collect() };
    assert_eq!(bits([1; 32]), bits([1; 32]));
    assert_ne!(bits([1; 32]), bits([2; 32]));
}

/// A project that wrote its warning today gets no sketch bits: its
/// sketches went with the warning.
#[test]
fn a_warned_project_is_not_sketched() {
    let book = book(&[(1, 1)]);
    admit(&book, DAY, 1, "app", 0..2);
    assert_eq!(book.warnings().len(), 1);
    assert!(book.warned(DAY, 1));
    assert!(!book.warned(NEXT, 1), "a new day");
    assert!(!book.warned(DAY, 2));
    let mut batch = points("app", 2..4);
    book.apply(DAY, 1, &mut batch, &mut vec![]);
    assert_eq!(book.prepare(1, &nth("app", 5), true).bits.len(), 0);
    assert_eq!(book.prepare(1, &nth("app", 5), false).bits.len(), 1);
}

/// A point with no attributes has no sketch bits: it adds no sketch, so
/// no empty entry takes the project's sketch bytes.
#[test]
fn a_point_without_attributes_adds_no_sketch() {
    let book = book(&[(1, 5)]);
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    let bare = SeriesKey::new("app", Kind::Counter, "", attrs).expect("series");
    assert_eq!(book.admit(DAY, 1, &bare), Verdict::Keep);
    let inner = book.lock();
    assert!(inner.projects[&1].sketches.is_empty(), "no empty sketch");
    assert_eq!(inner.projects[&1].sketch_bytes, 0);
}
