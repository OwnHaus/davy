use super::{
    super::{
        super::hit::Row,
        file::{ColdFile, Params, Writer},
        format::Meta,
        remote::{self, Remote},
        stub::Stub,
    },
    Seg, Store, missing, open, store_kind,
};
use crate::{
    cold_store::{Kind, fake::Fake},
    test_support::scratch,
};
use jiff::civil::date;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const DAY: jiff::civil::Date = date(2026, 11, 20);

fn row(i: i64) -> Row {
    Row {
        ts: crate::time::midnight(DAY) + i * 1_000_000,
        observed: 0,
        level: 3,
        source: 1,
        pattern: None,
        service: None,
        trace_id: None,
        span_id: None,
        message: format!("job {i} {}", blake3::hash(&i.to_le_bytes()).to_hex()),
        attributes: String::new(),
    }
}

/// A cold file of `n` rows in `dir`, as `3.dlc`.
fn write(dir: &Path, n: i64, block_bytes: usize) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("3.dlc");
    let params = Params {
        level: 1,
        block_bytes,
        dict: None,
    };
    let mut w = Writer::create(&path, params).unwrap();
    for i in 0..n {
        w.push(&row(i)).unwrap();
    }
    let meta = Meta {
        day: 20_261_120,
        project: 3,
        seq: 1,
        values: false,
        pattern: false,
        level: 3,
    };
    w.finish(meta).unwrap();
    path
}

/// The file at `path` moved to `fake`, its stub beside where it was.
fn upload(fake: &Fake, r: &Remote, path: &Path) -> PathBuf {
    let stub = Stub::of(path, crate::logs::store::cold::Kind::Logs).unwrap();
    let key = r.object(DAY, 1, 3);
    fake.put(&format!("bucket/{key}"), std::fs::read(path).unwrap());
    let at = path.with_extension("dlr");
    std::fs::write(&at, stub.encode()).unwrap();
    std::fs::remove_file(path).unwrap();
    at
}

fn rows(f: &mut ColdFile<Seg>) -> anyhow::Result<Vec<Row>> {
    let mut rows = Vec::new();
    for i in (0..f.footer.blocks.len()).rev() {
        let block = f.block(i)?;
        rows.extend((0..block.len()).map(|j| block.row(j).unwrap()));
    }
    Ok(rows)
}

/// A deadline no read reaches, even of 200,000 rows in a debug build on
/// a loaded machine: these tests count requests, not time.
fn soon() -> Instant {
    Instant::now() + Duration::from_mins(2)
}

#[test]
fn a_remote_file_reads_the_same_rows_with_a_request_per_window() {
    let dir = scratch("cold-source");
    let fake = Fake::start();
    let r = remote::fake(&fake);
    let local = write(&dir, 200_000, 64 << 10);
    let mut want = ColdFile::open_as(&local, Seg::Local).unwrap();
    let want = rows(&mut want).unwrap();
    let size = std::fs::metadata(&local).unwrap().len();
    assert!(size > 5 << 20, "{size} bytes, more than one window");
    let stub = upload(&fake, &r, &local);
    let store = || -> Store { Ok(r.clone()) };
    let mut f = open(&mut stub.clone(), (DAY, 1, 3), store, soon()).unwrap();
    assert_eq!(fake.counts().ranges, 0, "opening reads the stub only");
    assert_eq!(rows(&mut f).unwrap(), want);
    let windows = size.div_ceil(super::WINDOW);
    let ranges = u64::from(fake.counts().ranges);
    assert!(
        (windows..=windows + 1).contains(&ranges),
        "{ranges} requests for {size} bytes"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_wrong_answer_fails_its_block_and_a_failing_store_the_read() {
    let dir = scratch("cold-source-faults");
    let fake = Fake::start();
    let r = remote::fake(&fake);
    let stub = upload(&fake, &r, &write(&dir, 3_000, 8 << 10));
    let fresh = || open(&mut stub.clone(), (DAY, 1, 3), || Ok(r.clone()), soon()).unwrap();
    let last = |f: &ColdFile<Seg>| f.footer.blocks.len() - 1;

    for fault in 0..3 {
        {
            let mut faults = fake.faults();
            match fault {
                0 => faults.wrong_bytes = 1,
                1 => faults.short_reads = 1,
                _ => faults.wrong_range = 1,
            }
        }
        let mut f = fresh();
        let e = f.block(last(&f)).map(|_| ()).unwrap_err();
        assert_ne!(
            store_kind(&e),
            Some(Kind::Unavailable),
            "fault {fault}: {e:#}"
        );
        assert!(
            f.block(last(&f)).is_ok(),
            "fault {fault}: the next read works"
        );
    }

    // One 503 is tried again; a store that stays down fails the read.
    fake.faults().fail_next = 1;
    let mut f = fresh();
    assert!(f.block(last(&f)).is_ok());
    fake.faults().down = true;
    let mut f = fresh();
    let e = f.block(last(&f)).map(|_| ()).unwrap_err();
    assert_eq!(store_kind(&e), Some(Kind::Unavailable), "{e:#}");
    fake.faults().down = false;

    // An object gone says so.
    fake.remove(&format!("bucket/{}", r.object(DAY, 1, 3)));
    let mut f = fresh();
    let e = f.block(last(&f)).map(|_| ()).unwrap_err();
    assert_eq!(store_kind(&e), Some(Kind::NotFound), "{e:#}");

    // No store: the stub opens, and a block fails as the store would.
    let none = || -> Store { Err("no store".into()) };
    let mut f = open(&mut stub.clone(), (DAY, 1, 3), none, soon()).unwrap();
    let e = f.block(0).map(|_| ()).unwrap_err();
    assert_eq!(store_kind(&e), Some(Kind::Unavailable), "{e:#}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_slow_store_stops_at_the_deadline() {
    let dir = scratch("cold-source-slow");
    let fake = Fake::start();
    let r = remote::fake(&fake);
    let stub = upload(&fake, &r, &write(&dir, 1_000, 8 << 10));
    fake.faults().latency = Duration::from_secs(3);
    let deadline = Instant::now() + Duration::from_millis(300);
    let started = Instant::now();
    let mut f = open(
        &mut stub.clone(),
        (DAY, 1, 3),
        || Ok(Arc::clone(&r)),
        deadline,
    )
    .unwrap();
    let e = f.block(0).map(|_| ()).unwrap_err();
    assert_eq!(store_kind(&e), Some(Kind::Unavailable), "{e:#}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    fake.faults().latency = Duration::ZERO;
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_file_swapped_for_its_stub_after_the_listing_opens_the_stub() {
    let dir = scratch("cold-source-swap");
    let fake = Fake::start();
    let r = remote::fake(&fake);
    let local = write(&dir, 1_000, 8 << 10);
    let mut want = ColdFile::open_as(&local, Seg::Local).unwrap();
    let want = rows(&mut want).unwrap();
    let stub = upload(&fake, &r, &local);
    let mut path = local.clone();
    let mut f = open(&mut path, (DAY, 1, 3), || Ok(r.clone()), soon()).unwrap();
    assert_eq!(path, stub, "the stub is what was opened");
    assert_eq!(rows(&mut f).unwrap(), want);

    // Neither is there: the file is missing, so a search lists again.
    std::fs::remove_file(&stub).unwrap();
    let mut path = local;
    let e = open(&mut path, (DAY, 1, 3), || Ok(r.clone()), soon())
        .map(|_| ())
        .unwrap_err();
    assert!(missing(&e), "{e:#}");
    std::fs::remove_dir_all(dir).unwrap();
}
