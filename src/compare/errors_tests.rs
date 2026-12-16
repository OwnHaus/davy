use super::*;
use crate::{event::ErrorEvent, store};
use serde_json::json;

/// 2025-11-20 00:00 UTC in unix milliseconds.
const T: i64 = 1_763_596_800_000;
const H: i64 = 3_600_000;
const MS: i64 = 1_000_000;

fn releases(rows: &[(i64, &str, i64)]) -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    for slug in ["shop", "api"] {
        store::create_project(&c, slug).unwrap();
    }
    for &(project, version, first_seen) in rows {
        c.execute(
            "INSERT INTO releases VALUES (?1, ?2, ?3)",
            params![project, version, first_seen],
        )
        .unwrap();
    }
    c
}

/// A row of `release_sessions` of `release` in `project` at `hour`.
fn sessions(c: &Connection, project: i64, release: &str, hour: i64) {
    c.execute(
        "INSERT INTO release_sessions VALUES (?1, ?2, ?3, 'production', 1, 0, 0, 0)",
        params![project, hour, release],
    )
    .unwrap();
}

fn newest(c: &Connection, until_ms: i64) -> Result<Vec<String>> {
    newest_releases(c, 1, "shop", until_ms * MS).map(|r| r.values().to_vec())
}

#[test]
fn the_two_newest_releases_first_seen_before_until_newer_first() {
    let c = releases(&[
        (1, "1.3.0", T),
        (1, "1.4.0", T + 10),
        (1, "1.4.1", T + 10),
        (1, "1.5.0", T + 20),
        // Events without a release name none, and are not one.
        (1, "", T + 30),
        (1, "2.0.0", T + 40),
        (2, "9.0", T + 30),
    ]);
    assert_eq!(newest(&c, T + 40).unwrap(), ["1.5.0", "1.4.1"]);
    // On the same millisecond the greater version is the newer.
    assert_eq!(newest(&c, T + 20).unwrap(), ["1.4.1", "1.4.0"]);
    assert_eq!(newest(&c, T + 41).unwrap(), ["2.0.0", "1.5.0"]);
}

#[test]
fn fewer_than_two_releases_before_until_are_refused() {
    let c = releases(&[(1, "1.3.0", T), (1, "1.4.0", T + 10), (2, "9.0", T - 10)]);
    assert_eq!(
        newest(&c, T + 10).unwrap_err().to_string(),
        "shop has one release first seen before until, \"1.3.0\", so give values to compare it with"
    );
    assert_eq!(
        newest(&c, T).unwrap_err().to_string(),
        "shop has no release first seen before until, so give values"
    );
}

#[test]
fn a_release_with_sessions_and_no_error_is_first_seen_at_its_first_hour() {
    let c = releases(&[(1, "1.4.0", T), (1, "1.5.0", T + H)]);
    sessions(&c, 1, "1.6.0", T + 3 * H);
    sessions(&c, 1, "1.6.0", T + 2 * H);
    // Sessions before its first error make 1.5.0 seen an hour before T.
    sessions(&c, 1, "1.5.0", T - H);
    sessions(&c, 1, "", T + 4 * H);
    sessions(&c, 2, "9.0", T + 4 * H);
    assert_eq!(newest(&c, T + 5 * H).unwrap(), ["1.6.0", "1.4.0"]);
    // Before its first hour 1.6.0 is not one.
    assert_eq!(newest(&c, T + 2 * H).unwrap(), ["1.4.0", "1.5.0"]);
    // Sessions alone make two releases, and on the same millisecond as an
    // error's release the greater version is the newer.
    let c = releases(&[(1, "2.0.0", T)]);
    sessions(&c, 1, "2.0.1", T);
    assert_eq!(newest(&c, T + H).unwrap(), ["2.0.1", "2.0.0"]);
    let c = releases(&[]);
    sessions(&c, 1, "3.0.0", T);
    sessions(&c, 1, "3.1.0", T + H);
    assert_eq!(newest(&c, T + 2 * H).unwrap(), ["3.1.0", "3.0.0"]);
}

#[test]
fn an_issue_without_a_title_gives_its_place_to_the_next() {
    let c = releases(&[]);
    for (i, title) in (1_u32..).zip(["ant", "bee", "cat", "dog", "eel"]) {
        let raw = json!({"event_id": format!("{i:032x}"), "message": title});
        let e = ErrorEvent {
            timestamp: T,
            received_at: T,
            ..ErrorEvent::parse(raw).unwrap()
        };
        store::insert(&c, 1, &e).unwrap();
    }
    // Issue 99 has the most events but no row, as when it was deleted
    // after the counts were read.
    let tally = ErrorTally {
        by_issue: HashMap::from([(99, 9), (1, 5), (2, 4), (3, 3), (4, 2), (5, 1)]),
        ..ErrorTally::default()
    };
    let top: Vec<(i64, String, u64)> = top_issues(&c, &[tally], 0, false)
        .unwrap()
        .into_iter()
        .map(|t| (t.id, t.title, t.events))
        .collect();
    let want: Vec<(i64, String, u64)> = [
        (1, "ant", 5),
        (2, "bee", 4),
        (3, "cat", 3),
        (4, "dog", 2),
        (5, "eel", 1),
    ]
    .into_iter()
    .map(|(id, t, n)| (id, t.to_owned(), n))
    .collect();
    assert_eq!(top, want);
}
