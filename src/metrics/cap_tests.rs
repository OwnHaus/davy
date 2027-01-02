use super::*;
use crate::metrics::{Kind, Value, otlp_attributes};
use jiff::civil::date;
use std::collections::HashSet;

pub(super) const DAY: Date = date(2027, 1, 14);
pub(super) const NEXT: Date = date(2027, 1, 15);

/// A word for `i` in letters, so the identity rule keeps it as sent.
pub(super) fn word(mut i: usize) -> String {
    let mut out = String::from("v");
    loop {
        out.push(char::from(b'a' + u8::try_from(i % 26).expect("letter")));
        i /= 26;
        if i == 0 {
            return out;
        }
    }
}

pub(super) fn series(name: &str, attrs: &[(&str, String)]) -> SeriesKey {
    let attrs = attrs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), AttrValue::Str(v.clone())))
        .collect();
    let attrs = otlp_attributes(vec![], attrs).expect("attrs");
    SeriesKey::new(name, Kind::Counter, "", attrs).expect("series")
}

/// Series `i` of `name`, one attribute `customer`.
pub(super) fn nth(name: &str, i: usize) -> SeriesKey {
    series(name, &[("customer", word(i))])
}

pub(super) fn point(series: SeriesKey, n: f64) -> Point {
    Point {
        project_id: 1,
        series,
        at: 0,
        value: Value::Count(n),
        exemplar: None,
        stream: None,
        span: None,
    }
}

pub(super) fn book(caps: &[(i64, u32)]) -> Book {
    let book = Book::new(HashKey::new([7; 32]));
    book.set_caps(Caps {
        default: None,
        projects: caps.iter().copied().collect(),
        slugs: HashMap::from([(1, "shop".to_owned())]),
    });
    book
}

/// Admits series `from..to` of `name`, and counts each verdict.
pub(super) fn admit(
    book: &Book,
    day: Date,
    project: i64,
    name: &str,
    range: std::ops::Range<usize>,
) -> [usize; 3] {
    let mut out = [0; 3];
    for i in range {
        match book.admit(day, project, &nth(name, i)) {
            Verdict::Keep => out[0] += 1,
            Verdict::Fold => out[1] += 1,
            Verdict::Refuse => out[2] += 1,
        }
    }
    out
}

#[test]
fn a_name_past_a_cap_of_10_folds_into_its_overflow_series_with_right_totals() {
    let book = book(&[(1, 10)]);
    let mut points: Vec<Point> = (0..25)
        .map(|i| {
            point(
                nth("jobs.done", i % 20),
                f64::from(u8::try_from(i).expect("i")) + 1.0,
            )
        })
        .collect();
    let mut noisy = vec![3, 12, 24];
    let capped = book.apply(DAY, 1, &mut points, &mut noisy);
    // Series 0 to 9 keep, and so do their second points, 20 to 24; 10
    // to 19 fold.
    assert_eq!(
        capped,
        Capped {
            folded: 10,
            refused: 0
        }
    );
    assert_eq!(points.len(), 25);
    assert_eq!(noisy, vec![3, 12, 24]);
    let total: f64 = points
        .iter()
        .map(|p| match p.value {
            Value::Count(n) => n,
            _ => 0.0,
        })
        .sum();
    assert_eq!(total, f64::from((1..=25).sum::<u32>()));
    let overflow = nth("jobs.done", 0).overflow();
    let folded: f64 = points
        .iter()
        .filter(|p| p.series == overflow)
        .map(|p| match p.value {
            Value::Count(n) => n,
            _ => 0.0,
        })
        .sum();
    assert_eq!(folded, f64::from((11..=20).sum::<u32>()));
    let distinct: HashSet<_> = points.iter().map(|p| p.series.clone()).collect();
    assert_eq!(distinct.len(), 11, "ten series and one overflow series");
    assert!(overflow.is_overflow());
    assert_eq!(
        overflow.attrs().as_slice(),
        [(series::OVERFLOW.to_owned(), AttrValue::Bool(true))]
    );
    assert_eq!(book.kept(1), (10, 1), "the overflow series is not counted");
    assert_eq!(
        book.take_days(),
        vec![(
            DAY,
            1,
            Day {
                series: 10,
                names: 1,
                overflow: 10,
                refused: 0,
                ..Day::default()
            }
        )]
    );
}

#[test]
fn a_flood_at_midnight_and_at_0101_leaves_yesterdays_reserve_whole_all_day() {
    let book = book(&[(1, 100)]);
    assert_eq!(admit(&book, DAY, 1, "app", 0..50), [50, 0, 0]);
    // 00:00 and 01:01 are the same UTC day to the book: each flood takes
    // the rest, 100 - 50, and no more.
    assert_eq!(admit(&book, NEXT, 1, "flood", 0..1_000), [50, 950, 0]);
    assert_eq!(admit(&book, NEXT, 1, "flood", 1_000..2_000), [0, 1_000, 0]);
    // At 23:59 each series of yesterday still keeps.
    assert_eq!(admit(&book, NEXT, 1, "app", 0..50), [50, 0, 0]);
    // A new series of the app's name folds: the rest is spent.
    assert_eq!(admit(&book, NEXT, 1, "app", 50..51), [0, 1, 0]);
}

#[test]
fn a_new_project_takes_the_whole_cap_on_its_first_day() {
    let book = book(&[(1, 100)]);
    assert_eq!(admit(&book, DAY, 1, "app", 0..100), [100, 0, 0]);
    assert_eq!(admit(&book, DAY, 1, "app", 100..101), [0, 1, 0]);
    assert_eq!(
        admit(&book, DAY, 1, "app", 0..100),
        [100, 0, 0],
        "kept series keep"
    );
}

#[test]
fn a_reserve_of_yesterdays_800_series_gives_new_ones_4200() {
    let book = book(&[]);
    assert_eq!(book.cap(1), DEFAULT_SERIES);
    assert_eq!(admit(&book, DAY, 1, "app", 0..800), [800, 0, 0]);
    assert_eq!(admit(&book, NEXT, 1, "app", 800..6_000), [4_200, 1_000, 0]);
    assert_eq!(admit(&book, NEXT, 1, "app", 0..800), [800, 0, 0]);
    assert_eq!(book.kept(1), (5_000, 1));
}

#[test]
fn a_reserve_is_half_the_cap_at_most_and_yesterdays_take_the_rest_after_it() {
    let book = book(&[(1, 100)]);
    assert_eq!(admit(&book, DAY, 1, "app", 0..100), [100, 0, 0]);
    // A reserve of 50; yesterday's 100 take it, then the rest.
    assert_eq!(admit(&book, NEXT, 1, "app", 0..100), [100, 0, 0]);
    assert_eq!(admit(&book, NEXT, 1, "app", 100..101), [0, 1, 0]);
}

#[test]
fn a_day_skipped_leaves_no_yesterday() {
    let book = book(&[(1, 100)]);
    assert_eq!(admit(&book, DAY, 1, "app", 0..100), [100, 0, 0]);
    let later = date(2027, 1, 16);
    assert_eq!(admit(&book, later, 1, "flood", 0..100), [100, 0, 0]);
    // A clock that steps back a day keeps today's book.
    let back = date(2027, 1, 15);
    assert_eq!(admit(&book, back, 1, "flood", 100..101), [0, 1, 0]);
}

#[test]
fn a_new_name_past_the_name_cap_is_refused() {
    let book = book(&[(1, MAX_SERIES)]);
    for i in 0..1_000 {
        assert_eq!(
            book.admit(DAY, 1, &nth(&format!("n.{}", word(i)), 0)),
            Verdict::Keep
        );
    }
    assert_eq!(book.admit(DAY, 1, &nth("n.last", 0)), Verdict::Refuse);
    assert_eq!(
        book.admit(DAY, 1, &nth("n.last", 0).overflow()),
        Verdict::Refuse
    );
    assert_eq!(
        book.admit(DAY, 1, &nth("n.va", 1)),
        Verdict::Keep,
        "a known name takes new series"
    );
    let mut points = vec![point(nth("n.last", 0), 1.0), point(nth("n.va", 0), 2.0)];
    let mut noisy = vec![0, 1];
    let capped = book.apply(DAY, 1, &mut points, &mut noisy);
    assert_eq!(
        capped,
        Capped {
            folded: 0,
            refused: 1
        }
    );
    assert_eq!(points, vec![point(nth("n.va", 0), 2.0)]);
    assert_eq!(noisy, vec![0]);
    assert_eq!(book.kept(1), (1_001, 1_000));
}

#[test]
fn the_warning_is_written_once_a_day() {
    let book = book(&[(1, 10)]);
    let wide = |i: usize| {
        series(
            "http.server.duration",
            &[("customer", word(i)), ("route", word(i % 2))],
        )
    };
    for i in 0..30 {
        book.admit(DAY, 1, &wide(i));
    }
    let warnings = book.warnings();
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0].to_string(),
        "project \"shop\" reached 10 series today; new series of http.server.duration \
         fold into its overflow series; its attribute \"customer\" has the most values"
    );
    for i in 30..60 {
        book.admit(DAY, 1, &wide(i));
    }
    assert_eq!(book.warnings(), vec![], "once a day");
    book.admit(NEXT, 1, &wide(100));
    assert_eq!(book.warnings(), vec![], "a keep warns of nothing");
    for i in 200..220 {
        book.admit(NEXT, 1, &wide(i));
    }
    assert_eq!(book.warnings().len(), 1, "the next day warns again");
}

#[test]
fn a_full_book_folds_new_series_and_says_so() {
    let book = Book::with_bytes(HashKey::new([7; 32]), 1_000);
    let [kept, folded, _] = admit(&book, DAY, 1, "app", 0..100);
    assert!(kept > 0 && folded > 0, "{kept} {folded}");
    assert!(book.bytes() <= 1_000, "{}", book.bytes());
    let warnings = book.warnings();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].why, Why::Full);
    assert_eq!(
        warnings[0].to_string(),
        "the series book is full, project \"1\"; new series of app fold into its overflow \
         series; its attribute \"customer\" has the most values"
    );
}

#[test]
fn a_forced_collision_of_the_hash_is_given_its_own_series() {
    let book = book(&[(1, 100)]);
    let (a, b) = (nth("app", 0), nth("app", 1));
    let (id, check) = a.ident(1, &HashKey::new([7; 32]));
    assert_eq!(book.admit_as(DAY, 1, &a, (id, check)), Verdict::Keep);
    assert_eq!(book.admit_as(DAY, 1, &b, (id, check ^ 1)), Verdict::Keep);
    assert_eq!(book.kept(1), (2, 1), "one id, two series");
    assert_eq!(book.admit(DAY, 1, &a), Verdict::Keep);
    assert_eq!(book.kept(1), (2, 1));
}

#[test]
fn a_start_puts_back_yesterdays_reserve_and_todays_room() {
    let book = book(&[(1, 100)]);
    for i in 0..80 {
        book.restore(NEXT, DAY, 1, &nth("app", i).encode());
    }
    book.restore(NEXT, DAY, 1, &nth("app", 0).overflow().encode());
    for i in 1_000..1_040 {
        book.restore(NEXT, NEXT, 1, &nth("app", i).encode());
    }
    book.restore(NEXT, date(2027, 1, 13), 1, &nth("old", 0).encode());
    // A reserve of 50 and a rest of 50, 40 of it taken before the start.
    assert_eq!(book.kept(1), (40, 1));
    assert_eq!(admit(&book, NEXT, 1, "new", 0..20), [10, 10, 0]);
    // Yesterday's take the reserve of 50; the rest is spent.
    assert_eq!(admit(&book, NEXT, 1, "app", 0..80), [50, 30, 0]);
}

#[test]
fn counts_not_stored_go_back_under_the_later_ones() {
    let book = book(&[(1, 10)]);
    admit(&book, DAY, 1, "app", 0..12);
    let first = book.take_days();
    assert_eq!(
        first,
        vec![(
            DAY,
            1,
            Day {
                series: 10,
                names: 1,
                overflow: 2,
                refused: 0,
                ..Day::default()
            }
        )]
    );
    admit(&book, DAY, 1, "app", 12..13);
    book.put_back(first);
    assert_eq!(
        book.take_days(),
        vec![(
            DAY,
            1,
            Day {
                series: 10,
                names: 1,
                overflow: 3,
                refused: 0,
                ..Day::default()
            }
        )]
    );
    assert_eq!(book.take_days(), vec![]);
}

#[test]
fn thousands_are_grouped() {
    assert_eq!(thousands(5_000), "5,000");
    assert_eq!(thousands(100_000), "100,000");
    assert_eq!(thousands(999), "999");
    assert_eq!(thousands(1_234_567), "1,234,567");
}
