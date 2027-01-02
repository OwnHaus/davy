use super::*;
use crate::store;
use jiff::civil::date;

fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "shop").unwrap();
    store::create_project(&c, "blog").unwrap();
    c
}

fn day(series: u64, names: u64, overflow: u64, refused: u64) -> Day {
    Day {
        series,
        names,
        overflow,
        refused,
        ..Day::default()
    }
}

fn row(c: &Connection, day: &str, project: i64) -> (i64, i64, i64, i64) {
    c.query_row(
        "SELECT series, names, overflow, refused FROM metric_days
         WHERE day=?1 AND project_id=?2",
        params![day, project],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

#[test]
fn the_server_default_is_recorded_and_read() {
    let c = memory();
    assert_eq!(default(&c).unwrap(), DEFAULT_SERIES);
    record_default(&c, 2_000).unwrap();
    assert_eq!(default(&c).unwrap(), 2_000);
    record_default(&c, 300).unwrap();
    assert_eq!(default(&c).unwrap(), 300);
}

#[test]
fn caps_read_each_project_its_own_and_its_slug() {
    let c = memory();
    set(&c, 1, Some(800)).unwrap();
    let caps = caps(&c, Some(2_000)).unwrap();
    assert_eq!(caps.default, Some(2_000));
    assert_eq!(caps.projects.get(&1), Some(&800));
    assert_eq!(caps.projects.get(&2), None);
    assert_eq!(caps.slugs.get(&2).map(String::as_str), Some("blog"));
    let book = Book::new(crate::metrics::HashKey::new([3; 32]));
    book.set_caps(caps);
    assert_eq!((book.cap(1), book.cap(2)), (800, 2_000));

    set(&c, 1, None).unwrap();
    assert_eq!(project(&c, 1).unwrap(), None);
}

#[test]
fn a_cap_out_of_bounds_is_refused_by_the_column() {
    let c = memory();
    assert!(set(&c, 1, Some(99)).is_err());
    assert!(set(&c, 1, Some(100_001)).is_err());
    set(&c, 1, Some(100)).unwrap();
    assert_eq!(project(&c, 1).unwrap(), Some(100));
}

#[test]
fn days_keep_the_most_series_and_add_up_folds() {
    let c = memory();
    let d = date(2027, 1, 1);
    write_days(&c, &[(d, 1, day(10, 2, 5, 1)), (d, 2, day(3, 1, 0, 0))]).unwrap();
    write_days(&c, &[(d, 1, day(12, 2, 7, 2))]).unwrap();
    // A later flush that kept fewer, as after a restart, lowers nothing.
    write_days(&c, &[(d, 1, day(4, 1, 0, 0))]).unwrap();
    assert_eq!(row(&c, "2027-01-01", 1), (12, 2, 12, 3));
    assert_eq!(row(&c, "2027-01-01", 2), (3, 1, 0, 0));
}

#[test]
fn days_of_a_removed_project_are_skipped() {
    let c = memory();
    write_days(&c, &[(date(2027, 1, 1), 9, day(1, 1, 0, 0))]).unwrap();
    let n: i64 = c
        .query_row("SELECT count(*) FROM metric_days", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
}

/// A flush after the removal sweep took the project's rows, while the
/// project row is still there, puts none back.
#[test]
fn days_of_a_project_being_removed_are_skipped() {
    let c = memory();
    c.execute_batch("INSERT INTO removed_projects(id, slug, removed_at) VALUES (1, 'shop', 5)")
        .unwrap();
    let d = date(2027, 1, 1);
    write_days(&c, &[(d, 1, day(1, 1, 0, 0)), (d, 2, day(2, 1, 0, 0))]).unwrap();
    let n: i64 = c
        .query_row(
            "SELECT count(*) FROM metric_days WHERE project_id=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(row(&c, "2027-01-01", 2), (2, 1, 0, 0));
}

/// `davy project quota --metric-series` sets and shows a project's own
/// cap, `default` and `--clear` give it back to the server's, and a cap
/// out of bounds is refused by the flag. The line shows only once the
/// project has a cap of its own or the flag is given.
#[tokio::test]
async fn the_quota_cli_sets_and_shows_the_series_cap() {
    use crate::quota::cli;
    use clap::Parser as _;
    crate::test_support::away_from_midnight().await;
    let data = crate::test_support::scratch("series-cli");
    let mut c = store::open(&data).unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "shop").unwrap();
    record_default(&c, 3_000).unwrap();
    let dir = data.to_str().unwrap();
    let run = |extra: &[&str]| {
        let args = [&["quota", "shop", "--data", dir][..], extra].concat();
        let mut out = Vec::new();
        cli::run(&mut out, &cli::Args::try_parse_from(args).unwrap()).unwrap();
        let out = String::from_utf8(out).unwrap();
        (out.lines().find(|l| l.starts_with("metric series"))).map(str::to_owned)
    };
    assert_eq!(run(&[]), None);
    let set = run(&["--metric-series", "20000"]);
    assert_eq!(set.as_deref(), Some("metric series: 20,000 new a day"));
    assert_eq!(project(&c, 1).unwrap(), Some(20_000));
    assert_eq!(run(&[]), set);
    let back = run(&["--metric-series", "default"]);
    assert_eq!(
        back.as_deref(),
        Some("metric series: default, 3,000 new a day")
    );
    assert_eq!(project(&c, 1).unwrap(), None);
    run(&["--metric-series", "500"]);
    assert_eq!(
        run(&["--clear"]).as_deref(),
        Some("metric series: default, 3,000 new a day")
    );
    assert_eq!(project(&c, 1).unwrap(), None);
    let refused =
        cli::Args::try_parse_from(["quota", "shop", "--data", dir, "--metric-series", "99"]);
    let message = refused.err().unwrap().to_string();
    assert!(
        message.contains("expected new series a day from 100 to 100,000, got \"99\", or default"),
        "{message}"
    );
    drop(c);
    std::fs::remove_dir_all(&data).unwrap();
}
