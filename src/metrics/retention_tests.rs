//! Metric retention on hot days.

use super::{Retention, lock_dir};
use crate::{
    logs::store::log_days::{Flush, Mark},
    metrics::{
        HashKey,
        read::{DAY, HOUR},
        stats::fixture::{DAY0, KEY, NOW, counter, day, key, segment},
        store::{self, Doc},
    },
    retention::MetricLock,
    test_support::scratch,
};
use jiff::civil::Date;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tantivy::{
    Index, Term,
    collector::Count,
    query::{BooleanQuery, Occur, Query, TermQuery},
    schema::IndexRecordOption,
};

const BUDGET: Duration = Duration::from_secs(60);
const NOW_NS: i64 = NOW * 1_000_000_000;

#[derive(Clone)]
struct Settings(Arc<Mutex<HashMap<u64, u32>>>);

fn retention(name: &str, days: u32, own: &[(u64, u32)]) -> (Retention, PathBuf, Settings) {
    let root = scratch(name).join("metrics");
    std::fs::create_dir_all(lock_dir(&root)).unwrap();
    let settings = Settings(Arc::new(Mutex::new(own.iter().copied().collect())));
    let read = settings.clone();
    let lock = MetricLock::default().with_dir(&lock_dir(&root));
    let r = Retention::new(days, move || Ok(read.0.lock().unwrap().clone()), lock);
    (r, root, settings)
}

/// Writes a day `back` days before [`DAY0`]: for projects 1 and 2 a
/// series with a minute and an hour row, a bounds document, the hour's
/// marker, the server's minute mark and a refusal mark of project 2.
/// Ends the segment when `ended`.
fn write_day(root: &Path, back: i64, ended: bool) -> Date {
    let at = DAY0 - back * DAY + HOUR;
    let mut seg = segment(root, at, 1);
    let hash = HashKey::new(KEY);
    for project in [1, 2] {
        let k = key("requests", crate::metrics::Kind::Counter, "", &[]);
        let id = seg
            .series_id(k.id(project, &hash), project, &k, false)
            .unwrap();
        seg.add_row(Doc::Minute, at, id, 0, &counter(1.0)).unwrap();
        seg.add_row(Doc::Hour, at, id, 0, &counter(1.0)).unwrap();
    }
    seg.bounds_id(&crate::metrics::Bounds::new(&[1.0, 2.0], &hash).unwrap())
        .unwrap();
    seg.add_hour_built(at).unwrap();
    seg.add_mark(0, at, None).unwrap();
    seg.add_mark(2, at, Some(3)).unwrap();
    seg.close().unwrap();
    let d = day(at);
    if ended {
        std::fs::write(store::ended_file(root, d, 1), b"").unwrap();
    }
    d
}

/// The documents of `doc` in `day`, of `project` when given.
fn count(root: &Path, d: Date, doc: Doc, project: Option<u64>) -> usize {
    let f = store::schema().1;
    let term = |field, v: u64| -> Box<dyn Query> {
        Box::new(TermQuery::new(
            Term::from_field_u64(field, v),
            IndexRecordOption::Basic,
        ))
    };
    let mut must = vec![(Occur::Must, term(f.doc, doc.code()))];
    if let Some(p) = project {
        must.push((Occur::Must, term(f.project, p)));
    }
    let query = BooleanQuery::new(must);
    let mut n = 0;
    for (number, _) in store::segments(root, d).unwrap() {
        let index = Index::open_in_dir(store::segment_dir(root, d, number)).unwrap();
        n += index
            .reader()
            .unwrap()
            .searcher()
            .search(&query, &Count)
            .unwrap();
    }
    n
}

fn marks(flush: Option<Flush>) -> Vec<Mark> {
    flush
        .map(|f| f.segments.into_iter().flat_map(|s| s.marks).collect())
        .unwrap_or_default()
}

fn present(days: &[Date]) -> Mark {
    Mark::Absent(days.iter().copied().collect::<BTreeSet<_>>())
}

#[test]
fn minute_rows_and_marks_go_after_minute_days() {
    let (mut r, root, _) = retention("metric-retention-minutes", 400, &[]);
    let old = write_day(&root, 31, true);
    let young = write_day(&root, 29, true);
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    assert_eq!(count(&root, old, Doc::Minute, None), 0);
    assert_eq!(count(&root, old, Doc::Mark, None), 0);
    assert_eq!(count(&root, old, Doc::Hour, None), 2);
    assert_eq!(count(&root, old, Doc::Series, None), 2);
    assert_eq!(count(&root, old, Doc::Bounds, None), 1);
    assert_eq!(count(&root, old, Doc::HourBuilt, None), 1);
    assert_eq!(count(&root, young, Doc::Minute, None), 2);
    assert_eq!(count(&root, young, Doc::Mark, None), 2);
    // Minutes are no project's retention, so nothing is marked cut.
    assert_eq!(
        marks(r.marks().take_up_to(10)),
        vec![present(&[old, young])]
    );
}

#[test]
fn an_unended_segment_keeps_its_minutes() {
    let (mut r, root, _) = retention("metric-retention-unended", 400, &[]);
    let old = write_day(&root, 31, false);
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    assert_eq!(count(&root, old, Doc::Minute, None), 2);
}

#[test]
fn a_day_past_the_retention_goes_whole() {
    let (mut r, root, _) = retention("metric-retention-whole", 20, &[]);
    let old = write_day(&root, 21, true);
    let young = write_day(&root, 19, true);
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    assert!(!root.join(old.to_string()).exists());
    assert_eq!(count(&root, young, Doc::Hour, None), 2);
    let got = marks(r.marks().take_up_to(10));
    assert_eq!(got, vec![present(&[old, young]), Mark::AllBut(old, vec![])]);
}

#[test]
fn a_project_of_a_shorter_retention_loses_only_its_own() {
    let (mut r, root, _) = retention("metric-retention-project", 400, &[(2, 10)]);
    let old = write_day(&root, 11, true);
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    for doc in [Doc::Series, Doc::Minute, Doc::Hour, Doc::Mark] {
        assert_eq!(count(&root, old, doc, Some(2)), 0, "{doc:?}");
    }
    assert_eq!(count(&root, old, Doc::Hour, Some(1)), 1);
    assert_eq!(count(&root, old, Doc::Minute, Some(1)), 1);
    assert_eq!(count(&root, old, Doc::HourBuilt, None), 1);
    assert_eq!(count(&root, old, Doc::Mark, Some(0)), 1);
    assert_eq!(count(&root, old, Doc::Bounds, None), 1);
    let got = marks(r.marks().take_up_to(10));
    assert_eq!(got[1], Mark::Only(old, vec![2]));
}

#[test]
fn every_project_past_its_retention_but_one_keeps_the_markers() {
    let (mut r, root, _) = retention("metric-retention-all-but", 10, &[(1, 400)]);
    let old = write_day(&root, 11, true);
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    assert_eq!(count(&root, old, Doc::Hour, Some(2)), 0);
    assert_eq!(count(&root, old, Doc::Hour, Some(1)), 1);
    assert_eq!(count(&root, old, Doc::HourBuilt, None), 1);
    assert_eq!(count(&root, old, Doc::Mark, Some(0)), 1);
}

#[test]
fn the_writers_window_is_never_cut() {
    let (mut r, root, _) = retention("metric-retention-window", 1, &[]);
    let yesterday = write_day(&root, 1, true);
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    assert_eq!(count(&root, yesterday, Doc::Hour, None), 2);
}

#[test]
fn a_removed_project_is_vouched_for_after_a_clean_pass() {
    let (mut r, root, _) = retention("metric-retention-removed", 400, &[(2, 0)]);
    let old = write_day(&root, 5, true);
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    r.vouch(NOW_NS);
    assert_eq!(count(&root, old, Doc::Hour, Some(2)), 0);
    assert_eq!(count(&root, old, Doc::Hour, Some(1)), 1);
    let got = marks(r.marks().take_up_to(10));
    // The window reaches two days back, and the day before it is vouched.
    assert_eq!(got.last(), Some(&Mark::Pass(day(NOW - 3 * DAY))));
}

#[test]
fn a_symlink_or_a_file_named_like_a_day_is_left_alone() {
    let (mut r, root, _) = retention("metric-retention-strays", 400, &[(2, 10)]);
    let (_, outside, _) = retention("metric-retention-strays-outside", 400, &[]);
    let linked = write_day(&outside, 11, true);
    std::os::unix::fs::symlink(
        outside.join(linked.to_string()),
        root.join(linked.to_string()),
    )
    .unwrap();
    let file = day(DAY0 - 12 * DAY);
    std::fs::write(root.join(file.to_string()), b"").unwrap();
    assert!(
        r.pass(&root, NOW_NS, BUDGET).unwrap(),
        "a stray fails no pass, so a removal is vouched for"
    );
    assert_eq!(count(&outside, linked, Doc::Hour, Some(2)), 1, "not cut");
    assert!(root.join(linked.to_string()).is_symlink());
    assert!(root.join(file.to_string()).is_file());
}

#[test]
fn a_day_tried_again_waits_with_its_mark_once() {
    let (mut r, _, _) = retention("metric-retention-wait-once", 400, &[]);
    let d = day(DAY0 - 20 * DAY);
    for _ in 0..3 {
        r.wait(d, Mark::AllBut(d, vec![2]));
    }
    r.wait(d, Mark::AllBut(d, vec![]));
    assert_eq!(r.waiting.len(), 2, "each mark once");
}
