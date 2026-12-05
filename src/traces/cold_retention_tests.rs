use super::super::{
    super::{Retention, State, lock_dir, read_trace, tests::TRACE},
    turn::tests::nth,
};
use crate::{
    logs::store::{
        cold::{Kind, layout},
        log_days::Mark,
    },
    retention::TraceLock,
    test_support::scratch,
    time::{DAY_NS, day_of, now_ns},
};
use jiff::civil::Date;
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

type Settings = Arc<Mutex<HashMap<u64, u32>>>;

const PASS: Duration = Duration::from_secs(60);

/// A retention of `default` days and the projects' own `settings`, which
/// turns days older than 3 cold.
fn retention(root: &Path, default: u32, settings: &Settings) -> Retention {
    std::fs::create_dir_all(lock_dir(root)).unwrap();
    let read = Arc::clone(settings);
    let lock = TraceLock::default().with_dir(&lock_dir(root));
    Retention::new(default, move || Ok(read.lock().unwrap().clone()), lock).with_hot_days(Some(3))
}

/// Six spans of projects 1, 2 and 3 on the day `back` days ago, turned
/// cold.
fn cold_day(state: &mut State, r: &mut Retention, back: i64) -> Date {
    let day = day_of(now_ns() - back * DAY_NS);
    state
        .add((0..6).map(|i| spans_of(day, i)).collect())
        .unwrap();
    state.commit().unwrap();
    state.turn_cold(day, r).unwrap();
    day
}

/// Span `i` of `day`, of project `1 + i % 3`, all in the test trace.
fn spans_of(day: Date, i: u8) -> crate::traces::Span {
    let mut s = nth(day, i);
    s.project_id = 1 + i64::from(i % 3);
    s.trace_id = TRACE;
    s
}

/// The span ids of each project in the test trace on `day`.
fn ids(root: &Path, day: Date) -> Vec<Vec<u8>> {
    (1..=3)
        .map(|p| {
            let spans = read_trace(root, day, p, TRACE).unwrap();
            spans.into_iter().map(|s| s.span_id[0]).collect()
        })
        .collect()
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn marks(state: &State) -> Vec<Mark> {
    let flush = state.days.take();
    flush.segments.into_iter().flat_map(|s| s.marks).collect()
}

#[test]
fn a_shorter_project_retention_takes_that_projects_cold_file() {
    let root = scratch("span-cold-retention-project");
    let settings = Settings::default();
    let mut r = retention(&root, 30, &settings);
    let mut state = State::new(root.clone());
    let day = cold_day(&mut state, &mut r, 10);
    // A late span makes the day hot and cold both.
    state.add(vec![spans_of(day, 7)]).unwrap();
    state.commit().unwrap();
    r.pass(&mut state, now_ns(), PASS).unwrap();
    drop(marks(&state));
    assert_eq!(ids(&root, day), [vec![1, 4], vec![2, 5, 8], vec![3, 6]]);

    settings.lock().unwrap().insert(2, 5);
    r.pass(&mut state, now_ns(), PASS).unwrap();
    assert_eq!(ids(&root, day), [vec![1, 4], vec![], vec![3, 6]]);
    let seg = layout::segment_dir(&root, day, 1);
    assert_eq!(names(&seg), ["1.dsc", "3.dsc"]);
    // The cold pass and the hot one mark the same pair.
    assert_eq!(
        marks(&state),
        [Mark::Only(day, vec![2]), Mark::Only(day, vec![2])]
    );
    r.pass(&mut state, now_ns(), PASS).unwrap();
    assert_eq!(marks(&state), [], "once");

    settings.lock().unwrap().extend([(1, 5), (3, 5)]);
    r.pass(&mut state, now_ns(), PASS).unwrap();
    assert_eq!(ids(&root, day), [Vec::<u8>::new(), vec![], vec![]]);
    assert!(!layout::day_dir(&root, day).exists());
    assert!(!root.join(day.to_string()).exists());
    assert_eq!(names(&root.join(".trash")), Vec::<String>::new());
    state.close_all().unwrap();
}

#[test]
fn a_cold_day_older_than_every_retention_goes_whole() {
    let root = scratch("span-cold-retention-day");
    let settings = Settings::default();
    let mut r = retention(&root, 30, &settings);
    let mut state = State::new(root.clone());
    let old = cold_day(&mut state, &mut r, 20);
    let young = cold_day(&mut state, &mut r, 10);
    state.close_all().unwrap();
    // An empty directory a cut left, say, holds no span of its day.
    let empty = day_of(now_ns() - 12 * DAY_NS);
    std::fs::create_dir(layout::day_dir(&root, empty)).unwrap();

    let mut r = retention(&root, 15, &settings);
    let mut state = State::new(root.clone());
    r.pass(&mut state, now_ns(), PASS).unwrap();
    assert!(!layout::day_dir(&root, old).exists());
    assert_eq!(layout::segments(&root, young).unwrap(), [1]);
    assert_eq!(ids(&root, young), [vec![1, 4], vec![2, 5], vec![3, 6]]);
    let marks = marks(&state);
    assert_eq!(
        marks,
        [
            Mark::Absent(BTreeSet::from([old, young])),
            Mark::AllBut(old, Vec::new()),
        ]
    );
    assert_eq!(names(&root.join(".trash")), Vec::<String>::new());
}

#[test]
fn a_day_turning_cold_is_cut_once_it_is_cold() {
    let root = scratch("span-cold-retention-busy");
    let settings = Settings::default();
    let mut r = retention(&root, 30, &settings);
    let mut state = State::new(root.clone());
    let cold = cold_day(&mut state, &mut r, 10);
    let later = day_of(now_ns() - 9 * DAY_NS);
    state.add(vec![spans_of(later, 1)]).unwrap();
    state.commit().unwrap();
    state.start_job(later).unwrap();
    settings.lock().unwrap().insert(2, 5);
    // The hot pass stops the job, as it deletes from the day, and the cold
    // one cuts the day that is cold.
    r.pass(&mut state, now_ns(), PASS).unwrap();
    assert_eq!(ids(&root, cold), [vec![1, 4], vec![], vec![3, 6]]);
    assert_eq!(ids(&root, later), [Vec::<u8>::new(), vec![], vec![]]);
    assert_eq!(layout::segments(&root, later).unwrap(), Vec::<u32>::new());
    state.end_job(&mut r).unwrap();
    assert!(!state.cold.busy(later));
    state.close_all().unwrap();
}

#[test]
fn a_cold_pass_leaves_a_day_alone_while_it_turns_cold_again() {
    let root = scratch("span-cold-retention-turning");
    let settings = Settings::default();
    let mut r = retention(&root, 30, &settings);
    let mut state = State::new(root.clone());
    let day = cold_day(&mut state, &mut r, 10);
    state.add(vec![spans_of(day, 7)]).unwrap();
    state.commit().unwrap();
    let (there, go) = state.cold.pause_next();
    state.start_job(day).unwrap();
    there.recv_timeout(PASS).unwrap();
    // A cold pass on its own: cutting every project empties segment 1,
    // and the cold day would go whole with the segment being written.
    settings.lock().unwrap().extend([(1, 5), (2, 5), (3, 5)]);
    r.refresh().unwrap();
    assert!(!state.cold_retention(&mut r, now_ns()).unwrap(), "skipped");
    assert_eq!(layout::segments(&root, day).unwrap(), [1]);
    // Settings back as they were, so the hot day needs no cut and the
    // segment being written takes its place.
    let cut = std::mem::take(&mut *settings.lock().unwrap());
    r.refresh().unwrap();
    go.send(()).unwrap();
    state.end_job(&mut r).unwrap();
    assert_eq!(layout::segments(&root, day).unwrap(), [1, 2]);
    assert!(!root.join(day.to_string()).exists());

    *settings.lock().unwrap() = cut;
    r.pass(&mut state, now_ns(), PASS).unwrap();
    assert_eq!(ids(&root, day), [Vec::<u8>::new(), vec![], vec![]]);
    assert!(!layout::day_dir(&root, day).exists());
    state.close_all().unwrap();
}

#[test]
fn a_removed_projects_hot_and_cold_spans_go_and_the_pass_vouches() {
    let root = scratch("span-cold-retention-removal");
    let settings = Settings::default();
    let mut r = retention(&root, 30, &settings);
    let mut state = State::new(root.clone());
    let cold = cold_day(&mut state, &mut r, 10);
    let hot = day_of(now_ns() - 2 * DAY_NS);
    state
        .add((0..3).map(|i| spans_of(hot, i)).collect())
        .unwrap();
    state.close_all().unwrap();
    drop(marks(&state));

    // Project 3 is being removed.
    settings.lock().unwrap().insert(3, 0);
    r.pass(&mut state, now_ns(), PASS).unwrap();
    assert_eq!(ids(&root, cold), [vec![1, 4], vec![2, 5], vec![]]);
    assert_eq!(ids(&root, hot), [vec![1], vec![2], vec![]]);
    let seg = layout::segment_dir(&root, cold, 1);
    assert_eq!(
        layout::files(Kind::Spans, &seg).unwrap(),
        [(1, seg.join("1.dsc")), (2, seg.join("2.dsc"))]
    );
    assert_eq!(
        marks(&state),
        [
            Mark::Absent(BTreeSet::from([cold, hot])),
            Mark::Only(cold, vec![3]),
            Mark::Only(hot, vec![3]),
            Mark::Pass(day_of(now_ns() - DAY_NS)),
        ]
    );
}
