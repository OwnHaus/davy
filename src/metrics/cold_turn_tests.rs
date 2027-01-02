//! The cold turn of metric days: a day reads the same hot and cold.

use super::roots;
use crate::{
    logs::store::cold::{Kind, layout, turn::Step},
    metrics::{
        HashKey,
        cold::{convert, file::MetricFile, format::Part, minutes_root},
        days::Days,
        minutes::{Limits, State},
        read::{DAY, HOUR, MINUTE},
        retention::{Retention, lock_dir},
        stats::{
            Agg, Step as Every,
            fixture::{
                self, DAY0, KEY, NOW, PROJECT, ample, counter, done, gauge, hist_minute, key,
                log_hist, minute, segment, stale, with_exemplar,
            },
            metric_stats,
        },
        store::{self, Segment},
    },
    retention::MetricLock,
};
use jiff::civil::Date;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

pub(in crate::metrics) const NOW_NS: i64 = NOW * 1_000_000_000;
/// The day the tests turn cold, five days before [`DAY0`].
pub(in crate::metrics) const AT: i64 = DAY0 - 5 * DAY;
const NAMES: [&str; 4] = ["requests", "queue", "latency", "size"];
const BOUNDS: [f64; 3] = [1.0, 10.0, 100.0];
const ROUTES: [&str; 3] = ["a", "b", "c"];

/// A fixed sequence of numbers, so a failure comes back the same.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// A quarter of an integer, so every sum of them is exact and reads
    /// the same in any order: cold rows fold by series, hot ones by time.
    fn value(&mut self) -> f64 {
        f64::from(u32::try_from(self.below(20_000)).unwrap()) / 4.0
    }

    fn values(&mut self) -> Vec<f64> {
        (0..=self.below(4)).map(|_| self.value()).collect()
    }
}

pub(in crate::metrics) fn root(name: &str) -> PathBuf {
    let root = fixture::root(name);
    std::fs::create_dir_all(lock_dir(&root)).unwrap();
    root
}

fn retention(root: &Path) -> Retention {
    let lock = MetricLock::default().with_dir(&lock_dir(root));
    Retention::new(400, || Ok(HashMap::new()), lock).with_hot_days(Some(1))
}

pub(in crate::metrics) fn state(root: &Path) -> State {
    State::start(root, HashKey::new(KEY), Limits::default(), NOW_NS).unwrap()
}

fn kind(name: &str) -> crate::metrics::Kind {
    match name {
        "requests" => crate::metrics::Kind::Counter,
        "queue" => crate::metrics::Kind::Gauge,
        _ => crate::metrics::Kind::Histogram,
    }
}

/// Writes one random row of `name` for `route` at `at`.
fn row(seg: &mut Segment, rng: &mut Rng, name: &str, route: &str, at: i64) {
    let k = key(name, kind(name), "", &[("route", route)]);
    match name {
        "requests" => {
            let mut r = counter(rng.value());
            if rng.below(5) == 0 {
                let trace = u8::try_from(rng.below(200) + 1).unwrap();
                r = with_exemplar(r, trace, rng.value(), at + 3);
            }
            minute(seg, &k, at, &r);
        }
        "queue" if rng.below(8) == 0 => minute(seg, &k, at, &stale(at + 30)),
        "queue" => minute(seg, &k, at, &gauge(&rng.values(), at + 20)),
        "latency" => minute(seg, &k, at, &log_hist(&rng.values())),
        _ => hist_minute(seg, &k, at, &rng.values(), &BOUNDS),
    }
}

/// Writes random minute rows of every kind into the segment of `day_at`
/// numbered `number`, with the server's minute marks and refusal marks
/// of [`PROJECT`], from `seed`. Hours are left for the day's end.
pub(in crate::metrics) fn fill(seg: &mut Segment, seed: u64, hours: &[i64]) {
    let mut rng = Rng(seed);
    for hour in hours {
        for m in 0..60 {
            if rng.below(3) != 0 {
                continue;
            }
            let at = AT + hour * HOUR + m * MINUTE;
            for name in NAMES {
                for route in ROUTES {
                    if rng.below(2) == 0 {
                        row(seg, &mut rng, name, route, at);
                    }
                }
            }
            seg.add_mark(0, at, None).unwrap();
            if rng.below(10) == 0 {
                seg.add_mark(PROJECT, at, Some(rng.below(9) + 1)).unwrap();
            }
        }
    }
}

/// Every answer for the day: each name, agg, step, with and without
/// `by`, an error as its text.
pub(in crate::metrics) fn answers(root: &Path) -> Vec<String> {
    let mut all = Vec::new();
    let steps = [
        Every::Every(MINUTE),
        Every::Every(HOUR),
        Every::Whole,
        Every::Pick,
    ];
    for name in NAMES {
        for agg in Agg::ALL {
            for step in steps {
                for by in [Vec::new(), vec!["route".to_owned()]] {
                    let mut q = fixture::query(name, agg, AT, AT + DAY, step);
                    q.by = by;
                    let got = metric_stats(root, &q, NOW, &ample()).map_err(|e| format!("{e:#}"));
                    all.push(format!("{name} {agg:?} {step:?} {:?}: {got:?}", q.by));
                }
            }
        }
    }
    all
}

/// Asserts that `a` and `b` are the same answers, naming the first that
/// differs.
pub(in crate::metrics) fn same(a: &[String], b: &[String], what: &str) {
    assert_eq!(a.len(), b.len(), "{what}");
    for (a, b) in a.iter().zip(b) {
        assert_eq!(a, b, "{what}");
    }
}

/// How many answers have rows.
fn with_rows(root: &Path) -> usize {
    (NAMES.iter())
        .flat_map(|name| Agg::ALL.map(|agg| fixture::query(name, agg, AT, AT + DAY, Every::Whole)))
        .filter(|q| metric_stats(root, q, NOW, &ample()).is_ok_and(|s| s.rows > 0))
        .count()
}

pub(in crate::metrics) fn day() -> Date {
    fixture::day(AT)
}

/// Fills a hot root and a cold one alike, ends the hot one and turns the
/// other cold.
fn hot_and_cold(name: &str, seed: u64) -> (PathBuf, PathBuf, Retention, State) {
    let hot = root(&format!("{name}-hot"));
    let cold = root(&format!("{name}-cold"));
    for root in [&hot, &cold] {
        let mut seg = segment(root, AT, 1);
        fill(&mut seg, seed, &[1, 2, 7, 23]);
        done(seg);
    }
    built(&hot);
    let mut r = retention(&cold);
    let mut st = state(&cold);
    r.turn_cold(&mut st, &cold, day(), NOW_NS).unwrap();
    (hot, cold, r, st)
}

/// Ends the day under `root`, which builds its hours: a hot read of a
/// day whose hours are built reads what a cold one does, the rows it
/// counts and the exemplars it picks included.
pub(in crate::metrics) fn built(root: &Path) {
    Days::new(root.to_path_buf(), HashKey::new(KEY))
        .end(day())
        .unwrap();
}

pub(in crate::metrics) fn is_cold(root: &Path, number: u32) -> bool {
    !store::segment_dir(root, day(), number).exists()
        && layout::segment_dir(root, day(), number).is_dir()
        && layout::segment_dir(&minutes_root(root), day(), number).is_dir()
}

#[test]
fn every_agg_reads_the_same_hot_and_cold() {
    for seed in [0x5eed, 0xdead_beef, 42] {
        let (hot, cold, _, _) = hot_and_cold(&format!("cold-same-{seed}"), seed);
        assert!(is_cold(&cold, 1));
        assert!(!cold.join(day().to_string()).exists(), "the hot day went");
        let rows = with_rows(&hot);
        assert!(rows >= 20, "the rows read: {rows}");
        same(&answers(&hot), &answers(&cold), "hot and cold");
    }
}

#[test]
fn a_late_segment_reads_with_the_first_through_its_own_ids() {
    let (hot, cold, mut r, mut st) = hot_and_cold("cold-late", 7);
    for root in [&hot, &cold] {
        let mut days = Days::new(root.clone(), HashKey::new(KEY));
        let seg = days.segment(day()).unwrap();
        assert_eq!(seg.number, 2, "after the cold segment");
        // A series the first segment has not, so the late ids differ.
        let k = key("requests", kind("requests"), "", &[("route", "late")]);
        minute(seg, &k, AT + HOUR + 5 * MINUTE, &counter(1000.0));
        fill(seg, 99, &[1, 3]);
        days.end(day()).unwrap();
    }
    assert_eq!(answers(&hot), answers(&cold), "a cold first and a hot late");
    r.turn_cold(&mut st, &cold, day(), NOW_NS).unwrap();
    assert!(is_cold(&cold, 1) && is_cold(&cold, 2));
    assert_eq!(answers(&hot), answers(&cold), "both cold");
}

#[test]
fn the_turn_builds_an_unmarked_hour_before_writing_hours() {
    let root = root("cold-unmarked");
    let mut st = state(&root);
    let k = key("requests", kind("requests"), "", &[]);
    let mut seg = segment(&root, AT, 1);
    for m in 0..3 {
        minute(&mut seg, &k, AT + HOUR + m * MINUTE, &counter(2.0));
    }
    done(seg);
    assert!(!store::ended_file(&root, day(), 1).exists());
    let mut r = retention(&root);
    r.turn_cold(&mut st, &root, day(), NOW_NS).unwrap();
    assert!(is_cold(&root, 1));
    let path = layout::file(Kind::MetricHours, &layout::segment_dir(&root, day(), 1), 1);
    let mut file = MetricFile::open(&path).unwrap();
    assert!(file.is(Part::Hours));
    let rows: usize = (0..file.footer.blocks.len())
        .map(|i| file.block(i).unwrap().len())
        .sum();
    assert_eq!(rows, 1, "the hour row");
    let q = fixture::query("requests", Agg::Sum, AT, AT + DAY, Every::Every(HOUR));
    let s = metric_stats(&root, &q, NOW, &ample()).unwrap();
    assert_eq!(fixture::series0(&s), vec![(AT + HOUR, 6.0)]);
}

#[test]
fn a_segment_with_an_unbuilt_hour_does_not_convert() {
    let root = root("cold-unbuilt");
    let k = key("requests", kind("requests"), "", &[]);
    let mut seg = segment(&root, AT, 1);
    minute(&mut seg, &k, AT + HOUR, &counter(1.0));
    done(seg);
    let [(hours, _), (minutes, _)] = roots(&root);
    let (h, m) = (
        layout::temp_dir(&hours, day(), 1),
        layout::temp_dir(&minutes, day(), 1),
    );
    for dir in [&h, &m] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let err = convert::segment(&root, day(), 1, (&h, &m), &|| false).unwrap_err();
    assert!(format!("{err:#}").contains("not its hour rows"), "{err:#}");
}

#[test]
fn conversion_writes_a_file_a_project_and_part() {
    let root = root("cold-files");
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 3, &[4]);
    done(seg);
    Days::new(root.clone(), HashKey::new(KEY))
        .end(day())
        .unwrap();
    let [(hours, _), (minutes, _)] = roots(&root);
    let (h, m) = (
        layout::temp_dir(&hours, day(), 1),
        layout::temp_dir(&minutes, day(), 1),
    );
    for dir in [&h, &m] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let files = convert::segment(&root, day(), 1, (&h, &m), &|| false).unwrap();
    let mut got: Vec<_> = files.iter().map(|f| (f.part, f.project)).collect();
    got.sort_unstable_by_key(|(part, project)| (*part as u8, *project));
    let want = vec![(Part::Hours, 1), (Part::Minutes, 0), (Part::Minutes, 1)];
    assert_eq!(got, want, "the server's marks in 0.dmm, none in .dmh");
    for f in &files {
        assert!(f.rows > 0 && f.bytes > 0, "{f:?}");
        let file = MetricFile::open(&f.path).unwrap();
        file.belongs(day(), f.project).unwrap();
        assert_eq!(file.footer.rows, f.rows);
    }
    let stopped = convert::segment(&root, day(), 1, (&h, &m), &|| true);
    assert!(stopped.is_err(), "a stop ends the work");
}

/// A crash at `step` of the switch, then the recovery of a new start.
fn crash_at(step: Step) {
    let root = root(&format!("cold-crash-{step:?}"));
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 11, &[1, 2, 7, 23]);
    done(seg);
    built(&root);
    let before = answers(&root);
    let mut r = retention(&root);
    r.cold.crash = Some(step);
    let mut st = state(&root);
    r.turn_cold(&mut st, &root, day(), NOW_NS).unwrap();
    let mut again = retention(&root);
    let mut st = state(&root);
    again.turn_cold(&mut st, &root, day(), NOW_NS).unwrap();
    assert!(is_cold(&root, 1), "{step:?}");
    assert!(!root.join(day().to_string()).exists(), "{step:?}");
    same(&answers(&root), &before, &format!("{step:?}"));
}

#[test]
fn a_crash_in_the_switch_leaves_the_day_whole() {
    crash_at(Step::Renamed);
    crash_at(Step::Trashed);
}

#[test]
fn a_crash_after_writing_leaves_the_day_hot() {
    let root = root("cold-crash-written");
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 5, &[2]);
    done(seg);
    let mut r = retention(&root);
    r.cold.crash = Some(Step::Written);
    let mut st = state(&root);
    r.turn_cold(&mut st, &root, day(), NOW_NS).unwrap();
    let before = answers(&root);
    assert!(layout::temp_dir(&root, day(), 1).is_dir(), "the temp stays");
    let mut again = retention(&root);
    again.recover_cold(&root).unwrap();
    assert!(!layout::temp_dir(&root, day(), 1).exists());
    assert!(!layout::temp_dir(&minutes_root(&root), day(), 1).exists());
    assert!(store::segment_dir(&root, day(), 1).is_dir(), "still hot");
    assert_eq!(answers(&root), before);
}

#[test]
fn a_minute_segment_without_its_hours_goes_at_recovery() {
    let root = root("cold-crash-minutes");
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 8, &[2]);
    done(seg);
    Days::new(root.clone(), HashKey::new(KEY))
        .end(day())
        .unwrap();
    let before = answers(&root);
    let minutes = minutes_root(&root);
    std::fs::create_dir_all(layout::segment_dir(&minutes, day(), 1)).unwrap();
    retention(&root).recover_cold(&root).unwrap();
    assert!(!layout::segment_dir(&minutes, day(), 1).exists());
    assert!(store::segment_dir(&root, day(), 1).is_dir());
    assert_eq!(answers(&root), before);
}

#[test]
fn a_day_within_the_hot_days_stays_hot() {
    let root = root("cold-young");
    let at = NOW - 3 * HOUR;
    let mut seg = segment(&root, at, 1);
    minute(
        &mut seg,
        &key("requests", kind("requests"), "", &[]),
        at,
        &counter(1.0),
    );
    done(seg);
    let mut r = retention(&root).with_hot_days(Some(1));
    let mut st = state(&root);
    r.cold_tick(&mut st, &root, NOW_NS).unwrap();
    assert!(r.cold.job.is_none(), "nothing to turn");
    assert!(store::segment_dir(&root, fixture::day(at), 1).is_dir());
    let mut none = retention(&root).with_hot_days(None);
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 1, &[1]);
    done(seg);
    none.cold_tick(&mut st, &root, NOW_NS).unwrap();
    assert!(none.cold.job.is_none(), "no cold tier without hot days");
}

/// A root with one closed day to turn and its tick started, the
/// conversion held once written.
fn paused(name: &str) -> (PathBuf, Retention, std::sync::mpsc::Sender<()>) {
    let root = root(name);
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 21, &[1, 5]);
    done(seg);
    let mut r = retention(&root);
    let (there, go) = r.cold.pause_next();
    let mut st = state(&root);
    r.cold_tick(&mut st, &root, NOW_NS).unwrap();
    there.recv().unwrap();
    assert!(r.cold.busy(day()));
    (root, r, go)
}

#[test]
fn retention_leaves_a_day_while_it_turns_cold() {
    let (root, mut r, go) = paused("cold-busy");
    let before = answers(&root);
    let clean = r.pass(&root, NOW_NS, std::time::Duration::from_secs(60));
    assert!(!clean.unwrap(), "the busy day is left for the next pass");
    go.send(()).unwrap();
    r.end_job(&root, NOW_NS).unwrap();
    assert!(is_cold(&root, 1));
    assert_eq!(answers(&root), before);
}

#[test]
fn a_stop_leaves_the_day_hot() {
    let (root, mut r, go) = paused("cold-stop");
    let before = answers(&root);
    go.send(()).unwrap();
    r.stop_cold(&root);
    assert!(store::segment_dir(&root, day(), 1).is_dir());
    assert!(!layout::temp_dir(&root, day(), 1).exists(), "rolled back");
    assert!(!layout::segment_dir(&root, day(), 1).exists());
    assert_eq!(answers(&root), before);
}

#[test]
fn a_day_without_segments_does_not_hold_up_the_days_after_it() {
    let root = root("cold-empty-day");
    let empty = fixture::day(AT - DAY);
    std::fs::create_dir_all(root.join(empty.to_string())).unwrap();
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 5, &[1]);
    done(seg);
    let mut r = retention(&root);
    let mut st = state(&root);
    r.cold_tick(&mut st, &root, NOW_NS).unwrap();
    assert!(r.cold.busy(day()), "the day after the empty one turns");
    r.end_job(&root, NOW_NS).unwrap();
    assert!(is_cold(&root, 1));
}
