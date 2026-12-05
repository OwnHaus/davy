use super::super::{
    super::{Retention, State, lock_dir, read_trace, tests::TRACE},
    read::{Blocks, scan},
    turn::tests::{nth, read, ten_days_back},
};
use crate::{
    cold_store::fake::Fake,
    logs::store::{
        cold::{
            Kind, layout,
            remote::{self, Remote},
            turn::Step,
            upload::{Link, Uploader},
        },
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

const PASS: Duration = Duration::from_secs(60);

/// The trace root's store on `fake`, registered, and its uploader with no
/// thread, which a test runs passes of itself.
fn store(fake: &Fake, root: &Path, state: &mut State, lock: &TraceLock) -> Uploader {
    let remote: Arc<Remote> = remote::fake_of(fake, "davy", Kind::Spans);
    remote::register(root, Arc::clone(&remote));
    state.cold.remote = Some(Arc::clone(&remote));
    let (link, up) = Link::inline(root, remote, lock.clone()).unwrap();
    state.cold.upload = Some(link);
    up
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The keys the store holds, sorted.
fn keys(fake: &Fake) -> Vec<String> {
    let mut keys: Vec<String> = fake.objects().into_iter().map(|(k, _)| k).collect();
    keys.sort();
    keys
}

fn object(day: Date, project: u64) -> String {
    format!("bucket/davy/traces/5eed5eed5eed5eed/{day}/1/{project}.dsc")
}

/// The error spans a scan of `day` finds, by project and span id.
fn errors(root: &Path, day: Date) -> Vec<(u64, u8)> {
    let mut errors = Vec::new();
    scan(root, day, Blocks::Errors, |project, c| {
        errors.extend((0..c.len()).map(|i| (project, c.span_ids[i][0])));
    })
    .unwrap();
    errors.sort_unstable();
    errors
}

#[test]
fn a_cold_day_goes_to_the_store_and_reads_the_same_from_its_stubs() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-upload");
    let before = read(&root, day);
    state.turn_cold(day, &mut r).unwrap();
    let fake = Fake::start();
    let mut up = store(&fake, &root, &mut state, &r.lock);
    up.pass().unwrap();
    state.settle_uploads(&r.lock).unwrap();
    let seg = layout::segment_dir(&root, day, 1);
    assert_eq!(names(&seg), ["1.dsr", "2.dsr"]);
    assert_eq!(
        keys(&fake),
        [
            object(day, 1),
            object(day, 2),
            "bucket/davy/traces/davy-store.json".to_owned()
        ]
    );
    assert_eq!(read(&root, day), before);
    assert_eq!(
        errors(&root, day),
        [(1, 1), (1, 15), (1, 29), (2, 8), (2, 22)]
    );
    assert!(fake.counts().ranges > 0);
    // A store that is down fails the read rather than miss its spans.
    fake.faults().down = true;
    let e = scan(&root, day, Blocks::All, |_, _| {}).unwrap_err();
    assert_eq!(
        format!("{e:#}"),
        "the store answered 503 ServiceUnavailable"
    );
    state.close_all().unwrap();
}

#[test]
fn a_crash_between_upload_steps_loses_and_doubles_nothing() {
    for step in [Step::Uploaded, Step::Stubbed] {
        let (root, mut state, mut r, day) = ten_days_back("span-cold-upload-crash");
        let before = read(&root, day);
        state.turn_cold(day, &mut r).unwrap();
        let fake = Fake::start();
        let mut up = store(&fake, &root, &mut state, &r.lock);
        state.cold.crash = Some(step);
        up.pass().unwrap();
        state.settle_uploads(&r.lock).unwrap();
        let seg = layout::segment_dir(&root, day, 1);
        let left: &[&str] = match step {
            Step::Uploaded => &["1.dsc", "2.dsc"],
            _ => &["1.dsc", "1.dsr", "2.dsc", "2.dsr"],
        };
        assert_eq!(names(&seg), left, "{step:?}");
        assert_eq!(read(&root, day), before, "{step:?}");
        // A server that stops lets the marker go.
        up.end();
        drop((state, up));

        let mut state = State::new(root.clone());
        state.recover_cold(&r.lock).unwrap();
        let recovered: &[&str] = match step {
            Step::Uploaded => &["1.dsc", "2.dsc"],
            _ => &["1.dsr", "2.dsr"],
        };
        assert_eq!(names(&seg), recovered, "{step:?}");
        assert_eq!(read(&root, day), before, "{step:?}");
        // What stayed local is sent again.
        let mut up = store(&fake, &root, &mut state, &r.lock);
        up.pass().unwrap();
        state.settle_uploads(&r.lock).unwrap();
        assert_eq!(names(&seg), ["1.dsr", "2.dsr"], "{step:?}");
        assert_eq!(read(&root, day), before, "{step:?}");
        state.close_all().unwrap();
    }
}

type Settings = Arc<Mutex<HashMap<u64, u32>>>;

/// A retention of 30 days and the projects' own `settings`, which turns
/// days older than 3 cold.
fn retention(root: &Path, settings: &Settings) -> Retention {
    std::fs::create_dir_all(lock_dir(root)).unwrap();
    let read = Arc::clone(settings);
    let lock = TraceLock::default().with_dir(&lock_dir(root));
    Retention::new(30, move || Ok(read.lock().unwrap().clone()), lock).with_hot_days(Some(3))
}

/// Six spans of projects 1, 2 and 3 in the test trace on the day `back`
/// days ago, committed.
fn day_of_three(state: &mut State, back: i64) -> Date {
    let day = day_of(now_ns() - back * DAY_NS);
    let spans = (0..6).map(|i| {
        let mut s = nth(day, i);
        s.project_id = 1 + i64::from(i % 3);
        s.trace_id = TRACE;
        s
    });
    state.add(spans.collect()).unwrap();
    state.commit().unwrap();
    day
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

#[test]
fn a_removed_projects_spans_go_from_hot_cold_and_uploaded_days_and_the_store() {
    let root = scratch("span-cold-upload-removal");
    let settings = Settings::default();
    let mut r = retention(&root, &settings);
    let mut state = State::new(root.clone());
    let fake = Fake::start();
    let mut up = store(&fake, &root, &mut state, &r.lock);
    let uploaded = day_of_three(&mut state, 12);
    state.turn_cold(uploaded, &mut r).unwrap();
    up.pass().unwrap();
    state.settle_uploads(&r.lock).unwrap();
    let cold = day_of_three(&mut state, 10);
    state.turn_cold(cold, &mut r).unwrap();
    let hot = day_of_three(&mut state, 2);
    state.close_all().unwrap();
    let seg = |day| layout::segment_dir(&root, day, 1);
    assert_eq!(names(&seg(uploaded)), ["1.dsr", "2.dsr", "3.dsr"]);
    assert_eq!(names(&seg(cold)), ["1.dsc", "2.dsc", "3.dsc"]);
    drop(state.days.take());

    // Project 3 is being removed.
    settings.lock().unwrap().insert(3, 0);
    r.pass(&mut state, now_ns(), PASS).unwrap();
    for day in [uploaded, cold, hot] {
        assert_eq!(ids(&root, day), [vec![1, 4], vec![2, 5], vec![]], "{day}");
    }
    assert_eq!(names(&seg(uploaded)), ["1.dsr", "2.dsr"]);
    assert_eq!(names(&seg(cold)), ["1.dsc", "2.dsc"]);
    let deletes = layout::deletes_dir(&root);
    assert_eq!(
        names(&deletes),
        [
            layout::tombstone(uploaded, 1, 3),
            layout::tombstone(cold, 1, 3)
        ]
    );
    let marks: Vec<Mark> = state
        .days
        .take()
        .segments
        .into_iter()
        .flat_map(|s| s.marks)
        .collect();
    assert_eq!(
        marks,
        [
            Mark::Absent(BTreeSet::from([uploaded, cold, hot])),
            Mark::Only(uploaded, vec![3]),
            Mark::Only(cold, vec![3]),
            Mark::Only(hot, vec![3]),
            Mark::Pass(day_of(now_ns() - DAY_NS)),
        ]
    );

    // The uploader deletes the objects the tombstones name, then them,
    // and sends the cold day without project 3.
    up.pass().unwrap();
    assert_eq!(names(&deletes), Vec::<String>::new());
    assert_eq!(
        keys(&fake),
        [
            object(uploaded, 1),
            object(uploaded, 2),
            object(cold, 1),
            object(cold, 2),
            "bucket/davy/traces/davy-store.json".to_owned()
        ]
    );
    state.settle_uploads(&r.lock).unwrap();
    assert_eq!(names(&seg(cold)), ["1.dsr", "2.dsr"]);
    assert_eq!(ids(&root, cold), [vec![1, 4], vec![2, 5], vec![]]);
}

/// A writer without `--unstable-traces` touches no trace root a server
/// with the flag never turned a day cold in; in one that did it recovers,
/// and settles what its uploader sent, which runs only with a store and
/// deletes the objects of what retention cuts.
#[test]
fn a_writer_that_takes_no_spans_recovers_and_uploads_only_where_a_former_one_did() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-upload-no-ingest");
    r.ingest = false;
    let before = names(&root);
    let mut failed = Vec::new();
    let mut report = |what: &str, r: anyhow::Result<()>| {
        failed.extend(r.err().map(|e| format!("{what}: {e:#}")));
    };
    state.start_cold(&r, &mut report);
    assert_eq!(names(&root), before);

    state.turn_cold(day, &mut r).unwrap();
    let seg = layout::segment_dir(&root, day, 1);
    let half = seg.join(".1.dsr.tmp");
    std::fs::write(&half, b"half").unwrap();
    state.start_cold(&r, &mut report);
    assert!(state.cold.upload.is_none());
    assert_eq!(names(&seg), ["1.dsc", "2.dsc"]);

    // What its uploader sent, it settles.
    let fake = Fake::start();
    let mut up = store(&fake, &root, &mut state, &r.lock);
    up.pass().unwrap();
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert_eq!(names(&seg), ["1.dsr", "2.dsr"]);
    up.end();
    state.cold.upload = None;

    // With a store it starts the uploader.
    state.start_cold(&r, &mut report);
    assert!(state.cold.upload.is_some());
    state.stop_uploads();
    assert_eq!(failed, Vec::<String>::new());
    state.close_all().unwrap();
}
