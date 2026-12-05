use super::{
    super::{
        super::hit::Row,
        file::{ColdFile, Params, Writer},
        format::Meta,
    },
    Stub,
};
use crate::test_support::scratch;
use std::path::{Path, PathBuf};

fn row(i: i64) -> Row {
    Row {
        ts: 1_000 + i,
        observed: 1_000 + i,
        level: 3,
        source: 1,
        pattern: None,
        service: Some("api".into()),
        trace_id: None,
        span_id: None,
        message: format!("request {i} took {} ms", i % 89),
        attributes: String::new(),
    }
}

fn write(dir: &Path, dict: Option<Vec<u8>>) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("3.dlc");
    let params = Params {
        level: 3,
        block_bytes: 4 << 10,
        dict,
    };
    let mut w = Writer::create(&path, params).unwrap();
    for i in 0..2_000 {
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

#[test]
fn a_stub_holds_the_head_and_the_tail_of_its_file() {
    let dir = scratch("cold-stub");
    let samples: Vec<Vec<u8>> = (0..2_000).map(|i| row(i).message.into_bytes()).collect();
    let dict = zstd::dict::from_samples(&samples, 4_096).unwrap();
    for (name, dict) in [("plain", None), ("dict", Some(dict))] {
        let path = write(&dir.join(name), dict.clone());
        let bytes = std::fs::read(&path).unwrap();
        let stub = Stub::of(&path, crate::logs::store::cold::Kind::Logs).unwrap();
        assert_eq!(stub.size, bytes.len() as u64, "{name}");
        assert_eq!(stub.head, bytes[..12], "{name}");
        assert_eq!(
            stub.tail,
            bytes[usize::try_from(stub.tail_at).unwrap()..],
            "{name}"
        );
        let footer = ColdFile::open(&path).unwrap().footer;
        if dict.is_some() {
            assert_eq!(stub.tail_at, footer.dict.0, "{name}");
        } else {
            let last = footer.blocks.last().unwrap();
            assert_eq!(stub.tail_at, last.offset + u64::from(last.len), "{name}");
        }
        assert_eq!(Stub::decode(&stub.encode()).unwrap(), stub, "{name}");
        // Every byte a reader asks before a block comes from the stub.
        assert_eq!(stub.bytes(0, 12), Some(&bytes[..12]));
        let end = bytes.len() as u64 - 16;
        assert_eq!(
            stub.bytes(end, 16),
            Some(&bytes[usize::try_from(end).unwrap()..])
        );
        assert_eq!(stub.bytes(12, 10), None, "{name}: a block is not in it");
        assert_eq!(stub.bytes(end, 17), None, "{name}: past the end");
        let back = dir.join(format!("{name}.dlr"));
        std::fs::write(&back, stub.encode()).unwrap();
        assert_eq!(Stub::read(&back).unwrap(), stub, "{name}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_stub_that_was_changed_or_cut_is_refused() {
    let dir = scratch("cold-stub-bad");
    let stub = Stub::of(&write(&dir, None), crate::logs::store::cold::Kind::Logs).unwrap();
    let good = stub.encode();
    for at in [0, 9, 13, 21, 30, 44, good.len() / 2, good.len() - 1] {
        let mut bad = good.clone();
        bad[at] ^= 0x10;
        assert!(Stub::decode(&bad).is_err(), "a flipped byte at {at}");
    }
    for len in [0, 10, 51, good.len() - 1] {
        assert!(Stub::decode(&good[..len]).is_err(), "cut at {len}");
    }
    // Fields that disagree, checksummed anew, are refused too.
    let lies = [
        Stub {
            size: stub.size + 1,
            ..stub.clone()
        },
        Stub {
            tail_at: 4,
            ..stub.clone()
        },
        Stub {
            head: [0; 12],
            ..stub.clone()
        },
        Stub {
            tail: vec![0; 8],
            size: stub.tail_at + 8,
            ..stub.clone()
        },
        // A trailer whose footer is longer than the tail before it.
        Stub {
            tail: [vec![0; 12], 100u32.to_le_bytes().to_vec()].concat(),
            size: stub.tail_at + 16,
            ..stub.clone()
        },
    ];
    for lie in lies {
        assert!(Stub::decode(&lie.encode()).is_err(), "{lie:?}");
    }
    let link = dir.join("link.dlr");
    let real = dir.join("real.dlr");
    std::fs::write(&real, &good).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(Stub::read(&link).is_err(), "a symlink is not followed");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_fuzz_hook_opens_a_stub_with_or_without_its_checksum() {
    let dir = scratch("cold-stub-fuzz");
    let path = write(&dir, None);
    let blocks = ColdFile::open(&path).unwrap().footer.blocks.len();
    let good = Stub::of(&path, crate::logs::store::cold::Kind::Logs)
        .unwrap()
        .encode();
    let body = &good[..good.len() - 8];
    let hook = super::super::bench::stub;
    assert_eq!(hook(body).unwrap(), (blocks, 0), "sealed by the hook");
    assert_eq!(hook(&good).unwrap(), (blocks, 0), "whole as it is");
    let mut cut = good.clone();
    cut[20] ^= 1;
    assert!(hook(&cut).is_err(), "a changed byte under the checksum");
    assert!(hook(b"DAVYSTUB").is_err());
    assert!(hook(&[]).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}
