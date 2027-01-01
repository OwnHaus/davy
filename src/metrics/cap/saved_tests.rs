//! `book.bin` files made by hand, each breaking one bound a live book
//! keeps: each is refused whole, so the start rebuilds the book.

use super::*;
use jiff::civil::date;

const DAY: Date = date(2027, 1, 14);

/// A metric's sketch: its name and the bits of each attribute key.
type Sketch = (Vec<u8>, Vec<(String, u128)>);

/// One project as `book.bin` holds it, in the fields a test sets.
#[derive(Default)]
struct Saved {
    warned: u8,
    counted: (u64, u64),
    names: Sides<Vec<u8>>,
    series: Sides<u128>,
    sketches: Vec<Sketch>,
}

#[derive(Default)]
struct Sides<T> {
    from_yesterday: u64,
    yesterday: Vec<T>,
    today: Vec<T>,
}

/// The metric `name`, a counter of no unit, as the book keys it.
fn metric(name: &str) -> Vec<u8> {
    let mut out = vec![0];
    put_bytes(&mut out, name.as_bytes());
    put_bytes(&mut out, b"");
    out
}

fn app() -> Saved {
    Saved {
        names: Sides {
            today: vec![metric("app")],
            ..Sides::default()
        },
        series: Sides {
            today: vec![1],
            ..Sides::default()
        },
        ..Saved::default()
    }
}

fn put_sides<T>(out: &mut Vec<u8>, sides: &Sides<T>, put: impl Fn(&mut Vec<u8>, &T)) {
    put_varint(out, sides.from_yesterday);
    for set in [&sides.yesterday, &sides.today] {
        put_varint(out, set.len() as u64);
        for item in set {
            put(out, item);
        }
    }
}

/// The file of `projects` on [`DAY`].
fn file(projects: &[(i64, &Saved)]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.push(VERSION);
    out.extend_from_slice(&[7; 32]);
    out.extend_from_slice(&day_number(DAY).to_le_bytes());
    put_varint(&mut out, projects.len() as u64);
    for (id, p) in projects {
        out.extend_from_slice(&id.to_le_bytes());
        out.push(p.warned);
        put_varint(&mut out, p.counted.0);
        put_varint(&mut out, p.counted.1);
        put_sides(&mut out, &p.names, |out, m| put_bytes(out, m));
        put_sides(&mut out, &p.series, |out, id| {
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&0u64.to_le_bytes());
        });
        put_varint(&mut out, p.sketches.len() as u64);
        for (metric, keys) in &p.sketches {
            put_bytes(&mut out, metric);
            put_varint(&mut out, keys.len() as u64);
            for (key, bits) in keys {
                put_bytes(&mut out, key.as_bytes());
                out.extend_from_slice(&bits.to_le_bytes());
            }
        }
    }
    let hash = blake3::hash(&out);
    out.extend_from_slice(hash.as_bytes());
    out
}

fn refused(projects: &[(i64, &Saved)], why: &str) {
    let e = Book::load(&file(projects), DAY).err().expect(why);
    assert!(format!("{e:#}").contains(why), "{e:#}, not {why}");
}

#[test]
fn a_file_made_by_hand_within_every_bound_reads() {
    let book = Book::load(&file(&[(1, &app()), (2, &app())]), DAY).unwrap();
    assert_eq!(book.kept(1), (1, 1));
    assert_eq!(book.kept(2), (1, 1));
}

#[test]
fn more_of_todays_counted_as_yesterdays_than_today_holds_is_refused() {
    let mut p = app();
    p.series.from_yesterday = u32::MAX.into();
    refused(&[(1, &p)], "counted as yesterday's");
    p.series.from_yesterday = 2;
    refused(&[(1, &p)], "counted as yesterday's");
    p.series.from_yesterday = u64::from(u32::MAX) + 1;
    assert!(Book::load(&file(&[(1, &p)]), DAY).is_err());
}

#[test]
fn a_project_twice_is_refused() {
    refused(&[(1, &app()), (1, &app())], "project 1 twice");
}

#[test]
fn an_empty_project_is_refused() {
    let empty = Saved::default();
    let many: Vec<_> = (0..100_000).map(|id| (id, &empty)).collect();
    refused(&many, "nothing in it");
    refused(&[(1, &app()), (2, &empty)], "nothing in it");
}

#[test]
fn a_file_past_the_bytes_a_book_saves_in_is_refused_unread() {
    let big = vec![0; usize::try_from(MAX_FILE).unwrap() + 1];
    let e = Book::load(&big, DAY).err().expect("too large");
    assert!(e.to_string().contains("past the"), "{e}");
}

#[test]
fn a_book_past_its_bytes_is_refused_as_it_is_read() {
    let mut p = app();
    p.names.yesterday = vec![vec![b'a'; BOOK_BYTES]];
    refused(&[(1, &p)], "past the book's bytes");
}

#[test]
fn warned_other_than_0_or_1_is_refused() {
    let mut p = app();
    p.warned = 2;
    refused(&[(1, &p)], "warned is 2");
}

#[test]
fn sketches_out_of_their_bounds_are_refused() {
    let key = |i: usize| (format!("k{i}"), 1);
    let mut p = app();
    p.sketches = vec![(metric("app"), (0..=SKETCH_KEYS).map(key).collect())];
    refused(&[(1, &p)], "keys");
    let long = |i: usize| (format!("{i:02}{}", "k".repeat(20_000)), 1);
    p.sketches = vec![(metric("app"), (0..30).map(long).collect())];
    refused(&[(1, &p)], "sketches of");
    p.sketches = vec![(metric("app"), vec![key(0)])];
    p.warned = 1;
    refused(&[(1, &p)], "after its warning");
}

#[test]
fn an_entry_of_yesterday_and_today_is_refused() {
    let mut p = app();
    p.series.yesterday = vec![1];
    refused(&[(1, &p)], "yesterday and today");
    let mut p = app();
    p.names.today = vec![metric("app"), metric("app")];
    refused(&[(1, &p)], "twice");
}

#[test]
fn more_counted_than_today_holds_is_refused() {
    let mut p = app();
    p.counted = (1, 1);
    assert!(Book::load(&file(&[(1, &p)]), DAY).is_ok());
    p.counted = (2, 1);
    refused(&[(1, &p)], "past today's");
    p.counted = (1, 2);
    refused(&[(1, &p)], "past today's");
    p.counted = (u64::MAX, 0);
    refused(&[(1, &p)], "past today's");
}

#[test]
fn a_metric_ingest_would_refuse_is_refused() {
    let name = |m: Vec<u8>, why: &str| {
        let mut p = app();
        p.names.today = vec![m];
        refused(&[(1, &p)], why);
    };
    name(metric("bad\nname"), "metric name holds");
    name(metric("9lives"), "must start with a letter");
    name(metric(""), "is empty");
    name(b"app".to_vec(), "of no kind");
    let mut kind = metric("app");
    kind[0] = 9;
    name(kind, "of no kind");
    let mut past = metric("app");
    past.push(0);
    name(past, "past its unit");
    let mut p = app();
    p.sketches = vec![(metric("bad name"), vec![])];
    refused(&[(1, &p)], "metric name holds");
}
