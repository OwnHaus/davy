use super::{
    super::{
        layout,
        marker::Lease,
        probe, remote,
        turn::{
            Step,
            tests::{read, ten_days_back, ten_days_back_in},
        },
    },
    Backoff, Link,
    send::{file_sha256, renew_during},
};
use crate::logs::store::cold::Kind;
use crate::{
    cold_store::{
        client::Cancel,
        fake::{Conditions, Denied, Fake},
    },
    logs::store::{State, no_overrides},
    retention::Lock,
    time::now_ns,
};
use jiff::civil::Date;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};

pub(super) const MARKER: &str = "bucket/davy/logs/davy-store.json";

/// A store on `fake` for the log root `dir`, known to searches and to
/// `state`, and an uploader to run passes of by hand.
pub(super) fn with_store(fake: &Fake, dir: &Path, state: &mut State) -> super::Uploader {
    let r = remote::fake(fake);
    remote::register(dir, Arc::clone(&r));
    state.cold.remote = Some(Arc::clone(&r));
    let (link, uploader) = Link::inline(dir, r, state.overrides.lock.clone()).unwrap();
    state.cold.upload = Some(link);
    uploader
}

/// The local files and the stubs of each segment of `day`.
pub(super) fn on_disk(dir: &Path, day: Date) -> (usize, usize) {
    let (mut local, mut stubs) = (0, 0);
    for seq in layout::segments(dir, day).unwrap() {
        let seg = layout::segment_dir(dir, day, seq);
        local += layout::local_files(Kind::Logs, &seg).unwrap().len();
        stubs += layout::stubs(Kind::Logs, &seg).unwrap().len();
        assert_eq!(layout::stub_temps(Kind::Logs, &seg).unwrap().len(), 0);
    }
    (local, stubs)
}

/// The segment objects the fake holds, the marker aside.
pub(super) fn objects(fake: &Fake) -> Vec<String> {
    let mut keys: Vec<String> = fake
        .objects()
        .into_iter()
        .map(|(k, _)| k)
        .filter(|k| Path::new(k).extension().is_some_and(|e| e == "dlc"))
        .collect();
    keys.sort();
    keys
}

#[test]
fn a_cold_day_moves_to_the_store_reads_the_same_and_goes_with_retention() {
    let (dir, mut state, day) = ten_days_back("cold-upload");
    state.turn_cold(day).unwrap();
    let before = read(&dir);
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    let later = SystemTime::now() + Duration::from_hours(30);
    let waiting = probe::waiting(&dir, Kind::Logs, later).unwrap();
    assert_eq!(waiting.files, 2);
    assert!(
        waiting.oldest > Some(Duration::from_hours(29)),
        "{waiting:?}"
    );
    up.pass().unwrap();
    assert_eq!(on_disk(&dir, day), (2, 0), "local until the writer settles");
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (0, 2));
    let waiting = probe::waiting(&dir, Kind::Logs, SystemTime::now()).unwrap();
    assert_eq!(
        (waiting.files, waiting.oldest, waiting.deletes),
        (0, None, 0)
    );
    let r = state.cold.remote.clone().unwrap();
    assert!(matches!(
        probe::probe(&dir, &r).unwrap(),
        probe::Holder::Here(Some(_))
    ));
    assert_eq!(
        fake.objects().len(),
        3,
        "two files and the marker, no probe"
    );
    assert_eq!(
        objects(&fake),
        [
            format!("bucket/davy/logs/5eed5eed5eed5eed/{day}/1/1.dlc"),
            format!("bucket/davy/logs/5eed5eed5eed5eed/{day}/1/2.dlc"),
        ]
    );
    assert_eq!(read(&dir), before, "the same logs, counts and patterns");
    let ranges = fake.counts().ranges;
    let checked = super::super::verify::verify(&dir).unwrap();
    assert_eq!(
        (checked.files, checked.remote, checked.bad_count),
        (2, 2, 0)
    );
    assert!(checked.remote_bytes > 0);
    assert_eq!(fake.counts().ranges, ranges, "doctor reads the stubs only");
    let puts = fake.counts().puts;
    up.pass().unwrap();
    assert_eq!(fake.counts().puts, puts, "nothing is sent twice");

    // Five days of retention: the day goes, and its objects after it.
    let mut short = State::new(dir.clone(), 5, no_overrides());
    short.cold.remote = state.cold.remote.clone();
    short.cold_retention(now_ns()).unwrap();
    assert_eq!(layout::tombstones(&dir).unwrap().len(), 2);
    let waiting = probe::waiting(&dir, Kind::Logs, SystemTime::now()).unwrap();
    assert_eq!(waiting.deletes, 2);
    assert_eq!(objects(&fake).len(), 2, "deleted by the uploader only");
    up.pass().unwrap();
    assert_eq!(objects(&fake).len(), 0);
    assert_eq!(layout::tombstones(&dir).unwrap().len(), 0);
    assert_eq!(read(&dir).0.len(), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_crash_after_any_upload_step_loses_and_doubles_nothing() {
    for step in [Some(Step::Uploaded), Some(Step::Stubbed), None] {
        let (dir, mut state, day) = ten_days_back("cold-upload-crash");
        state.turn_cold(day).unwrap();
        let before = read(&dir);
        let fake = Fake::start();
        let mut up = with_store(&fake, &dir, &mut state);
        state.cold.crash = step;
        up.pass().unwrap();
        state.settle_uploads().unwrap();
        if step == Some(Step::Stubbed) {
            assert_eq!(on_disk(&dir, day), (2, 2), "both, as a crash leaves them");
        }
        drop((state, up));

        // A crash lets the marker go stale, not free: the restart waits
        // until it has not been renewed for 15 minutes.
        fake.backdate(MARKER, Duration::from_mins(16));
        let mut state = State::new(dir.clone(), 30, no_overrides());
        let mut up = with_store(&fake, &dir, &mut state);
        state.recover_cold().unwrap();
        up.pass().unwrap();
        state.settle_uploads().unwrap();
        assert_eq!(on_disk(&dir, day), (0, 2), "{step:?}");
        assert_eq!(objects(&fake).len(), 2, "{step:?}");
        assert_eq!(read(&dir), before, "{step:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_file_the_writer_could_not_settle_is_sent_again() {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, mut state, day) = ten_days_back("cold-upload-unsettled");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    // A segment the writer cannot write its stubs into fails the settle.
    let seg = layout::segment_dir(&dir, day, 1);
    let mode = |m| std::fs::set_permissions(&seg, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    state.settle_uploads().unwrap();
    mode(0o700);
    assert_eq!(on_disk(&dir, day), (2, 0));
    let puts = fake.counts().puts;
    up.pass().unwrap();
    assert_eq!(fake.counts().puts, puts + 2, "both are sent again");
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (0, 2));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_cut_file_whose_upload_was_on_the_way_is_deleted_after_it() {
    let (dir, mut state, day) = ten_days_back("cold-upload-cut");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    // Retention takes the day before the writer settles the uploads.
    let mut short = State::new(dir.clone(), 5, no_overrides());
    short.cold.remote = state.cold.remote.clone();
    short.cold_retention(now_ns()).unwrap();
    state.settle_uploads().unwrap();
    assert!(layout::days(&dir).unwrap().is_empty() || on_disk(&dir, day) == (0, 0));
    up.pass().unwrap();
    assert_eq!(objects(&fake).len(), 0);

    // A tombstone whose file is back, from a cut a crash stopped, goes
    // without a delete.
    let (dir2, mut state, day) = ten_days_back("cold-upload-back");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir2, &mut state);
    state.tombstones(day, 1, &[1]).unwrap();
    // The check of conditional PUTs deletes its probe before the pass.
    up.lease.hold(state.cold.remote.as_ref().unwrap()).unwrap();
    let deletes = fake.counts().deletes;
    up.pass().unwrap();
    assert_eq!(fake.counts().deletes, deletes);
    assert_eq!(layout::tombstones(&dir2).unwrap().len(), 0);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(dir2).unwrap();
}

/// What retention does to `project` 1 of segment 1 of `day`: its
/// tombstone, then its stub removed.
fn cut(root: &Path, day: Date) {
    let tombstone = layout::deletes_dir(root).join(layout::tombstone(day, 1, 1));
    std::fs::write(tombstone, b"").unwrap();
    std::fs::remove_file(layout::stub(
        Kind::Logs,
        &layout::segment_dir(root, day, 1),
        1,
    ))
    .unwrap();
}

#[test]
fn a_file_cut_while_its_tombstone_is_checked_keeps_the_tombstone() {
    let (dir, mut state, day) = ten_days_back("cold-upload-window");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    state.settle_uploads().unwrap();
    assert_eq!(objects(&fake).len(), 2);
    // A tombstone whose stub is back, from a cut a crash stopped. Retention
    // cuts the stub again while the uploader looks at the tombstone: at
    // once when the uploader leaves it the lock, else once it is let go.
    state.tombstones(day, 1, &[1]).unwrap();
    let stub = layout::stub(Kind::Logs, &layout::segment_dir(&dir, day, 1), 1);
    assert!(stub.exists());
    let deferred = Arc::new(AtomicBool::new(false));
    let (root, later) = (dir.clone(), Arc::clone(&deferred));
    let mut once = true;
    up.window = Some(Box::new(move |lock: &Lock| {
        if std::mem::take(&mut once) {
            if lock.is_held() {
                later.store(true, Ordering::SeqCst);
            } else {
                cut(&root, day);
            }
        }
    }));
    up.pass().unwrap();
    if deferred.load(Ordering::SeqCst) {
        cut(&dir, day);
    }
    up.pass().unwrap();
    assert_eq!(layout::tombstones(&dir).unwrap().len(), 0);
    assert_eq!(
        objects(&fake).len(),
        1,
        "the object of the cut file is deleted"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_file_that_cannot_be_sent_is_skipped_until_it_is_gone() {
    let (dir, mut state, day) = ten_days_back("cold-upload-skipped");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    let broken = layout::file(Kind::Logs, &layout::segment_dir(&dir, day, 1), 1);
    std::fs::write(&broken, b"not a cold file").unwrap();
    up.pass().unwrap();
    state.settle_uploads().unwrap();
    assert_eq!(objects(&fake).len(), 1, "the other file went on");
    assert_eq!(up.skipped.len(), 1);
    std::fs::remove_file(&broken).unwrap();
    up.pass().unwrap();
    assert_eq!(up.skipped.len(), 0, "forgotten once it is gone");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_delete_the_store_refuses_holds_back_no_upload() {
    let (dir, mut state, day) = ten_days_back("cold-upload-undeleted");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    // A tombstone of a file of another day that is gone, uploaded before.
    let gone = day.yesterday().unwrap();
    let key = state.cold.remote.as_ref().unwrap().object(gone, 1, 1);
    fake.put(&format!("bucket/{key}"), b"cut".to_vec());
    state.tombstones(gone, 1, &[1]).unwrap();
    fake.faults().denied = Denied::Deletes;
    up.pass().unwrap();
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (0, 2), "the uploads went on");
    assert_eq!(layout::tombstones(&dir).unwrap().len(), 1, "kept");
    assert_eq!(objects(&fake).len(), 3);

    fake.faults().denied = Denied::Nothing;
    up.pass().unwrap();
    assert_eq!(layout::tombstones(&dir).unwrap().len(), 0);
    assert_eq!(objects(&fake).len(), 2, "deleted on a later pass");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_prefix_of_another_davy_or_a_live_holder_is_left_alone() {
    let (dir, mut state, day) = ten_days_back("cold-upload-marker");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    let marker = MARKER;
    let theirs = |store_id: &str| {
        let holder = r#""holder":"0000000000000000","write":"0000000000000000""#;
        format!(r#"{{"format":1,"store_id":"{store_id}",{holder}}}"#)
    };
    fake.put(marker, theirs("0123456789abcdef").into_bytes());
    let e = up.pass().unwrap_err();
    assert!(format!("{e:#}").contains("another Davy"), "{e:#}");
    fake.put(marker, theirs("5eed5eed5eed5eed").into_bytes());
    let e = up.pass().unwrap_err();
    assert!(format!("{e:#}").contains("another server holds"), "{e:#}");
    assert!(objects(&fake).is_empty(), "nothing written");

    // Unrenewed for 15 minutes by the store's clock, it is taken over.
    fake.backdate(marker, Duration::from_mins(16));
    up.pass().unwrap();
    let held = String::from_utf8(fake.object(marker).unwrap()).unwrap();
    assert!(!held.contains("0000000000000000"), "{held}");
    assert_eq!(objects(&fake).len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_idle_holder_renews_its_lease_on_every_pass() {
    let (dir, mut state, _day) = ten_days_back("cold-upload-idle");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    assert!(fake.object(MARKER).is_some(), "held with no work");
    // Unwritten for 16 minutes, then a pass with nothing to send renews it.
    fake.backdate(MARKER, Duration::from_mins(16));
    up.lease.always_due();
    up.pass().unwrap();
    let remote = state.cold.remote.clone().unwrap();
    let mut other = Lease::new(&dir.join("other")).unwrap();
    let e = other.hold(&remote).unwrap_err();
    assert!(format!("{e:#}").contains("another server holds"), "{e:#}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_marker_written_without_an_etag_is_renewed_with_the_etag_of_its_read() {
    let (dir, mut state, _day) = ten_days_back("cold-upload-etagless");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    // The marker's first write comes with no ETag, its read back with one.
    up.lease.skip_conditions();
    fake.faults().etagless = 1;
    up.pass().unwrap();
    assert!(fake.object(MARKER).is_some());
    let before = fake.counts();
    up.lease.always_due();
    up.pass().unwrap();
    let after = fake.counts();
    // Written with the ETag of the read and read back: no empty If-Match.
    assert_eq!((after.gets - before.gets, after.puts - before.puts), (1, 1));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_holder_whose_marker_was_taken_writes_nothing() {
    let (dir, mut state, day) = ten_days_back("cold-upload-taken");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    // Stalled past 15 minutes, its marker taken over by another server.
    fake.backdate(MARKER, Duration::from_mins(16));
    let remote = state.cold.remote.clone().unwrap();
    Lease::new(&dir.join("other"))
        .unwrap()
        .hold(&remote)
        .unwrap();
    state.turn_cold(day).unwrap();
    up.lease.always_due();
    assert!(up.pass().is_err());
    state.settle_uploads().unwrap();
    assert!(objects(&fake).is_empty(), "nothing written");
    assert_eq!(on_disk(&dir, day), (2, 0));
    std::fs::remove_dir_all(dir).unwrap();
}

/// How far ahead of the real one the wall clock of [`ahead`] is, in
/// seconds. Only one test reads it.
static AHEAD: AtomicI64 = AtomicI64::new(0);

fn ahead() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(AHEAD.load(Ordering::SeqCst))
}

#[test]
fn a_renewal_that_fails_during_an_upload_is_tried_again_until_it_is_late() {
    let (dir, _state, _day) = ten_days_back("cold-upload-renew-again");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut lease = Lease::new(&dir).unwrap();
    lease.set_clock(ahead);
    lease.hold(&remote).unwrap();
    lease.always_due();
    let cancel = Cancel::new();
    // A store that fails a renewal: tried again at the next look.
    fake.faults().fail_next = 1;
    assert!(renew_during(&mut lease, &remote, &cancel).is_none());
    assert!(!cancel.cancelled());
    assert!(renew_during(&mut lease, &remote, &cancel).is_none());
    // Failing for 10 minutes, past which another server may take the
    // marker over before the upload ends: cancelled.
    AHEAD.store(10 * 60, Ordering::SeqCst);
    fake.faults().fail_next = 1;
    let e = renew_during(&mut lease, &remote, &cancel).expect("cancelled");
    assert!(cancel.cancelled());
    assert!(format!("{e:#}").contains("503"), "{e:#}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_marker_taken_during_an_upload_cancels_it_and_leaves_the_file() {
    let (dir, mut state, day) = ten_days_back("cold-upload-cancel");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    state.turn_cold(day).unwrap();
    let (hung, hangs) = mpsc::sync_channel(4);
    fake.faults().hang_uploads = Some(hung);
    up.lease.always_due();
    let ended = std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel();
        let up = &mut up;
        s.spawn(move || {
            let _gone = tx.send(up.pass());
        });
        hangs.recv().unwrap();
        // Another server writes the marker while the upload hangs, as one
        // that took it over and renews it.
        let theirs = r#"{"format":1,"store_id":"5eed5eed5eed5eed","holder":"0123456789abcdef","write":"ab"}"#;
        fake.put(MARKER, theirs.as_bytes().to_vec());
        // Well before the 10 s the PUT itself may take.
        let ended = rx.recv_timeout(Duration::from_secs(5));
        fake.faults().hang_uploads = None;
        ended
    });
    let e = ended.expect("the upload was cancelled, not waited for");
    let e = e.unwrap_err();
    assert!(
        format!("{e:#}").contains("refused this server's renewal"),
        "{e:#}"
    );
    state.settle_uploads().unwrap();
    assert!(objects(&fake).is_empty(), "nothing written");
    assert_eq!(on_disk(&dir, day), (2, 0), "the files stay local");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_object_written_over_after_its_upload_is_not_settled() {
    let (dir, mut state, day) = ten_days_back("cold-upload-etag");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    fake.faults().other_etags = 1;
    let e = up.pass().unwrap_err();
    assert!(
        format!("{e:#}").contains("another write came after it"),
        "{e:#}"
    );
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (2, 0), "the files stay local");
    // The next pass sends it again and settles it.
    let sent = fake.counts().checksums;
    up.pass().unwrap();
    assert_eq!(fake.counts().checksums - sent, 2, "sent again");
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (0, 2));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_holder_whose_renewal_the_store_lost_finds_out_by_reading_it_back() {
    let (dir, mut state, day) = ten_days_back("cold-upload-read-back");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    // Taken over by another server, then a store that answers 200 to the
    // renewal whose If-Match fails, and writes nothing.
    fake.backdate(MARKER, Duration::from_mins(16));
    let remote = state.cold.remote.clone().unwrap();
    Lease::new(&dir.join("other"))
        .unwrap()
        .hold(&remote)
        .unwrap();
    let theirs = fake.object(MARKER).unwrap();
    fake.faults().conditions = Conditions::Silent;
    state.turn_cold(day).unwrap();
    up.lease.always_due();
    let e = up.pass().unwrap_err();
    assert!(
        format!("{e:#}").contains("another server wrote the marker over this one's write"),
        "{e:#}"
    );
    state.settle_uploads().unwrap();
    assert!(objects(&fake).is_empty(), "nothing written");
    assert_eq!(fake.object(MARKER).unwrap(), theirs);
    assert_eq!(on_disk(&dir, day), (2, 0));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_store_that_ignores_conditions_gets_nothing_written() {
    let (dir, mut state, day) = ten_days_back("cold-upload-conditions");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    fake.faults().conditions = Conditions::Ignored;
    let e = up.pass().unwrap_err();
    assert!(
        format!("{e:#}").contains("s3://bucket/davy/logs wrote a PUT with If-None-Match: *"),
        "{e:#}"
    );
    assert_eq!(fake.objects(), [], "no marker, no segment, no probe");
    // The verdict holds until a restart, even if the store seems to mend.
    fake.faults().conditions = Conditions::Honoured;
    assert!(up.pass().is_err());
    state.settle_uploads().unwrap();
    assert_eq!(fake.objects(), []);
    assert_eq!(on_disk(&dir, day), (2, 0));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_store_that_is_down_leaves_the_files_local() {
    let (dir, mut state, day) = ten_days_back("cold-upload-down");
    state.turn_cold(day).unwrap();
    let before = read(&dir);
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    fake.faults().down = true;
    assert!(up.pass().is_err());
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (2, 0));
    assert_eq!(read(&dir), before);
    fake.faults().down = false;
    up.pass().unwrap();
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (0, 2));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_backup_holds_the_stubs_and_restores_to_logs_read_from_the_store() {
    use crate::backup::{restore::restore, take::take};
    use std::os::unix::fs::OpenOptionsExt;
    let data = crate::test_support::scratch("cold-upload-backup");
    drop(crate::store::open(&data).unwrap());
    let dir = crate::logs::dir(&data);
    let (mut state, day) = ten_days_back_in(dir.clone());
    let fake = Fake::start();
    remote::settle(&dir, &fake.config("bucket", "davy/logs")).unwrap();
    let key = format!(
        "{}:{}",
        crate::cold_store::fake::KEY_ID,
        crate::cold_store::fake::SECRET
    );
    let mut f = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(data.join(crate::cold_store::KEY_FILE))
        .unwrap();
    std::io::Write::write_all(&mut f, key.as_bytes()).unwrap();
    let r = probe::store(&dir, Kind::Logs).unwrap().unwrap();
    state.cold.remote = Some(Arc::clone(&r));
    let (link, mut up) = Link::inline(&dir, r, state.overrides.lock.clone()).unwrap();
    state.cold.upload = Some(link);
    let before = read(&dir);
    state.turn_cold(day).unwrap();
    up.pass().unwrap();
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (0, 2));

    let backup = take(&data, Vec::new()).unwrap().0;
    let copy = crate::test_support::scratch("cold-upload-restored");
    restore(backup.as_slice(), &copy, false).unwrap();
    let root = crate::logs::dir(&copy);
    assert_eq!(on_disk(&root, day), (0, 2), "the stubs, no object");
    assert!(copy.join(crate::cold_store::KEY_FILE).exists());
    assert!(!layout::cold_root(&root).join(".holder").exists());
    assert_eq!(objects(&fake).len(), 2);
    probe::store(&root, Kind::Logs).unwrap().unwrap();
    assert_eq!(read(&root), before, "read from the store through the stubs");
    // The restored server waits for the old one's lease to go stale.
    let remote = probe::store(&root, Kind::Logs).unwrap().unwrap();
    let e = Lease::new(&root).unwrap().hold(&remote).unwrap_err();
    assert!(format!("{e:#}").contains("another server holds"), "{e:#}");
    state.close_all().unwrap();
    std::fs::remove_dir_all(data).unwrap();
    std::fs::remove_dir_all(copy).unwrap();
}

#[test]
fn a_cancelled_upload_stops_hashing_its_file() {
    use sha2::{Digest as _, Sha256};
    let dir = crate::test_support::scratch("cold-upload-hash");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("f.dlc");
    std::fs::write(&path, vec![7; (1 << 20) + 1]).unwrap();
    let cancel = Cancel::new();
    let sha256: [u8; 32] = Sha256::digest(std::fs::read(&path).unwrap()).into();
    assert_eq!(file_sha256(&path, &cancel).unwrap(), sha256);
    cancel.cancel();
    let e = file_sha256(&path, &cancel).unwrap_err();
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_server_another_holds_the_marker_of_waits_until_it_may_take_it_over() {
    let root = crate::test_support::scratch("cold-upload-wait");
    let fake = Fake::start();
    let r = remote::fake(&fake);
    Lease::new(&root.join("a")).unwrap().hold(&r).unwrap();
    fake.backdate(MARKER, Duration::from_mins(10));
    let mut b = Lease::new(&root.join("b")).unwrap();
    let e = b.hold(&r).unwrap_err();
    let mut backoff = Backoff::new();
    // 5 min left by the store's clock, in whole seconds, and 5 s past it.
    let wait = backoff.after(&e);
    let (least, most) = (Duration::from_secs(303), Duration::from_secs(307));
    assert!(least <= wait && wait <= most, "{wait:?}");
    assert_eq!(backoff.retry, Duration::from_mins(1), "no back off");
    // A pass a nudge started early finds the marker as it was.
    let e = b.hold(&r).unwrap_err();
    let wait = backoff.after(&e);
    assert!(least <= wait && wait <= most, "{wait:?}");
    assert_eq!(backoff.retry, Duration::from_mins(1), "no back off");
    let e = anyhow::anyhow!("the store answered 503");
    assert_eq!(backoff.after(&e), Duration::from_mins(1));
    assert_eq!(backoff.retry, Duration::from_mins(2));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_server_whose_holder_keeps_renewing_backs_off_up_to_an_hour() {
    let root = crate::test_support::scratch("cold-upload-standby");
    let fake = Fake::start();
    let r = remote::fake(&fake);
    let mut a = Lease::new(&root.join("a")).unwrap();
    a.hold(&r).unwrap();
    a.always_due();
    let mut b = Lease::new(&root.join("b")).unwrap();
    let mut backoff = Backoff::new();
    // A live holder renewed its marker just now: 15 min left, and 5 s.
    let e = b.hold(&r).unwrap_err();
    let wait = backoff.after(&e);
    let mins = |m: u64| Duration::from_mins(m);
    assert!(
        mins(14) < wait && wait <= mins(15) + Duration::from_secs(5),
        "{wait:?}"
    );
    // It renewed it again by the next try: the waits double from there,
    // so a standby server warns ever less often.
    let mut waits = Vec::new();
    for _ in 0..3 {
        a.hold(&r).unwrap();
        let e = b.hold(&r).unwrap_err();
        waits.push(backoff.after(&e));
    }
    assert!(mins(14) < waits[0] && waits[0] <= mins(16), "{waits:?}");
    assert!(mins(28) < waits[1] && waits[1] <= mins(32), "{waits:?}");
    assert_eq!(waits[2], Duration::from_hours(1), "{waits:?}");
    std::fs::remove_dir_all(root).unwrap();
}
