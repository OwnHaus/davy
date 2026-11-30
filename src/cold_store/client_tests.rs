use super::*;
use crate::cold_store::fake::{Denied, Fake};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

fn client(fake: &Fake) -> Client {
    Client::new(fake.config("davy-test", "pre/fix"), Fake::key()).unwrap()
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[test]
fn every_request_reaches_the_store_signed() {
    let fake = Fake::start();
    let c = client(&fake);
    let key = c.key("a b/c+d.dlc");
    assert_eq!(key, "pre/fix/a b/c+d.dlc");
    let bytes: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
    let etag = c.put(&key, bytes.clone(), Only::New, soon()).unwrap();
    let etag = etag.expect("written");
    assert_ne!(etag, "");
    let other = b"other".to_vec();
    assert_eq!(c.put(&key, other.clone(), Only::New, soon()).unwrap(), None);
    let stale = Only::Matching("\"0\"".into());
    assert_eq!(c.put(&key, other.clone(), stale, soon()).unwrap(), None);
    let gone = Only::Matching(etag.clone());
    assert_eq!(c.put(&c.key("none"), other, gone, soon()).unwrap(), None);
    let same = Only::Matching(etag.clone());
    let again = c.put(&key, bytes.clone(), same, soon()).unwrap();
    assert_eq!(again.as_ref(), Some(&etag), "written over its own tag");
    assert_eq!(
        fake.counts().checksums,
        5,
        "each with its checksum, checked"
    );
    assert_eq!(
        fake.object("davy-test/pre/fix/a b/c+d.dlc"),
        Some(bytes.clone())
    );
    let head = c.head(&key, soon()).unwrap().unwrap();
    assert_eq!(
        head,
        Head {
            size: 5000,
            etag: etag.clone()
        }
    );
    assert_eq!(
        c.range(&key, 100, 50, 5000, soon()).unwrap(),
        bytes[100..150]
    );
    let whole = c.get(&key, soon()).unwrap().unwrap();
    assert_eq!(whole.bytes, bytes);
    assert_eq!(whole.etag, etag, "the tag of the bytes written");
    assert!(whole.date.is_some() && whole.modified.is_some());
    assert_eq!(c.list("pre/fix/", soon()).unwrap(), [(key.clone(), 5000)]);
    c.delete(&key, soon()).unwrap();
    c.delete(&key, soon()).unwrap();
    assert_eq!(c.head(&key, soon()).unwrap(), None);
    assert!(c.get(&key, soon()).unwrap().is_none());
    let gone = c.range(&key, 0, 1, 5000, soon()).unwrap_err();
    assert_eq!(gone.kind(), Kind::NotFound);
}

#[test]
fn a_file_uploads_in_pieces_checked_by_its_hash() {
    let fake = Fake::start();
    let c = client(&fake);
    let dir = tempdir();
    let path = dir.join("f.dlc");
    let bytes: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &bytes).unwrap();
    let sha = sigv4::sha256(&bytes);
    let key = c.key("f.dlc");
    let size = bytes.len() as u64;
    let etag = c.put_file(&key, path.clone(), size, &sha, soon(), &Cancel::new());
    let etag = etag.unwrap();
    assert_eq!(c.head(&key, soon()).unwrap().unwrap().etag, etag);
    assert_eq!(fake.object("davy-test/pre/fix/f.dlc"), Some(bytes.clone()));
    assert_eq!(fake.counts().checksums, 1, "with its checksum, checked");
    let wrong = sigv4::sha256(b"other");
    let e = c.put_file(
        &c.key("g.dlc"),
        path.clone(),
        bytes.len() as u64,
        &wrong,
        soon(),
        &Cancel::new(),
    );
    assert!(
        e.unwrap_err()
            .to_string()
            .contains("XAmzContentSHA256Mismatch")
    );
    let short = c.put_file(
        &c.key("h.dlc"),
        path,
        size + 1,
        &sha,
        soon(),
        &Cancel::new(),
    );
    assert!(short.is_err());
    assert!(fake.object("davy-test/pre/fix/h.dlc").is_none());
}

#[test]
fn a_wrong_answer_is_bad_and_a_failing_store_unavailable() {
    let fake = Fake::start();
    let c = client(&fake);
    let key = c.key("x");
    c.put(&key, vec![7; 100], Only::Always, soon()).unwrap();
    fake.faults().wrong_range = 1;
    assert_eq!(
        c.range(&key, 0, 10, 100, soon()).unwrap_err().kind(),
        Kind::Bad
    );
    fake.faults().short_reads = 1;
    assert_eq!(
        c.range(&key, 0, 10, 100, soon()).unwrap_err().kind(),
        Kind::Bad
    );
    assert_eq!(
        c.range(&key, 0, 10, 99, soon()).unwrap_err().kind(),
        Kind::Bad
    );
    assert_eq!(
        c.range(&key, 95, 10, 100, soon()).unwrap_err().kind(),
        Kind::Bad
    );
    fake.faults().wrong_bytes = 1;
    assert_eq!(
        c.range(&key, 0, 10, 100, soon()).unwrap(),
        vec![7 ^ 0x5a; 10]
    );
    fake.faults().denied = Denied::All;
    let denied = c.get(&key, soon()).err().unwrap();
    assert_eq!(denied.kind(), Kind::Unavailable);
    assert_eq!(denied.to_string(), "the store answered 403 AccessDenied");
    fake.faults().denied = Denied::Nothing;
    fake.faults().fail_next = 1;
    assert!(
        c.head(&key, soon())
            .unwrap_err()
            .to_string()
            .contains("503")
    );
    assert_eq!(c.head(&key, soon()).unwrap().map(|h| h.size), Some(100));
}

#[test]
fn a_cancelled_upload_waits_no_longer() {
    let fake = Fake::start();
    let c = client(&fake);
    let path = tempdir().join("c.dlc");
    std::fs::write(&path, b"cold").unwrap();
    let (hung, hangs) = std::sync::mpsc::sync_channel(1);
    fake.faults().hang_uploads = Some(hung);
    let cancel = Cancel::new();
    let sha = sigv4::sha256(b"cold");
    // Far off, so only the cancel ends the wait.
    let deadline = Instant::now() + Duration::from_secs(600);
    std::thread::scope(|s| {
        let put = s.spawn(|| c.put_file(&c.key("c.dlc"), path, 4, &sha, deadline, &cancel));
        hangs.recv().unwrap();
        cancel.cancel();
        let e = put.join().unwrap().unwrap_err();
        assert_eq!(e.to_string(), "the request was cancelled");
    });
    assert!(fake.object("davy-test/pre/fix/c.dlc").is_none());
}

#[test]
fn a_slow_store_fails_at_the_deadline() {
    let fake = Fake::start();
    let c = client(&fake);
    fake.faults().latency = Duration::from_millis(400);
    let start = Instant::now();
    let e = c
        .head(&c.key("x"), start + Duration::from_millis(100))
        .unwrap_err();
    assert_eq!(e.kind(), Kind::Unavailable);
    assert!(
        start.elapsed() < Duration::from_millis(350),
        "{:?}",
        start.elapsed()
    );
    let passed = c.head(&c.key("x"), Instant::now()).unwrap_err();
    assert_eq!(passed.to_string(), "no time left");
}

#[test]
fn a_wrong_key_is_refused() {
    let fake = Fake::start();
    let c = Client::new(
        fake.config("davy-test", ""),
        Key::new(crate::cold_store::fake::KEY_ID.into(), "wrong".into()),
    )
    .unwrap();
    let e = c.get("x", soon()).err().unwrap().to_string();
    assert_eq!(e, "the store answered 403 SignatureDoesNotMatch");
}

#[test]
fn a_request_signed_by_a_clock_off_by_over_15_minutes_is_refused() {
    let fake = Fake::start();
    let behind = || jiff::Timestamp::now() - jiff::SignedDuration::from_mins(16);
    let c = client(&fake).with_clock(behind);
    let e = c.get(&c.key("x"), soon()).err().unwrap().to_string();
    assert_eq!(e, "the store answered 403 RequestTimeTooSkewed");
    let near = || jiff::Timestamp::now() - jiff::SignedDuration::from_mins(14);
    let c = client(&fake).with_clock(near);
    assert!(c.get(&c.key("x"), soon()).unwrap().is_none(), "answered");
}

fn tempdir() -> PathBuf {
    let dir = crate::test_support::scratch("cold-store-client");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_listing_reads_pages_of_a_thousand_up_to_its_cap() {
    let fake = Fake::start();
    let c = client(&fake);
    let put = |from: usize, to: usize| {
        for i in from..to {
            fake.put(&format!("davy-test/pre/fix/{i:05}"), vec![1]);
        }
    };
    put(0, 2_500);
    let found = c.list("pre/fix/", soon()).unwrap();
    assert_eq!(found.len(), 2_500);
    assert_eq!(found[2_499].0, "pre/fix/02499", "in order, none twice");
    assert_eq!(fake.counts().lists, 3);

    // A store with more than the cap: the first pages only.
    put(2_500, 10_500);
    let lists = fake.counts().lists;
    let found = c.list("pre/fix/", soon()).unwrap();
    assert_eq!(found.len(), MAX_PAGES * 1_000);
    assert_eq!(fake.counts().lists - lists, 10);
}

#[test]
fn a_virtual_store_names_its_bucket_in_the_host() {
    let endpoint = "https://s3.example.com:9000";
    let config = Config::new("s3://my-bucket/pre", endpoint, "auto", Style::Virtual).unwrap();
    let c = Client::new(config, Fake::key()).unwrap();
    let query = [("list-type", "2".to_owned())];
    let (url, host, path) = c.url(Some(&c.key("a b+c.dlc")), &query).unwrap();
    assert_eq!(host, "my-bucket.s3.example.com:9000");
    assert_eq!(path, "/pre/a%20b%2Bc.dlc");
    assert_eq!(
        url.as_str(),
        "https://my-bucket.s3.example.com:9000/pre/a%20b%2Bc.dlc?list-type=2"
    );
    let (url, host, path) = c.url(None, &query).unwrap();
    assert_eq!(
        (host.as_str(), path.as_str()),
        ("my-bucket.s3.example.com:9000", "/")
    );
    assert_eq!(
        url.as_str(),
        "https://my-bucket.s3.example.com:9000/?list-type=2"
    );

    let path_style = Config {
        style: Style::Path,
        ..c.config().clone()
    };
    let c = Client::new(path_style, Fake::key()).unwrap();
    let (_, host, path) = c.url(None, &query).unwrap();
    assert_eq!(
        (host.as_str(), path.as_str()),
        ("s3.example.com:9000", "/my-bucket")
    );
}

#[test]
fn a_virtual_hosted_request_is_signed_as_the_store_checks_it() {
    let fake = Fake::start();
    let addr: std::net::SocketAddr = fake.endpoint()["http://".len()..].parse().unwrap();
    let endpoint = format!("http://localhost:{}", addr.port());
    let config = Config::new("s3://my-bucket/pre", &endpoint, "us-east-1", Style::Virtual).unwrap();
    let c = Client::new(config, Fake::key())
        .unwrap()
        .resolving("my-bucket.localhost", addr);
    let key = c.key("a b+c.dlc");
    c.put(&key, b"virtual".to_vec(), Only::Always, soon())
        .unwrap();
    assert_eq!(
        fake.object("my-bucket/pre/a b+c.dlc"),
        Some(b"virtual".to_vec())
    );
    let back = c.get(&key, soon()).unwrap().expect("found");
    assert_eq!(back.bytes, b"virtual");
    let listed = c.list(&c.key(""), soon()).unwrap();
    assert_eq!(listed, [(key, 7)]);
}

#[test]
fn a_conditional_put_that_raced_another_write_is_tried_again() {
    let fake = Fake::start();
    let c = client(&fake);
    let key = c.key("marker");
    fake.faults().conflicts = 3;
    let etag = c.put(&key, b"one".to_vec(), Only::New, soon()).unwrap();
    assert!(etag.is_some(), "written on the fourth try");
    assert_eq!(fake.counts().puts, 4);
    // A store that keeps answering 409 fails, and is never taken as a
    // precondition that failed.
    fake.faults().conflicts = 4;
    let only = Only::Matching(etag.unwrap());
    let e = c.put(&key, b"two".to_vec(), only, soon()).unwrap_err();
    assert_eq!(e.status(), Some(409), "{e}");
    assert!(e.to_string().contains("ConditionalRequestConflict"), "{e}");
    assert_eq!(
        fake.object("davy-test/pre/fix/marker"),
        Some(b"one".to_vec())
    );
}

#[test]
fn the_retries_after_a_409_wait_longer_each_time_within_the_deadline() {
    let first = Duration::from_millis(100);
    let now = Instant::now();
    let far = now + Duration::from_secs(10);
    let waits: Vec<_> = (0..4).map(|n| conflict_wait(first, n, now, far)).collect();
    let ms = Duration::from_millis;
    assert_eq!(waits, [Some(ms(100)), Some(ms(200)), Some(ms(400)), None]);
    // A wait that would reach the deadline is not waited: the 409 fails.
    assert_eq!(conflict_wait(first, 2, now, now + ms(400)), None);
    assert_eq!(conflict_wait(first, 1, now, now + ms(400)), Some(ms(200)));
}

#[test]
fn a_404_refuses_an_if_match_but_fails_an_if_none_match() {
    let fake = Fake::start();
    let c = client(&fake);
    let key = c.key("marker");
    fake.faults().no_bucket = true;
    let e = c.put(&key, b"one".to_vec(), Only::New, soon()).unwrap_err();
    assert_eq!(e.status(), Some(404), "{e}");
    assert!(e.to_string().contains("NoSuchBucket"), "{e}");
    // A bucket that is gone fails an If-Match too.
    let only = Only::Matching("\"gone\"".into());
    let e = c
        .put(&key, b"two".to_vec(), only.clone(), soon())
        .unwrap_err();
    assert!(e.to_string().contains("404 NoSuchBucket"), "{e}");
    // An object that is gone refuses it with 404.
    fake.faults().no_bucket = false;
    assert_eq!(c.put(&key, b"two".to_vec(), only, soon()).unwrap(), None);
}
