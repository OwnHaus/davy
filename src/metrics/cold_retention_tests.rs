//! Retention of cold metric days: minute files at [`MINUTE_DAYS`], hour
//! files at the retention, a project's files at its own, and the objects
//! of a store with them.
//!
//! [`MINUTE_DAYS`]: crate::metrics::read::MINUTE_DAYS

use super::super::{
    Retention, lock_dir,
    turn::{
        roots,
        tests::{AT, NOW_NS, answers, built, day, fill, is_cold, root, same, state},
    },
};
use crate::{
    cold_store::fake::Fake,
    logs::store::{
        cold::{
            Kind, layout,
            remote::{self, Remote},
            upload::Link,
            upload::Uploader,
        },
        log_days::{Flush, Mark},
    },
    metrics::{
        HashKey, cold,
        read::{DAY, HOUR, MINUTE},
        stats::{
            Agg, Step,
            fixture::{self, KEY, NOW, ample, counter, done, key, segment},
            metric_stats,
        },
        store::Doc,
    },
    retention::MetricLock,
};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

const BUDGET: Duration = Duration::from_secs(60);
const DAY_NS: i64 = DAY * 1_000_000_000;

type Settings = Arc<Mutex<HashMap<u64, u32>>>;

/// A retention of `days` over `root`, whose projects' own settings the
/// test changes through what it returns.
fn retention(root: &Path, days: u32) -> (Retention, Settings) {
    let settings = Settings::default();
    let read = Arc::clone(&settings);
    let lock = MetricLock::default().with_dir(&lock_dir(root));
    let r =
        Retention::new(days, move || Ok(read.lock().unwrap().clone()), lock).with_hot_days(Some(1));
    (r, settings)
}

/// Writes minute rows of projects 1 and 2 into the day, the server's
/// marks and a refusal mark of project 2, and turns it cold.
fn cold_day(name: &str, days: u32) -> (std::path::PathBuf, Retention, Settings) {
    let root = root(name);
    requests(&root, AT);
    let (mut r, settings) = retention(&root, days);
    r.turn_cold(&mut state(&root), &root, day(), NOW_NS)
        .unwrap();
    assert!(is_cold(&root, 1));
    (root, r, settings)
}

/// Writes five minutes of `requests` of projects 1 and 2 into segment 1
/// of the day of `start`, an hour after it, with the server's marks and a
/// refusal mark of project 2.
fn requests(root: &Path, start: i64) {
    requests_in(root, start, 1);
}

/// [`requests`] into hot segment `number`.
fn requests_in(root: &Path, start: i64, number: u32) {
    let hash = HashKey::new(KEY);
    let mut seg = segment(root, start, number);
    for project in [1, 2] {
        let k = key("requests", crate::metrics::Kind::Counter, "", &[]);
        let id = seg
            .series_id(k.id(project, &hash), project, &k, false)
            .unwrap();
        for m in 0..5 {
            let at = start + HOUR + m * MINUTE;
            seg.add_row(Doc::Minute, at, id, 0, &counter(1.0)).unwrap();
        }
    }
    for m in 0..5 {
        seg.add_mark(0, start + HOUR + m * MINUTE, None).unwrap();
    }
    seg.add_mark(2, start + HOUR, Some(4)).unwrap();
    done(seg);
}

/// The files of segment 1 of the day in the cold root of `kind`.
fn files(root: &Path, kind: Kind) -> Vec<String> {
    let [hours, minutes] = roots(root);
    let dir = if kind == Kind::MetricHours {
        hours
    } else {
        minutes
    }
    .0;
    let seg = layout::segment_dir(&dir, day(), 1);
    let Ok(read) = std::fs::read_dir(&seg) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The hourly sums of `project`, read at `now`, unix seconds.
fn hourly(root: &Path, project: i64, now: i64) -> Vec<(i64, f64)> {
    let mut q = fixture::query("requests", Agg::Sum, AT, AT + DAY, Step::Every(HOUR));
    q.project = project;
    fixture::series0(&metric_stats(root, &q, now, &ample()).unwrap())
}

fn marks(flush: Option<Flush>) -> Vec<Mark> {
    flush
        .map(|f| f.segments.into_iter().flat_map(|s| s.marks).collect())
        .unwrap_or_default()
}

#[test]
fn minute_files_go_at_minute_days_and_hour_files_at_the_retention() {
    let (root, mut r, _) = cold_day("cold-retention-days", 40);
    let hours = hourly(&root, 1, NOW);
    assert_eq!(hours, vec![(AT + HOUR, 5.0)]);
    assert!(r.pass(&root, NOW_NS + 24 * DAY_NS, BUDGET).unwrap());
    assert_eq!(
        files(&root, Kind::MetricMinutes),
        ["0.dmm", "1.dmm", "2.dmm"]
    );
    assert!(r.pass(&root, NOW_NS + 26 * DAY_NS, BUDGET).unwrap());
    let minutes = cold::minutes_root(&root);
    assert!(!layout::day_dir(&minutes, day()).exists(), "31 days old");
    assert_eq!(files(&root, Kind::MetricHours), ["1.dmh", "2.dmh"]);
    assert_eq!(hourly(&root, 1, NOW), hours, "the hours stay");
    assert!(r.pass(&root, NOW_NS + 34 * DAY_NS, BUDGET).unwrap());
    assert_eq!(files(&root, Kind::MetricHours), ["1.dmh", "2.dmh"]);
    assert!(r.pass(&root, NOW_NS + 36 * DAY_NS, BUDGET).unwrap());
    assert!(!layout::day_dir(&root, day()).exists(), "41 days old");
    assert!(cold::read::days(&root).unwrap().is_empty());
    assert_eq!(hourly(&root, 1, NOW), Vec::new());
    let got = marks(r.marks().take_up_to(100));
    assert!(got.contains(&Mark::AllBut(day(), vec![])), "{got:?}");
    let minute_marks = got.iter().filter(|m| matches!(m, Mark::Only(..)));
    assert_eq!(minute_marks.count(), 0, "minutes are no one's retention");
}

#[test]
fn a_project_of_a_shorter_retention_loses_only_its_files() {
    let (root, mut r, settings) = cold_day("cold-retention-project", 400);
    let one = hourly(&root, 1, NOW);
    settings.lock().unwrap().insert(2, 10);
    assert!(r.pass(&root, NOW_NS + 6 * DAY_NS, BUDGET).unwrap());
    assert_eq!(files(&root, Kind::MetricHours), ["1.dmh"]);
    assert_eq!(files(&root, Kind::MetricMinutes), ["0.dmm", "1.dmm"]);
    assert_eq!(hourly(&root, 1, NOW), one);
    assert_eq!(hourly(&root, 2, NOW), Vec::new());
    let got = marks(r.marks().take_up_to(100));
    assert!(got.contains(&Mark::Only(day(), vec![2])), "{got:?}");
    assert!(r.pass(&root, NOW_NS + 6 * DAY_NS, BUDGET).unwrap());
    let again = marks(r.marks().take_up_to(100));
    assert!(
        !again.iter().any(|m| matches!(m, Mark::Only(..))),
        "{again:?}"
    );
}

#[test]
fn a_project_past_its_retention_in_every_file_takes_the_day() {
    let (root, mut r, settings) = cold_day("cold-retention-every", 400);
    settings.lock().unwrap().extend([(1, 10), (2, 10)]);
    assert!(r.pass(&root, NOW_NS + 6 * DAY_NS, BUDGET).unwrap());
    // The server's minute marks are no project's and stay with the
    // minutes of a day any project keeps; here none keeps it.
    assert!(!layout::day_dir(&root, day()).exists());
    assert!(!layout::day_dir(&cold::minutes_root(&root), day()).exists());
}

/// The cold roots' stores on `fake`, registered, and their uploaders with
/// no thread.
fn stores(fake: &Fake, root: &Path, r: &mut Retention) -> Vec<Uploader> {
    let mut ups = Vec::new();
    for (i, (dir, kind)) in roots(root).into_iter().enumerate() {
        let remote: Arc<Remote> = remote::fake_of(fake, "davy", kind);
        remote::register(&dir, Arc::clone(&remote));
        r.cold.remotes[i] = Some(Arc::clone(&remote));
        let (link, up) = Link::inline(&dir, remote, r.lock.clone()).unwrap();
        r.cold.uploads.push((kind, link));
        ups.push(up);
    }
    ups
}

/// Whether the object `key` is a record, not a cold file.
fn is_json(key: &str) -> bool {
    Path::new(key)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
}

fn keys(fake: &Fake) -> Vec<String> {
    let mut keys: Vec<String> = fake.objects().into_iter().map(|(k, _)| k).collect();
    keys.sort();
    keys
}

#[test]
fn a_cold_day_goes_to_the_store_and_reads_the_same_from_its_stubs() {
    let root = root("cold-retention-upload");
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 17, &[1, 2, 9]);
    done(seg);
    built(&root);
    let before = answers(&root);
    let (mut r, settings) = retention(&root, 400);
    r.turn_cold(&mut state(&root), &root, day(), NOW_NS)
        .unwrap();
    let fake = Fake::start();
    let mut ups = stores(&fake, &root, &mut r);
    for up in &mut ups {
        up.pass().unwrap();
    }
    r.settle_uploads().unwrap();
    assert_eq!(files(&root, Kind::MetricHours), ["1.dmr"]);
    assert_eq!(files(&root, Kind::MetricMinutes), ["0.dmr", "1.dmr"]);
    let data: Vec<String> = keys(&fake).into_iter().filter(|k| !is_json(k)).collect();
    assert_eq!(data.len(), 3, "{data:?}");
    assert_eq!(
        data.iter()
            .filter(|k| k.contains("/metrics/hours/"))
            .count(),
        1
    );
    assert_eq!(
        data.iter()
            .filter(|k| k.contains("/metrics/minutes/"))
            .count(),
        2
    );
    same(&answers(&root), &before, "read through the stubs");
    settings.lock().unwrap().insert(1, 10);
    assert!(r.pass(&root, NOW_NS + 6 * DAY_NS, BUDGET).unwrap());
    for up in &mut ups {
        up.pass().unwrap();
    }
    let left: Vec<String> = keys(&fake).into_iter().filter(|k| !is_json(k)).collect();
    assert!(left.is_empty(), "no project's file is left: {left:?}");
    assert!(cold::read::days(&root).unwrap().is_empty());
}

#[test]
fn a_cold_read_skips_and_counts_what_its_store_does_not_give() {
    let root = root("cold-retention-down");
    let mut seg = segment(&root, AT, 1);
    fill(&mut seg, 19, &[3]);
    done(seg);
    let (mut r, _) = retention(&root, 400);
    r.turn_cold(&mut state(&root), &root, day(), NOW_NS)
        .unwrap();
    let fake = Fake::start();
    for up in &mut stores(&fake, &root, &mut r) {
        up.pass().unwrap();
    }
    r.settle_uploads().unwrap();
    let q = fixture::query("requests", Agg::Sum, AT, AT + DAY, Step::Whole);
    let up = metric_stats(&root, &q, NOW, &ample()).unwrap();
    assert_eq!((up.skipped, up.rows > 0), (0, true), "{up:?}");
    fake.faults().down = true;
    let down = metric_stats(&root, &q, NOW, &ample()).unwrap();
    assert!(down.skipped > 0, "{down:?}");
    fake.faults().down = false;
    assert_eq!(metric_stats(&root, &q, NOW, &ample()).unwrap(), up);
}

#[test]
fn a_removed_project_leaves_no_metric_day() {
    let (root, mut r, settings) = cold_day("cold-retention-removed", 400);
    let hot = AT + DAY;
    requests(&root, hot);
    // A removed project's retention is none.
    settings.lock().unwrap().insert(2, 0);
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    assert_eq!(files(&root, Kind::MetricHours), ["1.dmh"]);
    assert_eq!(files(&root, Kind::MetricMinutes), ["0.dmm", "1.dmm"]);
    for project in [1, 2] {
        let mut q = fixture::query("requests", Agg::Sum, AT, hot + DAY, Step::Whole);
        q.project = project;
        let got = fixture::total(&metric_stats(&root, &q, NOW, &ample()).unwrap());
        let want = (project == 1).then_some(10.0);
        assert_eq!(got, want, "project {project}, a cold day and a hot one");
    }
    let got = marks(r.marks().take_up_to(100));
    let hot_day = crate::time::day_of(hot * 1_000_000_000);
    for d in [day(), hot_day] {
        assert!(got.contains(&Mark::Only(d, vec![2])), "{d}: {got:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_day_is_marked_cut_only_once_hot_and_cold_are_cut() {
    use std::os::unix::fs::PermissionsExt as _;
    let (root, mut r, settings) = cold_day("cold-retention-both", 400);
    // A late hot segment of the same day, beside its cold one.
    requests_in(&root, AT, 2);
    settings.lock().unwrap().insert(2, 0);
    let seg = layout::segment_dir(&root, day(), 1);
    let mode = |m| std::fs::set_permissions(&seg, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    let failed = r.pass(&root, NOW_NS, BUDGET);
    mode(0o755);
    assert!(!failed.unwrap(), "the cold cut failed");
    let got = marks(r.marks().take_up_to(100));
    assert!(
        !got.contains(&Mark::Only(day(), vec![2])),
        "the hot cut alone marks nothing: {got:?}"
    );
    assert!(r.pass(&root, NOW_NS, BUDGET).unwrap());
    let got = marks(r.marks().take_up_to(100));
    assert!(got.contains(&Mark::Only(day(), vec![2])), "{got:?}");
}
