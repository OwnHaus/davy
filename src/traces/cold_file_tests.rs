use super::{
    super::{
        block::tests::span,
        format::{BlockKind, COLUMNS, ERROR, HEAD, Meta, SEGMENT},
    },
    SpanFile, Writer, yyyymmdd,
};
use crate::{
    test_support::scratch,
    traces::{SpanStatus, store::StoredSpan},
};
use jiff::civil::date;
use std::path::{Path, PathBuf};

/// 2026-12-05T00:00:00Z.
const MIDNIGHT: i64 = 1_796_428_800_000_000_000;

fn meta() -> Meta {
    Meta {
        day: 20_261_205,
        project: 4,
        seq: 1,
    }
}

/// Span `i` of a day: every tenth a segment, every hundredth of those
/// failed, and one child in a hundred failed, each of trace `i / 10`.
fn row(i: u32) -> StoredSpan {
    let mut s = span(
        u8::try_from(i % 200).unwrap(),
        MIDNIGHT + i64::from(i) * 1_000_000,
    );
    s.trace_id = [0; 16];
    s.trace_id[12..].copy_from_slice(&(i / 10).to_be_bytes());
    s.trace_id[0] = 1;
    s.segment = i.is_multiple_of(10);
    let failed = if s.segment {
        i.is_multiple_of(1_000)
    } else {
        i % 100 == 7
    };
    s.status = if failed {
        SpanStatus::Error
    } else {
        SpanStatus::Ok
    };
    s
}

fn write(dir: &Path, n: u32, block_bytes: usize) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("4.dsc");
    let mut w = Writer::create(&path, 3, block_bytes).unwrap();
    for i in 0..n {
        w.push(&row(i)).unwrap();
    }
    let size = w.finish(meta()).unwrap();
    assert_eq!(size, std::fs::metadata(&path).unwrap().len());
    path
}

#[test]
fn spans_go_into_blocks_of_their_kind_and_read_back_whole() {
    let dir = scratch("span-cold-file");
    let path = write(&dir, 20_000, 64 << 10);
    let mut f = SpanFile::open(&path).unwrap();
    let kinds = |k| {
        f.footer
            .blocks
            .iter()
            .filter(|e| e.header.kind == k)
            .count()
    };
    let (segments, errors, other) = (
        kinds(BlockKind::Segments),
        kinds(BlockKind::Errors),
        kinds(BlockKind::Other),
    );
    // A row of other spans takes two bytes more for its release and
    // environment of none, so they take one block more than before them.
    assert_eq!((segments, errors, other), (3, 1, 20));
    let bits: Vec<u8> = f.footer.blocks.iter().map(|e| e.header.bits).collect();
    assert!(
        bits.contains(&(ERROR | SEGMENT | COLUMNS)),
        "a failed segment"
    );
    assert_eq!(
        f.footer
            .blocks
            .iter()
            .filter(|e| e.header.bits == SEGMENT | COLUMNS)
            .count(),
        segments
    );
    assert_eq!(f.footer.rows, 20_000);
    assert_eq!(f.footer.blocks[0].offset, HEAD);
    let mut back = Vec::new();
    for i in 0..f.footer.blocks.len() {
        let (c, a) = f.block(i).unwrap();
        assert_eq!(c, f.columns(i).unwrap());
        back.extend(a.into_iter().enumerate().map(|(r, a)| c.span(r, 4, a)));
    }
    back.sort_by_key(|s| s.end);
    let want: Vec<_> = (0..20_000).map(row).collect();
    assert_eq!(back, want);
    f.belongs(date(2026, 12, 5), 4).unwrap();
    assert!(f.belongs(date(2026, 12, 4), 4).is_err());
    assert!(f.belongs(date(2026, 12, 5), 5).is_err());
}

#[test]
fn a_trace_is_read_from_the_blocks_its_bloom_lets_through() {
    let dir = scratch("span-cold-trace");
    let path = write(&dir, 20_000, 64 << 10);
    let mut f = SpanFile::open(&path).unwrap();
    // Trace 1,500: a failed segment and a failed child, in an error block,
    // and eight other spans.
    let trace = row(15_001).trace_id;
    let (mut spans, read) = f.trace(&trace).unwrap();
    spans.sort_by_key(|s| s.end);
    let want: Vec<_> = (15_000..15_010).map(row).collect();
    assert_eq!(spans, want);
    assert_eq!(read, 2, "an error and an other block");
    let (none, read) = f.trace(&[9; 16]).unwrap();
    assert_eq!((none.len(), read), (0, 0));
}

#[test]
fn a_flipped_byte_in_a_frame_fails_that_block_only() {
    let dir = scratch("span-cold-flip");
    let path = write(&dir, 2_000, 16 << 10);
    let f = SpanFile::open(&path).unwrap();
    let e = f.footer.blocks[1].clone();
    let mut bytes = std::fs::read(&path).unwrap();
    let attrs = usize::try_from(e.offset).unwrap() + e.header.attributes_at();
    bytes[attrs + 2] ^= 1;
    let mut f = SpanFile::read(bytes.as_slice()).unwrap();
    assert!(f.columns(1).is_ok(), "the columns are not the attributes");
    let err = f.block(1).unwrap_err().to_string();
    assert_eq!(err, "block 1's attributes checksum does not match");
    assert!(f.block(0).is_ok());
    bytes[attrs - 1] ^= 1;
    let mut f = SpanFile::read(bytes.as_slice()).unwrap();
    let err = f.columns(1).unwrap_err().to_string();
    assert_eq!(err, "block 1's columns checksum does not match");
    let header = usize::try_from(e.offset).unwrap() + 1;
    bytes[header] ^= 1;
    let f = SpanFile::read(bytes.as_slice()).unwrap();
    let err = f.checked(1).unwrap_err().to_string();
    assert_eq!(err, "block 1's header differs from the footer");
}

#[test]
fn a_file_cut_short_or_with_a_log_head_is_refused() {
    let dir = scratch("span-cold-short");
    let path = write(&dir, 100, 1 << 20);
    let bytes = std::fs::read(&path).unwrap();
    assert!(SpanFile::read(&bytes[..bytes.len() - 1]).is_err());
    assert!(SpanFile::read(&bytes[..28]).is_err());
    let mut log = bytes.clone();
    log[..8].copy_from_slice(b"DAVYCOLD");
    assert!(SpanFile::read(log.as_slice()).is_err());
    assert!(
        Writer::create(&path, 3, 1 << 20).is_err(),
        "never overwritten"
    );
    let empty = Writer::create(&dir.join("5.dsc"), 3, 1 << 20).unwrap();
    assert!(empty.finish(meta()).is_err(), "a file needs a row");
    assert_eq!(yyyymmdd(date(2026, 1, 9)), 20_260_109);
}
