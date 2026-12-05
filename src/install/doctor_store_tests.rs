use super::{
    super::{Check, Status},
    NAME, judge,
};
use crate::{
    cold_store::{
        KEY_FILE,
        fake::{Conditions, Denied, Fake, KEY_ID, SECRET},
    },
    logs::store::cold::{
        probe::{Holder, Waiting},
        remote,
    },
    test_support::scratch,
};
use std::{os::unix::fs::OpenOptionsExt, path::Path, time::Duration};

/// A data directory whose cold files are in `fake`, its key in its file.
fn with_store(name: &str, fake: &Fake) -> std::path::PathBuf {
    let data = scratch(name);
    let root = crate::logs::dir(&data);
    std::fs::create_dir_all(&root).unwrap();
    remote::settle(&root, &fake.config("bucket", "davy")).unwrap();
    key(&data);
    data
}

/// The check of the log root's store of `data`, for a server that takes
/// no spans.
fn store(data: &Path, d: &str) -> Option<Check> {
    let mut checks = super::store(data, d, false);
    assert!(checks.len() <= 1, "{checks:?}");
    checks.pop()
}

fn key(data: &Path) {
    let mut f = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(data.join(KEY_FILE))
        .unwrap();
    std::io::Write::write_all(&mut f, format!("{KEY_ID}:{SECRET}").as_bytes()).unwrap();
}

#[test]
fn a_data_directory_without_a_store_has_no_check() {
    let data = scratch("doctor-store-none");
    std::fs::create_dir_all(crate::logs::dir(&data)).unwrap();
    assert_eq!(store(&data, "D"), None);
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_server_that_takes_spans_checks_the_trace_store_too() {
    let fake = Fake::start();
    let data = with_store("doctor-store-traces", &fake);
    let traces = crate::traces::store::dir(&data);
    std::fs::create_dir_all(&traces).unwrap();
    // Without spans, or without a trace record, only the log store.
    let names = |spans| -> Vec<&str> {
        let checks = super::store(&data, "D", spans);
        checks.iter().map(|c| c.name).collect()
    };
    assert_eq!(names(true), ["cold store"]);
    remote::settle(&traces, &fake.config("bucket", "davy")).unwrap();
    assert_eq!(names(false), ["cold store"]);
    let checks = super::store(&data, "D", true);
    assert_eq!(checks.len(), 2, "{checks:?}");
    let c = &checks[1];
    assert_eq!(
        (c.name, c.status),
        ("trace cold store", Status::Ok),
        "{c:?}"
    );
    assert_eq!(
        c.detail,
        "s3://bucket/davy/traces: the key writes, reads, lists and deletes, no marker yet, 0 files wait for upload, 0 for delete"
    );
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn the_check_probes_the_store_and_fails_on_what_the_key_cannot_do() {
    let fake = Fake::start();
    let data = with_store("doctor-store", &fake);
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Ok, "{c:?}");
    assert!(c.detail.contains("s3://bucket/davy: the key writes, reads, lists and deletes, no marker yet, 0 files wait"), "{c:?}");
    let counts = fake.counts();
    // One probe for the key, three PUTs over another for the conditions.
    assert_eq!((counts.puts, counts.deletes, counts.lists), (4, 2, 1));
    assert_eq!(fake.objects(), [], "the probe is gone");

    fake.faults().denied = Denied::All;
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Fail, "{c:?}");
    assert!(c.detail.contains("writing a probe"), "{c:?}");
    assert!(
        !c.detail.contains(SECRET) && !c.detail.contains(KEY_ID),
        "{c:?}"
    );
    fake.faults().denied = Denied::Nothing;

    let marker = r#"{"format":1,"store_id":"0123456789abcdef","holder":"0123456789abcdef"}"#;
    fake.put("bucket/davy/davy-store.json", marker.into());
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Fail, "{c:?}");
    assert!(
        c.detail.contains("another Davy, store 0123456789abcdef"),
        "{c:?}"
    );
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_store_that_ignores_conditional_puts_fails_by_name() {
    let fake = Fake::start();
    let data = with_store("doctor-store-conditions", &fake);
    fake.faults().conditions = Conditions::Ignored;
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Fail, "{c:?}");
    assert!(
        c.detail
            .contains("s3://bucket/davy wrote a PUT with If-None-Match: * that it had to refuse"),
        "{c:?}"
    );
    assert!(
        c.fix
            .unwrap()
            .contains("honours If-Match and If-None-Match")
    );
    assert_eq!(fake.objects(), [], "the probes are gone");
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_clock_the_store_refuses_says_to_check_it() {
    let fake = Fake::start();
    let data = with_store("doctor-store-skew", &fake);
    fake.faults().clock_ahead = Duration::from_mins(20);
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Fail, "{c:?}");
    assert!(c.detail.contains("RequestTimeTooSkewed"), "{c:?}");
    assert!(c.fix.unwrap().contains("this machine's clock"));
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_store_that_sends_no_etags_fails_by_name() {
    let fake = Fake::start();
    let data = with_store("doctor-store-etagless", &fake);
    fake.faults().etagless = u32::MAX;
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Fail, "{c:?}");
    assert!(c.detail.contains("sent no ETag"), "{c:?}");
    assert!(c.fix.unwrap().contains("sends ETags"));
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_store_without_its_key_fails() {
    let fake = Fake::start();
    let data = scratch("doctor-store-no-key");
    let root = crate::logs::dir(&data);
    std::fs::create_dir_all(&root).unwrap();
    remote::settle(&root, &fake.config("bucket", "davy")).unwrap();
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Fail, "{c:?}");
    assert!(c.fix.unwrap().contains("D/cold-store-key"));
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn probes_a_crash_left_hide_no_probe_and_a_failed_one_is_deleted() {
    let fake = Fake::start();
    let data = with_store("doctor-store-left", &fake);
    let root = crate::logs::dir(&data);
    let id = remote::of(&root, crate::logs::store::cold::Kind::Logs)
        .unwrap()
        .unwrap()
        .store_id
        .clone();
    // As many probes as a list reads, pages of 1,000, each sorted before
    // a new one.
    let left = crate::cold_store::client::MAX_PAGES * 1000;
    for n in 0..left {
        fake.put(&format!("bucket/davy/{id}/doctor/!{n:05}"), Vec::new());
    }
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Ok, "{c:?}");
    assert_eq!(fake.objects().len(), left, "the probe is gone");

    fake.faults().denied = Denied::Reads;
    let c = store(&data, "D").unwrap();
    assert_eq!(c.status, Status::Fail, "{c:?}");
    assert!(c.detail.contains("reading the probe back"), "{c:?}");
    assert_eq!(fake.objects().len(), left, "the probe is gone");
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn another_holder_and_a_late_upload_warn() {
    let none = Waiting::default();
    let mins = |m| jiff::SignedDuration::from_mins(m);
    let c = judge(NAME, "s3://b/p", &Holder::There(Some(mins(2))), Ok(&none));
    assert_eq!(c.status, Status::Warn, "{c:?}");
    assert!(c.detail.contains("renewed its marker 120 s ago"), "{c:?}");
    assert_eq!(
        judge(NAME, "s3://b/p", &Holder::There(None), Ok(&none)).status,
        Status::Warn
    );
    let c = judge(NAME, "s3://b/p", &Holder::There(Some(mins(16))), Ok(&none));
    assert_eq!(c.status, Status::Ok, "{c:?}");
    assert!(c.detail.contains("takes the marker over"), "{c:?}");

    let late = Waiting {
        files: 3,
        oldest: Some(Duration::from_hours(30)),
        deletes: 1,
    };
    let c = judge(NAME, "s3://b/p", &Holder::Here(Some(mins(3))), Ok(&none));
    assert_eq!(c.status, Status::Ok, "{c:?}");
    assert!(
        c.detail.contains(
            "a server of this data directory or of a copy of it renewed the marker 180 s ago"
        ),
        "{c:?}"
    );
    let c = judge(NAME, "s3://b/p", &Holder::Here(Some(mins(16))), Ok(&none));
    assert_eq!(c.status, Status::Ok, "{c:?}");
    assert!(c.detail.contains("960 s ago, so the next server"), "{c:?}");

    let c = judge(NAME, "s3://b/p", &Holder::Here(None), Ok(&late));
    assert_eq!(c.status, Status::Warn, "{c:?}");
    assert!(
        c.detail
            .ends_with("3 files wait for upload, 1 for delete, the oldest for 30 h"),
        "{c:?}"
    );
    let soon = Waiting {
        oldest: Some(Duration::from_hours(2)),
        ..late
    };
    assert_eq!(
        judge(NAME, "s3://b/p", &Holder::Here(None), Ok(&soon)).status,
        Status::Ok
    );
}
