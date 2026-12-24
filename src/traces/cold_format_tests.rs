use super::{
    BlockKind, COLUMNS, ERROR, Entry, Footer, HEAD, HEADER, Header, MAX_BLOCK_ROWS, Meta, RATES,
    SEGMENT, TAGS, check_head, head,
};
use crate::logs::store::cold::format::Reader;

fn header(kind: BlockKind, bits: u8, rows: u32) -> Header {
    Header {
        kind,
        rows,
        columns_raw: rows * 40,
        columns_len: 20,
        attributes_raw: rows,
        min_end: 10,
        max_end: 20,
        max_duration: 5,
        bits,
    }
}

fn decoded(h: &Header) -> anyhow::Result<Header> {
    let mut bytes = Vec::new();
    h.encode(&mut bytes);
    assert_eq!(bytes.len(), HEADER);
    Header::decode(&mut Reader::new(&bytes))
}

#[test]
fn a_header_round_trips_with_the_bits_its_kind_allows() {
    for (kind, bits) in [
        (BlockKind::Segments, SEGMENT),
        (BlockKind::Errors, ERROR),
        (BlockKind::Errors, ERROR | SEGMENT),
        (BlockKind::Other, 0),
        (BlockKind::Segments, SEGMENT | RATES),
        (BlockKind::Errors, ERROR | SEGMENT | RATES),
        (BlockKind::Other, RATES),
        (BlockKind::Segments, SEGMENT | RATES | TAGS),
        (BlockKind::Errors, ERROR | RATES | TAGS),
        (BlockKind::Other, RATES | TAGS),
        (BlockKind::Other, TAGS),
    ] {
        let h = header(kind, bits, 3);
        assert_eq!(decoded(&h).unwrap(), h);
    }
    assert_eq!(HEADER, 42);
}

#[test]
fn a_header_whose_bits_or_sizes_lie_is_refused() {
    for (kind, bits) in [
        (BlockKind::Segments, 0),
        (BlockKind::Segments, ERROR | SEGMENT),
        (BlockKind::Errors, SEGMENT),
        (BlockKind::Other, SEGMENT),
        (BlockKind::Other, ERROR),
        (BlockKind::Errors, 16 | ERROR),
        (BlockKind::Other, RATES | ERROR),
        (BlockKind::Other, TAGS | SEGMENT),
        (BlockKind::Segments, 16 | SEGMENT | COLUMNS),
    ] {
        assert!(decoded(&header(kind, bits, 3)).is_err(), "{kind:?} {bits}");
    }
    let other = |rows| header(BlockKind::Other, 0, rows);
    assert!(decoded(&other(0)).is_err(), "no rows");
    assert!(
        decoded(&other(MAX_BLOCK_ROWS + 1)).is_err(),
        "too many rows"
    );
    let tight = Header {
        columns_raw: 3 * 30 - 1,
        ..other(3)
    };
    assert!(decoded(&tight).is_err(), "rows that cannot fit the columns");
    let no_attributes = Header {
        attributes_raw: 2,
        ..other(3)
    };
    assert!(decoded(&no_attributes).is_err(), "a row without attributes");
    let big = Header {
        attributes_raw: (16 << 20) + 1,
        ..other(3)
    };
    assert!(decoded(&big).is_err(), "a frame too large");
    let backwards = Header {
        min_end: 21,
        ..other(3)
    };
    assert!(decoded(&backwards).is_err(), "ends backwards");
    let mut bytes = Vec::new();
    other(3).encode(&mut bytes);
    bytes[0] = 3;
    assert!(Header::decode(&mut Reader::new(&bytes)).is_err(), "kind 3");
}

fn footer() -> Footer {
    Footer {
        meta: Meta {
            day: 20_261_205,
            project: 7,
            seq: 2,
        },
        rows: 5,
        min_end: 10,
        max_end: 20,
        blocks: vec![
            Entry {
                offset: HEAD,
                len: 100,
                columns_checksum: 1,
                attributes_checksum: 2,
                header: header(BlockKind::Segments, SEGMENT, 3),
                bloom: vec![0xff; 8],
            },
            Entry {
                offset: HEAD + 100,
                len: 70,
                columns_checksum: 3,
                attributes_checksum: 4,
                header: header(BlockKind::Errors, ERROR, 2),
                bloom: vec![1; 8],
            },
        ],
    }
}

#[test]
fn a_footer_round_trips_with_its_blooms() {
    let bytes = footer().encode();
    assert_eq!(bytes.len(), 44 + 2 * (74 + 8) + 8);
    assert_eq!(Footer::decode(&bytes, HEAD + 170).unwrap(), footer());
}

#[test]
fn a_footer_with_a_flipped_bit_or_blocks_out_of_place_is_refused() {
    let bytes = footer().encode();
    for i in [0, 20, 60, bytes.len() - 1] {
        let mut bad = bytes.clone();
        bad[i] ^= 1;
        assert!(Footer::decode(&bad, HEAD + 170).is_err(), "byte {i}");
    }
    assert!(Footer::decode(&bytes, HEAD + 169).is_err(), "past the end");
    assert!(Footer::decode(&bytes, HEAD + 171).is_err(), "a gap");
    assert!(Footer::decode(&bytes[..10], HEAD + 170).is_err());
    let mut rows = footer();
    rows.rows = 6;
    assert!(Footer::decode(&rows.encode(), HEAD + 170).is_err());
    let mut bloom = footer();
    bloom.blocks[0].bloom = vec![0; 7];
    assert!(
        Footer::decode(&bloom.encode(), HEAD + 170).is_err(),
        "part of a word"
    );
    let mut wide = footer();
    wide.blocks[1].bloom = vec![0; 16];
    assert!(
        Footer::decode(&wide.encode(), HEAD + 170).is_err(),
        "a bloom wider than 2 ids need"
    );
    let mut outside = footer();
    outside.max_end = 19;
    assert!(Footer::decode(&outside.encode(), HEAD + 170).is_err());
    let mut short = footer();
    short.blocks[1].len = 62;
    assert!(
        Footer::decode(&short.encode(), HEAD + 162).is_err(),
        "no room for the attributes frame"
    );
}

#[test]
fn a_head_of_a_cold_log_file_is_not_a_span_file() {
    assert!(check_head(&head()).is_ok());
    let mut log = head();
    log[..8].copy_from_slice(b"DAVYCOLD");
    assert!(check_head(&log).is_err());
    for (version, ok) in [(0, false), (1, true), (2, true), (3, true), (4, false)] {
        let mut h = head();
        h[8] = version;
        assert_eq!(check_head(&h).is_ok(), ok, "version {version}");
    }
    assert_eq!(head()[8], 3, "the version written");
}

#[test]
fn a_block_with_columns_newer_than_its_file_is_refused() {
    let with = |bits: u8| {
        let mut f = footer();
        f.blocks[0].header.bits |= bits;
        f
    };
    for (version, bits, ok) in [
        (1, 0, true),
        (1, RATES, false),
        (1, TAGS, false),
        (2, RATES, true),
        (2, TAGS, false),
        (2, COLUMNS, false),
        (3, COLUMNS, true),
    ] {
        assert_eq!(
            with(bits).check_version(version).is_ok(),
            ok,
            "version {version}, bits {bits:#b}"
        );
    }
}
