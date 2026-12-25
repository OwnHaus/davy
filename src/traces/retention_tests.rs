//! Trace retention.

use super::{
    super::{State, cap},
    Retention,
};
use crate::{
    logs::store::log_days::{Flush, Mark},
    retention::TraceLock,
    test_support::scratch,
    time::DAY_NS,
    traces::{
        Span,
        store::{
            lock_dir, read_trace,
            tests::{MIDNIGHT, TRACE, span},
        },
        tags,
    },
};
use jiff::civil::{Date, date};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tantivy::Index;

/// 2026-12-04T12:00:00Z.
const NOON: i64 = MIDNIGHT + DAY_NS / 2;
const BUDGET: Duration = Duration::from_secs(60);

/// A retention of `days` by default and the projects' own days `own`,
/// which the test may change, for a writer on a root of its own.
fn retention(name: &str, days: u32, own: &[(u64, u32)]) -> (Retention, State, Settings) {
    let root = scratch(name);
    std::fs::create_dir_all(lock_dir(&root)).unwrap();
    let settings = Settings(Arc::new(Mutex::new(own.iter().copied().collect())));
    let read = settings.clone();
    let lock = TraceLock::default().with_dir(&lock_dir(&root));
    let r = Retention::new(days, move || Ok(read.0.lock().unwrap().clone()), lock);
    (r, State::new(root), settings)
}

#[derive(Clone)]
struct Settings(Arc<Mutex<HashMap<u64, u32>>>);

/// A span of `project` with id `id` that ends at `end`.
fn of(project: i64, id: u8, end: i64) -> Span {
    Span {
        project_id: project,
        ..span(id, end)
    }
}

/// The span ids of `project` in the test trace on `day`.
fn ids(root: &Path, day: Date, project: i64) -> Vec<u8> {
    let spans = read_trace(root, day, project, TRACE).unwrap();
    spans.into_iter().map(|s| s.span_id[0]).collect()
}

fn marks(flush: Flush) -> Vec<Mark> {
    flush.segments.into_iter().flat_map(|s| s.marks).collect()
}

fn days(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

fn root(state: &State) -> PathBuf {
    state.root().to_owned()
}

#[test]
fn a_day_past_every_retention_goes_whole_and_a_younger_one_loses_one_projects_spans() {
    // Project 1 keeps its spans a day, project 2 the default two.
    let (mut r, mut state, _) = retention("trace-retention-two", 2, &[(1, 1)]);
    let (d1, d2, d3) = (date(2026, 12, 1), date(2026, 12, 2), date(2026, 12, 3));
    for (n, day) in (1u8..).zip([3, 2, 1]) {
        let end = MIDNIGHT - day * DAY_NS + 1;
        state.add(vec![of(1, n, end), of(2, n + 10, end)]).unwrap();
        state.close_all().unwrap();
    }
    state.days.take();
    r.pass(&mut state, NOON, BUDGET).unwrap();
    let root = root(&state);
    assert_eq!(days(&root), ["2026-12-02", "2026-12-03"]);
    assert_eq!((ids(&root, d2, 1), ids(&root, d2, 2)), (vec![], vec![12]));
    assert_eq!((ids(&root, d3, 1), ids(&root, d3, 2)), (vec![3], vec![13]));
    assert_eq!(
        marks(state.days.take()),
        [
            Mark::Absent(BTreeSet::from([d1, d2, d3])),
            Mark::AllBut(d1, vec![]),
            Mark::Only(d2, vec![1]),
        ]
    );
    // A pass with nothing new deletes and marks nothing again.
    r.pass(&mut state, NOON, BUDGET).unwrap();
    assert_eq!(marks(state.days.take()), []);
    // The next day takes the rest of the first day, which leaves no span.
    r.pass(&mut state, NOON + DAY_NS, BUDGET).unwrap();
    assert_eq!(days(&root), ["2026-12-03"]);
    assert_eq!(ids(&root, d3, 2), [13]);
    assert_eq!(
        marks(state.days.take()),
        [Mark::AllBut(d2, vec![]), Mark::Only(d3, vec![1])]
    );
}

#[test]
fn a_change_of_retention_is_read_before_each_day_and_a_new_span_is_swept_again() {
    let (mut r, mut state, settings) = retention("trace-retention-change", 30, &[]);
    let d2 = date(2026, 12, 2);
    state.add(vec![of(1, 1, MIDNIGHT - 2 * DAY_NS)]).unwrap();
    state.add(vec![of(2, 2, MIDNIGHT - 2 * DAY_NS)]).unwrap();
    state.close_all().unwrap();
    r.pass(&mut state, NOON, BUDGET).unwrap();
    assert_eq!(ids(&root(&state), d2, 1), [1]);
    settings.0.lock().unwrap().insert(1, 1);
    r.pass(&mut state, NOON, BUDGET).unwrap();
    assert_eq!(ids(&root(&state), d2, 1), Vec::<u8>::new());
    // A span written to a swept day is cut by the next pass.
    state.add(vec![of(1, 3, MIDNIGHT - 2 * DAY_NS)]).unwrap();
    state.close_all().unwrap();
    assert_eq!(ids(&root(&state), d2, 1), [3]);
    r.pass(&mut state, NOON, BUDGET).unwrap();
    assert_eq!(
        (ids(&root(&state), d2, 1), ids(&root(&state), d2, 2)),
        (vec![], vec![2])
    );
}

#[test]
fn a_capped_day_stays_capped_when_a_project_is_cut_from_it() {
    let (mut r, mut state, _) = retention("trace-retention-capped", 30, &[(1, 1)]);
    state.max_tags = 1;
    let d2 = date(2026, 12, 2);
    let end = MIDNIGHT - 2 * DAY_NS + 1;
    let tagged = |project, id, release: &str| Span {
        attributes: vec![(tags::RELEASE_KEY.to_owned(), release.into())],
        ..of(project, id, end)
    };
    state
        .add(vec![tagged(1, 1, "a"), tagged(2, 2, "b")])
        .unwrap();
    state.close_all().unwrap();
    let capped = |root: &Path| {
        let index = Index::open_in_dir(root.join(d2.to_string())).unwrap();
        cap::capped(&index.load_metas().unwrap())
    };
    assert!(capped(&root(&state)));
    r.pass(&mut state, NOON, BUDGET).unwrap();
    let root = root(&state);
    assert_eq!((ids(&root, d2, 1), ids(&root, d2, 2)), (vec![], vec![2]));
    // The commit of the cut and the merge after it keep the mark.
    assert!(capped(&root));
}

#[test]
fn a_clean_pass_vouches_for_yesterday() {
    // Project 3 is being removed.
    let (mut r, mut state, _) = retention("trace-retention-pass", 30, &[(3, 0)]);
    let d3 = date(2026, 12, 3);
    state.add(vec![of(3, 1, MIDNIGHT - DAY_NS)]).unwrap();
    state.close_all().unwrap();
    state.days.take();
    r.pass(&mut state, NOON, BUDGET).unwrap();
    assert_eq!(days(&root(&state)), Vec::<String>::new());
    let marked = marks(state.days.take());
    assert_eq!(marked.last(), Some(&Mark::Pass(d3)));
    // A day of today on the disk changes nothing.
    state.add(vec![of(2, 2, MIDNIGHT + 1)]).unwrap();
    state.close_all().unwrap();
    state.days.take();
    r.pass(&mut state, NOON, BUDGET).unwrap();
    assert_eq!(marks(state.days.take()), [Mark::Pass(d3)]);
}

#[test]
fn a_missing_trace_directory_holds_no_day_and_is_not_made() {
    let root = scratch("trace-retention-missing");
    let read = || Ok(HashMap::from([(3, 0)]));
    let mut r = Retention::new(30, read, TraceLock::default().with_dir(&lock_dir(&root)));
    let mut state = State::new(root.clone());
    r.pass(&mut state, NOON, BUDGET).unwrap();
    assert!(!root.exists());
    // No Absent mark: an empty listing proves nothing.
    assert_eq!(marks(state.days.take()), [Mark::Pass(date(2026, 12, 3))]);
}

#[test]
fn settings_that_cannot_be_read_stop_the_pass_before_it_deletes() {
    let root = scratch("trace-retention-unread");
    std::fs::create_dir_all(&root).unwrap();
    let read = || Err(anyhow::anyhow!("database is locked"));
    let mut r = Retention::new(1, read, TraceLock::default().with_dir(&lock_dir(&root)));
    let mut state = State::new(root.clone());
    state.add(vec![of(1, 1, MIDNIGHT - 5 * DAY_NS)]).unwrap();
    state.close_all().unwrap();
    let e = r.pass(&mut state, NOON, BUDGET).unwrap_err();
    assert_eq!(
        format!("{e:#}"),
        "reading the retention settings: database is locked"
    );
    assert_eq!(days(&root), ["2026-11-29"]);
}
