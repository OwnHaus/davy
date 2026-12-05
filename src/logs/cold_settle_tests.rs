use super::{
    super::{
        super::hit::Row,
        file::{Params, Writer},
        format::Meta,
        layout,
        marker::Held,
        stub::Stub,
        upload::Uploaded,
    },
    recover_segment, settle,
};
use crate::logs::store::cold::Kind;
use crate::test_support::scratch;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// Project 3's cold file of `n` rows in `dir`, written over any before.
fn write(dir: &Path, n: i64) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("3.dlc");
    layout::remove_file(&path).unwrap();
    let params = Params {
        level: 1,
        block_bytes: 4 << 10,
        dict: None,
    };
    let mut w = Writer::create(&path, params).unwrap();
    for i in 0..n {
        w.push(&Row {
            ts: 1_000 + i,
            observed: 1_000 + i,
            level: 3,
            source: 1,
            pattern: None,
            service: None,
            trace_id: None,
            span_id: None,
            message: format!("job {i}"),
            attributes: String::new(),
        })
        .unwrap();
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

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_file_is_swapped_for_its_stub_only_when_it_is_the_file_sent() {
    let dir = scratch("cold-settle");
    let sent = Stub::of(&write(&dir, 100), Kind::Logs).unwrap();
    // The path now names another file, as a conversion run again writes.
    let path = write(&dir, 200);
    let done = Uploaded {
        path: path.clone(),
        stub: sent.encode(),
        held: Held::ago(Duration::ZERO),
    };
    let e = settle(Kind::Logs, &done, None).unwrap_err();
    assert!(
        format!("{e:#}").contains("changed since its upload"),
        "{e:#}"
    );
    assert_eq!(names(&dir), ["3.dlc"], "the file stays, with no stub");

    let done = Uploaded {
        path,
        stub: Stub::of(&dir.join("3.dlc"), Kind::Logs).unwrap().encode(),
        held: Held::ago(Duration::ZERO),
    };
    settle(Kind::Logs, &done, None).unwrap();
    assert_eq!(names(&dir), ["3.dlr"]);
    assert_eq!(
        Stub::read(&dir.join("3.dlr"), Kind::Logs).unwrap().encode(),
        done.stub
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_file_is_not_settled_once_the_marker_is_due_for_renewal() {
    let dir = scratch("cold-settle-held");
    let path = write(&dir, 100);
    let stub = Stub::of(&path, Kind::Logs).unwrap().encode();
    // Renewed 5 minutes ago by the wall clock, as after a suspend between
    // the upload and the settle: the marker may be lost by now.
    let done = Uploaded {
        path: path.clone(),
        stub: stub.clone(),
        held: Held::ago(Duration::from_mins(5)),
    };
    let e = settle(Kind::Logs, &done, None).unwrap_err();
    assert!(format!("{e:#}").contains("last renewed 300 s ago"), "{e:#}");
    assert_eq!(names(&dir), ["3.dlc"], "the file stays, with no stub");
    let done = Uploaded {
        path,
        stub,
        held: Held::ago(Duration::from_mins(4)),
    };
    settle(Kind::Logs, &done, None).unwrap();
    assert_eq!(names(&dir), ["3.dlr"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recovery_keeps_the_side_that_holds_the_file() {
    let dir = scratch("cold-settle-recover");
    let local = write(&dir, 100);
    let stub = layout::stub(Kind::Logs, &dir, 3);
    let mine = Stub::of(&local, Kind::Logs).unwrap().encode();

    // A stub half written beside the file goes; the file stays.
    std::fs::write(dir.join(".3.dlr.tmp"), &mine[..10]).unwrap();
    recover_segment(Kind::Logs, &dir).unwrap();
    assert_eq!(names(&dir), ["3.dlc"]);

    // A stub that does not decode goes.
    let mut broken = mine.clone();
    broken[20] ^= 1;
    std::fs::write(&stub, &broken).unwrap();
    recover_segment(Kind::Logs, &dir).unwrap();
    assert_eq!(names(&dir), ["3.dlc"]);

    // A span file's stub where a log stub belongs does not decode, and
    // goes, as in 0.5.2, also beside a file that does not read.
    let span = Stub {
        size: 28,
        tail_at: 12,
        head: *b"DAVYSPAN\x01\0\0\0",
        tail: vec![0; 16],
    };
    std::fs::write(&stub, span.encode()).unwrap();
    std::fs::write(&local, b"not a cold file").unwrap();
    recover_segment(Kind::Logs, &dir).unwrap();
    assert_eq!(names(&dir), ["3.dlc"]);
    assert_eq!(std::fs::read(&local).unwrap(), b"not a cold file");
    let local = write(&dir, 100);

    // A stub that decodes but is another file's goes: the file is sent
    // again.
    let other = Stub::of(&write(&dir.join("other"), 200), Kind::Logs)
        .unwrap()
        .encode();
    std::fs::write(&stub, &other).unwrap();
    recover_segment(Kind::Logs, &dir).unwrap();
    assert_eq!(names(&dir), ["3.dlc", "other"]);

    // The file's own stub stays, and the file goes.
    std::fs::write(&stub, &mine).unwrap();
    recover_segment(Kind::Logs, &dir).unwrap();
    assert_eq!(names(&dir), ["3.dlr", "other"]);

    // A file that does not read beside a whole stub goes: the object was
    // checked against the file before the stub was written.
    std::fs::write(&local, b"not a cold file").unwrap();
    recover_segment(Kind::Logs, &dir).unwrap();
    assert_eq!(names(&dir), ["3.dlr", "other"]);
    std::fs::remove_dir_all(dir).unwrap();
}
